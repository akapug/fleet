//! THE WAKE. A layer below the work that reads broken has an onset (its first broken look, kept in `.state/stack-onsets.json`
//! so a restart keeps one id and wakes no one twice). Each new set of broken layers opens `stack/<layer>/<onset>` on the
//! seat that holds `layer:<layer>` (holder.rs) while it can answer, land's path owner then meter seat standing in where none
//! is named, else on the lead (`stack.lead_seat`, else `seats.integrator_seat`, else
//! `tasks.trunk_keeper.escalation_seat`), told why. The seat is chosen again as each page goes. Each wake is due
//! 10 min (`WAKE_MIN_DEFAULT`) after the onset and discharged when the layer no longer reads broken. Its remedy pages the seat ONCE:
//! the layer, how long it has been broken and its broken items, then the frame card (`framecard::for_items`): each broken
//! item's number by its own parts, then FRAME. A hub obligation takes the front's thread read as it opens
//! (`framecard::sample`), so the page reads the front's CPU parts over the breach's own window and never waits. Every
//! setting is read from settings.json at each run, never once at start.
//!
//! THE RISE (rise.rs, gap-hub-load-pages-fork-rate.json). The hub look opens `stack/births-rise/<kind>/<minute>` on the
//! lead seat when births or short-lived cores stay over a multiple of the trailing hour; this sends the text it read
//! and retries an undelivered page on the same obligation and delivery key.

use super::births::{self, BirthsSettings, SeatBar, SeatRun, Storm};
use super::rise::{Median, Rise, RiseKind};
use super::framecard::{for_items, sample, Facts, FrameCardSettings, FrontRead, Sample};
use super::layers::P50_LEG;
use super::look::{safe_duration_secs, Held as Hub, LookSettings, LOOK};
use super::{broken_reading, layer_index, legs_phrase, view, LayerRow, LayerState, LAYERS};
use crate::bnw::Tell;
use crate::holder::{Asked, Duties, Holders};
use crate::clock::{hold, Body, Ctx, Input, Mount, Outcome};
use crate::kernel::{clock_hm, secs, Answer, Breach, Obligation};
use crate::say::{SayBook, SayOutcome, Still};
use crate::settings::file_values;
use fleetd_infra::time::pk_span;
use crate::{Bones, Opener};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

/// The stack wake subscription's ledger id.
pub const SUB: &str = "timer:kernel:sub:stack-wake";
const REMEDY: &str = "stack-wake";
const OWES_SAY_KIND: &str = "stack-owes";
pub const ONSET_FILE: &str = "stack-onsets.json";
const ONSET_MAX_BYTES: u64 = 4 << 20;
/// Minutes a stack layer stays broken before its one wake (fixed 10 min).
pub const WAKE_MIN_DEFAULT: f64 = 10.0;
/// Seconds in the units the breach and wake defaults are written in.
const MINUTE_S: f64 = 60.0;
const HOUR_S: f64 = 3600.0;
/// How many times what its last notice said a measured leg reads before the breach is worse: half as much again, a step a
/// share or a median does not take between two looks by its own noise.
const WORSE_X: f64 = 1.5;

fn safe_epoch_time(epoch_s: f64) -> SystemTime {
    crate::clock::safe_system_time(epoch_s)
}

#[derive(Clone, Debug, PartialEq)]
pub struct WakeSettings {
    /// Minutes a layer stays broken before its one wake (fixed 10 min).
    pub wake_min: f64,
    /// The wake's seat, in order: `stack.lead_seat`, `seats.integrator_seat`, `tasks.trunk_keeper.escalation_seat`.
    pub seats: [String; 3],
    pub holders: Holders,
    /// `land.late.path_seat`, else `land.meter.seat`: who holds land where `holders` names nobody.
    pub land_owner: Option<String>,
    /// Minutes the typical wait to main stands over its bar before it is told (fixed 60 min).
    pub p50_page_min: f64,
    pub breach: BreachSettings,
    pub card: FrameCardSettings,
}

/// Land breach notice cadence and grace defaults.
#[derive(Clone, Debug, PartialEq)]
pub struct BreachSettings {
    /// Minutes to the next notice of a breach that gets no worse (360 = 6 h).
    pub repeat_min: f64,
    /// The notice that first goes above the owner (3).
    pub escalate_after: usize,
    /// Seats after the lead, in order.
    pub chain: Vec<String>,
    /// Minutes a routed cure holds the next notice at least (30).
    pub act_grace_min: f64,
    /// The longest a cited task holds it, up to the task's own due (24 h).
    pub task_grace_max_h: f64,
}

/// Minutes to the next notice of a land breach that gets no worse (6 h).
const BREACH_REPEAT_MIN: f64 = 360.0;
/// Minimum grace in minutes that a routed cure holds the next land breach notice.
const BREACH_ACT_GRACE_MIN: f64 = 30.0;
/// Maximum hours a cited task holds the next land breach notice.
const BREACH_TASK_GRACE_MAX_H: f64 = 24.0;
/// Seats after the lead in the breach escalation chain (empty by default).
const BREACH_ESCALATION_CHAIN: &[&str] = &[];

impl BreachSettings {
    fn shipped() -> Self {
        Self {
            repeat_min: BREACH_REPEAT_MIN,
            escalate_after: 3,
            chain: BREACH_ESCALATION_CHAIN.iter().map(|s| (*s).to_owned()).collect(),
            act_grace_min: BREACH_ACT_GRACE_MIN,
            task_grace_max_h: BREACH_TASK_GRACE_MAX_H,
        }
    }
}

fn norm_seat(s: &str) -> String {
    s.trim().trim_start_matches('@').to_ascii_lowercase()
}

/// A task that answers a breach: when it was routed and when it is due, in seconds since the epoch.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Route {
    pub at: f64,
    pub due: f64,
}

/// The open task citing an episode id among its refs, if any (duty 8's record; an unread record holds nothing).
#[derive(Clone)]
pub struct LandRoutes(Arc<RouteOf>);

type RouteOf = dyn Fn(&str) -> Result<Option<Route>, String> + Send + Sync;

impl LandRoutes {
    pub fn new(f: impl Fn(&str) -> Result<Option<Route>, String> + Send + Sync + 'static) -> Self {
        Self(Arc::new(f))
    }

    pub fn read(&self, episode: &str) -> Result<Option<Route>, String> {
        (self.0)(episode)
    }
}

impl std::fmt::Debug for LandRoutes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LandRoutes(..)")
    }
}

/// The land breach at `at`: its notices as sent (how many, when the last went, who above the owner was told), the legs its
/// latest broken look read broken, and each leg a notice named with its measure then (0: none).
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
struct LandPages {
    at: i64,
    sent: u64,
    last: f64,
    told: Vec<String>,
    legs: Vec<String>,
    #[serde(default)]
    named: BTreeMap<String, f64>,
    /// When `P50_LEG` first read broken; a look that does not read it keeps this, one that reads it ok ends it.
    #[serde(default)]
    p50_since: Option<f64>,
    /// `P50_LEG` is broken for less than 60 min: judged at each look, so never kept in the file.
    #[serde(skip)]
    p50_young: bool,
    /// The latest look's `layers::land_measures`: read again at each look, so never kept in the file.
    #[serde(skip)]
    measured: BTreeMap<String, f64>,
}

impl LandPages {
    /// When the next notice is due: `wake_min` (10 min) after the onset, then `repeat_min` (6 h) after each one, or at
    /// once when the breach is worse than the last one said.
    fn due(&self, s: &WakeSettings) -> f64 {
        if self.sent == 0 { self.at as f64 + s.wake_min * MINUTE_S }
        else if self.worse() { self.last }
        else { self.last + s.breach.repeat_min * MINUTE_S }
    }

    /// The broken legs a notice may name now: all but a typical wait not over its bar long enough yet.
    fn owed(&self) -> impl Iterator<Item = &String> {
        self.legs.iter().filter(|leg| !(self.p50_young && *leg == P50_LEG))
    }

    /// Whether a leg broke that no notice of this breach named, or a named leg's measure grew by [`WORSE_X`]. A wait that
    /// only grew older with the clock is no worse.
    fn worse(&self) -> bool {
        self.sent > 0 && !self.named.is_empty() && self.owed().any(|leg| match self.named.get(leg) {
            None => true,
            Some(was) => *was > 0.0 && self.measured.get(leg).is_some_and(|now| *now >= was * WORSE_X),
        })
    }

    /// Notice `n` went at `now` and named every leg that reads broken.
    fn went(&mut self, n: u64, now: f64) {
        (self.sent, self.last) = (n, now);
        let named: Vec<_> = self.owed().map(|leg| (leg.clone(), self.measured.get(leg).copied().unwrap_or(0.0))).collect();
        self.named.extend(named);
    }

    /// Seconds until the next notice may go, with why; None: now. A routed cure holds it, asked again within
    /// `stack.breach.act_grace_min`, so a task closed with land still broken stops holding. It never holds the first
    /// notice, which would leave no number to be worse than, nor a worse one: the task answered the breach as it was.
    fn wait(&self, s: &WakeSettings, route: Option<Route>, now: f64) -> Option<(f64, String)> {
        let due = self.due(s);
        if now < due {
            return Some((due - now, "inside the repeat window of the last notice".into()));
        }
        let route = route.filter(|_| self.sent > 0 && !self.worse())?;
        let from = route.at.max(self.at as f64);
        let until = (from + s.breach.act_grace_min * MINUTE_S).max(route.due.min(from + s.breach.task_grace_max_h * HOUR_S));
        (now < until).then(|| ((until - now).min(s.breach.act_grace_min.max(1.0).min(s.breach.repeat_min) * MINUTE_S), "a task routed for this breach holds it".into()))
    }

    /// Whether `row` ends the breach: every leg that broke it reads ok. A leg that no longer reads ends nothing.
    fn over(&self, row: &LayerRow) -> bool {
        let ok = |leg: &String| row.items.iter().any(|i| i.item == *leg && i.state == LayerState::Ok);
        row.state == LayerState::Ok || (row.state != LayerState::Broken && !self.legs.is_empty() && self.legs.iter().all(ok))
    }
}

impl WakeSettings {
    pub fn from_values(values: &Map<String, Value>) -> Self {
        let now = crate::settings::now_secs();
        let text = |key: &str| {
            fleetd_infra::settings_until::over(values, key, now)
                .and_then(Value::as_str)
                .map_or(String::new(), |s| s.trim().to_owned())
        };
        Self {
            wake_min: WAKE_MIN_DEFAULT,
            seats: [text("stack.lead_seat"), text("seats.integrator_seat"), text("tasks.trunk_keeper.escalation_seat")],
            holders: Holders::read(values, now),
            land_owner: [text("land.late.path_seat"), text("land.meter.seat")].iter().map(|s| norm_seat(s)).find(|s| !s.is_empty()),
            p50_page_min: 60.0,
            breach: BreachSettings::shipped(),
            card: FrameCardSettings::from_values(values),
        }
    }

    /// The settings file under `state_root` as it reads now.
    pub fn load(state_root: &Path) -> Self {
        Self::from_values(&file_values(state_root))
    }

    /// Who a page about `layer` asks (holder.rs); None: no seat is named, and no wake goes.
    pub fn ask(&self, layer: &str, duties: &Duties) -> Option<Asked> {
        let land_owner = self.land_owner.as_deref().filter(|_| layer == "land");
        duties.ask_by(&self.holders, &format!("layer:{layer}"), land_owner, || self.seat().map(str::to_owned))
    }

    /// Who an obligation of this remedy asks as its page goes; None: the seat it was opened on (a seat's own births, a
    /// clear to the seat that was told, no seat named).
    fn asks_now(&self, args: &Value, duties: &Duties) -> Option<Asked> {
        if args.get("settings_rise").is_some() { return self.ask("work", duties) }
        if args.get("births_rise").is_some() { return self.ask("hub", duties) }
        let asked = self.ask(args["layer"].as_str()?, duties)?;
        if args["layer"] != "land" { return Some(asked) }
        let round = self.land_notices(duties);
        let seat = round.get((args["notice"].as_u64()?.checked_sub(1)? as usize).checked_rem(round.len())?)?;
        Some(if *seat == asked.seat { asked } else { Asked { seat: seat.clone(), why: None } })
    }

    /// The lead: who the stack wakes for a layer nobody holds. None: no seat is named.
    pub fn seat(&self) -> Option<&str> {
        self.seats.iter().map(String::as_str).find(|s| !s.is_empty())
    }

    /// Who one round of a land breach's notices goes to, first to last: the land owner until the escalation, then the
    /// lead and the chain, each once. Empty: no seat is named.
    fn land_notices(&self, duties: &Duties) -> Vec<String> {
        let Some(Asked { seat: owner, .. }) = self.ask("land", duties) else { return Vec::new() };
        let mut out = vec![owner.clone(); self.breach.escalate_after - 1];
        let mut told = std::collections::BTreeSet::from([norm_seat(&owner), String::new()]);
        out.extend(self.seat().into_iter().chain(self.breach.chain.iter().map(String::as_str)).filter(|s| told.insert(norm_seat(s))).map(norm_seat));
        out
    }
}

/// The page `fleet q stack` prints now, from the look's held reading.
fn page_rows(hub: &Hub, now: f64) -> Vec<LayerRow> {
    view::verdict(&hold(hub), now).0
}

fn recovered(row: &LayerRow) -> bool {
    row.state != LayerState::Broken && row.items.iter().any(|i| i.state == LayerState::Ok)
}

/// Work has no layer wake. Keep each settings census's last good count and only its undelivered
/// rises. The serial distinguishes even two rises to the same count within one clock second.
#[derive(Default, serde::Serialize, serde::Deserialize)]
struct Debt {
    last: Option<u64>,
    serial: u64,
    pending: BTreeMap<u64, (u64, u64)>,
}

impl Debt {
    fn observe(&mut self, count: Option<u64>, now: f64) -> bool {
        let Some(count) = count else { return false };
        let old = self.last.replace(count);
        if let Some(from) = old.filter(|&from| count > from) {
            self.serial = self.serial.saturating_add(1).max(now as u64);
            self.pending.insert(self.serial, (from, count));
        }
        old != self.last
    }
}

const COUNTERS: [&str; 2] = ["owed", "overdue"];

/// What the wake holds between its runs: the onsets, the subscription's last key, each hub obligation's onset thread read.
#[derive(Default)]
struct Episodes {
    onsets: BTreeMap<String, i64>,
    debt: [Debt; 2],
    land: Option<LandPages>,
    /// The clears a recovered land breach still owes: `stack/land/<onset>/clear/<seat>` to its seat.
    land_clears: BTreeMap<String, String>,
    onset_path: PathBuf,
    /// The subscription's last key: the broken layers with their onsets, `hub@1794400690 land@...`.
    key: Option<String>,
    threads: BTreeMap<String, Sample>,
    storm: Option<Storm>,
    opened: Option<i64>,
    /// The births median as the onset file holds it (rise.rs): its 30 minutes and whether its page was delivered.
    median: Median,
}

impl Episodes {
    /// The onsets as the file holds them; a corrupt file starts the current breaks in memory, saying why.
    fn read_onsets(&mut self) -> Option<String> {
        let doc = match fleetd_infra::fs::read_no_follow(&self.onset_path, ONSET_MAX_BYTES, false) {
            Ok((bytes, _)) => serde_json::from_slice::<Value>(&bytes).ok(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
            Err(_) => None,
        };
        let Some(doc) = doc else { return Some("onset file unreadable; current breaks start in memory".into()) };
        self.median = doc.get("births_median").and_then(|m| serde_json::from_value(m.clone()).ok()).unwrap_or_default();
        self.storm = doc
            .get("storm")
            .and_then(|s| serde_json::from_value::<Storm>(s.clone()).ok())
            .filter(|s| s.seen.is_finite());
        self.land = doc.get("land_pages").and_then(|p| serde_json::from_value(p.clone()).ok());
        self.land_clears = doc.get("land_clears").and_then(|c| serde_json::from_value(c.clone()).ok()).unwrap_or_default();
        let Some(rows) = doc.get("onsets").and_then(Value::as_object).filter(|_| doc.get("v") == Some(&json!(1))) else {
            return Some("onset file has no v1 onsets mapping; current breaks start in memory".into());
        };
        for (name, _) in LAYERS.iter() {
            if let Some(at) = rows.get(*name).and_then(Value::as_f64).filter(|a| a.is_finite() && *a >= 0.0) {
                self.onsets.insert((*name).into(), at as i64);
            }
        }
        if let Some(debt) = doc.get("settings_debt") {
            let Ok(saved) = serde_json::from_value(debt.clone()) else {
                return Some("invalid settings debt in onset file".into());
            };
            self.debt = saved;
        }
        (self.onsets.len() != rows.len()).then(|| "some onset rows are invalid; current or new breaks start in memory".into())
    }

    fn settings_rises(&self, lead: Option<&str>, deadline: SystemTime) -> Vec<Obligation> {
        let mut obs = Vec::new();
        let Some(seat) = lead else { return obs };
        for (kind, debt) in COUNTERS.into_iter().zip(&self.debt) {
            for (&serial, &(from, to)) in &debt.pending {
                obs.push(Obligation {
                    id: format!("stack/settings-rise/{kind}/{serial}"),
                    owner: seat.into(),
                    deadline,
                    remedy: REMEDY.into(),
                    args: json!({"settings_rise": kind, "serial": serial}),
                    why: format!("settings debt: {kind} rose from {from} to {to}"),
                    keep_breached: false,
                    revisable: None,
                    inputs: Vec::new(),
                    discharge: Box::new(|_| Ok(None)),
                });
            }
        }
        obs
    }

    /// The clear each seat told above a now recovered land breach's owner is owed.
    fn land_clear_obligations(&self, deadline: SystemTime) -> Vec<Obligation> {
        let clear = |(id, seat): (&String, &String)| Obligation {
            id: id.clone(),
            owner: seat.clone(),
            deadline,
            remedy: REMEDY.into(),
            args: json!({"land_clear": true}),
            why: "land no longer reads broken".into(),
            keep_breached: false,
            revisable: None,
            inputs: Vec::new(),
            discharge: Box::new(|_| Ok(None)),
        };
        self.land_clears.iter().map(clear).collect()
    }

    /// One write per transition: the file keeps the CURRENT episodes, not an event log. A failed write keeps the id in
    /// memory and says so on `fleet q stack`.
    fn save_onsets(&self) -> Option<String> {
        let mut doc = json!({"v": 1, "onsets": self.onsets});
        if self.debt.iter().any(|d| d.last.is_some()) {
            doc["settings_debt"] = json!(self.debt);
        }
        if !self.median.minutes.is_empty() {
            doc["births_median"] = json!(self.median);
        }
        if let Some(storm) = &self.storm {
            doc["storm"] = json!(storm);
        }
        if let Some(land) = &self.land {
            doc["land_pages"] = json!(land);
        }
        if !self.land_clears.is_empty() {
            doc["land_clears"] = json!(self.land_clears);
        }
        self.onset_path
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .map_err(|e| e.to_string())
            .and_then(|()| {
                let opts = fleetd_infra::fs::ReplaceOptions { mode: 0o600 };
                fleetd_infra::fs::replace_atomic(&self.onset_path, doc.to_string().as_bytes(), opts).map_err(|e| e.to_string())
            })
            .err()
            .map(|e| format!("cannot persist stack onsets: {e}"))
    }
}

/// The fixed facts a wake reads: whose threads the card breaks down, and where.
#[derive(Clone)]
struct Front {
    pid: u32,
    proc_root: PathBuf,
    duties: Duties,
    job_parts: crate::PassPartsRead,
    /// Test-only override for [`WAKE_MIN_DEFAULT`].
    wake_min_override: Option<f64>,
}

struct Wake {
    hub: Hub,
    episodes: Arc<Mutex<Episodes>>,
    state_root: PathBuf,
    opener: Opener,
    front: Front,
}

impl Body for Wake {
    /// The subscription: the broken layers below the work, each with its onset, as one key; a new key opens each
    /// layer's obligation (one already open is left as it is).
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let now = secs(ctx.now);
        let mut settings = WakeSettings::load(&self.state_root);
        if let Some(m) = self.front.wake_min_override {
            settings.wake_min = m;
        }
        let stormed = self.storm(&settings);
        let (page, counts) = {
            let hub = hold(&self.hub);
            (view::verdict(&hub, now).0, hub.layers.settings_counts(now))
        };
        let rows: Vec<LayerRow> = page.into_iter().filter(|r| r.layer != "work").collect();
        let mut ep = hold(&self.episodes);
        let mut moved = false;
        if let Some(born) = hold(&self.hub).births.as_mut() {
            moved |= carry_median(&mut ep.median, &mut born.rise);
        }
        // Reserve half the onset file for the other layers and storm. Each pending JSON entry
        // has three u64s (at most 60 digits) plus punctuation. Never grow past our own read cap.
        const MAX_PENDING: usize = ONSET_MAX_BYTES as usize / 2 / COUNTERS.len() / 80;
        let mut backlog = false;
        for (debt, count) in ep.debt.iter_mut().zip(counts) {
            if debt.pending.len() >= MAX_PENDING && count > debt.last {
                backlog = true; // retain the baseline and retry after delivery frees space
                continue;
            }
            moved |= debt.observe(count, now);
        }
        let before = ep.onsets.clone();
        for row in &rows {
            if row.state == LayerState::Broken {
                let at = *ep.onsets.entry(row.layer.clone()).or_insert(now as i64);
                if row.layer == "land" {
                    let mut pages = ep.land.take().filter(|p| p.at == at).unwrap_or(LandPages { at, ..LandPages::default() });
                    let legs: Vec<String> = row.items.iter().filter(|i| i.state == LayerState::Broken).map(|i| i.item.clone()).collect();
                    moved |= pages.legs != legs;
                    pages.legs = legs;
                    let p50 = row.items.iter().find(|i| i.item == P50_LEG).map(|i| i.state);
                    let since = match p50 {
                        Some(LayerState::Broken) => Some(pages.p50_since.filter(|t| *t <= now).unwrap_or(now)),
                        Some(LayerState::Ok) => None,
                        _ => pages.p50_since,
                    };
                    moved |= pages.p50_since != since;
                    pages.p50_since = since;
                    pages.p50_young = since.is_some_and(|t| now - t < settings.p50_page_min * MINUTE_S);
                    pages.measured = hold(&self.hub).land_measures();
                    ep.land = Some(pages);
                }
            } else if ep.land.as_ref().filter(|_| row.layer == "land").map_or_else(|| recovered(row), |p| p.over(row))
                && ep.onsets.remove(&row.layer).is_some()
            {
                let _ = SayBook::open(&self.state_root).clear_prefix(
                    OWES_SAY_KIND,
                    &format!("stack/{}/", row.layer),
                    None,
                    now,
                );
            }
        }
        let over = if ep.onsets.contains_key("land") { None } else { ep.land.take() };
        if let Some(over) = over {
            for seat in over.told {
                ep.land_clears.insert(format!("stack/land/{}/clear/{seat}", over.at), seat);
            }
            moved = true;
        }
        // The open pages read the onsets: a break that began or ended runs them.
        let turned = before != ep.onsets;
        if moved || turned || backlog {
            let said = ep.save_onsets();
            hold(&self.hub).wake_error = said.or_else(|| backlog.then(|| "settings rise backlog full; check the stack lead and delivery".into()));
        }
        let broken: Vec<(String, i64)> =
            rows.iter().filter(|r| r.state == LayerState::Broken).map(|r| (r.layer.clone(), ep.onsets[&r.layer])).collect();
        let key = (!broken.is_empty()).then(|| broken.iter().map(|(n, at)| format!("{n}@{at}")).collect::<Vec<_>>().join(" "));
        let duties = &self.front.duties;
        let work = settings.ask("work", duties);
        let mut obs = ep.settings_rises(work.as_ref().map(|a| a.seat.as_str()), ctx.now);
        obs.extend(ep.land_clear_obligations(ctx.now));
        if broken.iter().any(|(name, _)| name == "land") {
            obs.extend(ep.land.iter().flat_map(|pages| self.land_notices(&settings, pages)));
        }
        for (name, at) in broken.iter().filter(|(name, _)| name != "land") {
            if let Some(asked) = settings.ask(name, duties) { self.opener.follow(&format!("stack/{name}/{at}"), &asked.seat) }
        }
        if key.is_none() || key == ep.key {
            ep.key = key;
            drop(ep);
            return self.open(obs, stormed, turned);
        }
        ep.key = key;
        let open: Vec<String> = broken.iter().map(|(n, at)| format!("stack/{n}/{at}")).collect();
        ep.threads.retain(|id, _| open.contains(id));
        for (name, at) in broken {
            if name == "land" { continue }
            let Some(asked) = settings.ask(&name, duties) else { continue };
            let id = format!("stack/{name}/{at}");
            if name == "hub" && settings.card.enabled && !ep.threads.contains_key(&id) {
                // The first half of the card's front CPU parts, read once as the episode's obligation opens: the page
                // reads the second half when sent, so the parts span the breach and no call waits.
                ep.threads.insert(id.clone(), sample(self.front.pid, &self.front.proc_root, now));
            }
            let due = at as f64 + settings.wake_min * 60.0;
            obs.push(self.page(id, &asked.seat, &name, at, due, 1));
        }
        drop(ep);
        self.open(obs, stormed, true)
    }
}

impl Wake {
    /// The obligation to page `seat` at `due` that `layer` is broken, discharged when that break is over: its onset gone.
    /// A look that does not read `layer` discharges nothing, since a closed id is never opened again.
    fn page(&self, id: String, seat: &str, layer: &str, at: i64, due: f64, notice: u64) -> Obligation {
        let index = layer_index(layer).unwrap_or(0) + 1;
        let (ground, episodes, name) = (Arc::clone(&self.hub), Arc::clone(&self.episodes), layer.to_owned());
        Obligation {
            id,
            owner: seat.to_owned(),
            deadline: safe_epoch_time(due),
            remedy: REMEDY.into(),
            args: json!({"seat": seat, "layer": layer, "at": at, "notice": notice}),
            why: format!("layer {index} {layer} broken since {}; discharged when it reads not broken", clock_hm(Some(at as f64))),
            keep_breached: false,
            revisable: None,
            inputs: vec![Input::Job(LOOK.into()), Input::Job(SUB.into())],
            discharge: Box::new(move |_| {
                if hold(&episodes).onsets.get(&name) == Some(&at) {
                    return Ok(None);
                }
                let page = page_rows(&ground, secs(SystemTime::now()));
                let state = page.iter().find(|r| r.layer == name).map_or("unread", |r| r.state.as_str());
                Ok(Some(format!("{name} reads {state} again")))
            }),
        }
    }

    /// The land breach's next notice, and beside it the same one now when the breach got worse: an open obligation keeps
    /// its deadline, and whichever goes first leaves the other no longer the next. Empty: no seat is named, or no broken
    /// leg may be told yet.
    fn land_notices(&self, settings: &WakeSettings, pages: &LandPages) -> Vec<Obligation> {
        if pages.owed().next().is_none() { return Vec::new() }
        let round = settings.land_notices(&self.front.duties);
        let Some(seat) = (pages.sent as usize).checked_rem(round.len()).and_then(|i| round.get(i)) else { return Vec::new() };
        let n = pages.sent + 1;
        let open = |id: String, due: f64| self.page(id, seat, "land", pages.at, due, n);
        let id = format!("stack/land/{}/{n}", pages.at);
        if !pages.worse() { return vec![open(id, pages.due(settings))] }
        vec![open(format!("{id}/worse"), pages.due(settings)), open(id, pages.last + settings.breach.repeat_min * MINUTE_S)]
    }

    fn open(&self, obs: Vec<Obligation>, stormed: Outcome, mut changed: bool) -> Outcome {
        let failed: Vec<String> = obs
            .into_iter()
            .filter_map(|ob| {
                let (id, owner) = (ob.id.clone(), ob.owner.clone());
                match self.opener.obligate(ob) {
                    Ok(true) => { changed = true; None }
                    Ok(false) => { self.opener.follow(&id, &owner); None }
                    Err(e) => Some(format!("{id}: {e}")),
                }
            })
            .collect();
        match (failed.is_empty(), stormed) {
            (true, _) if changed => Outcome::Changed,
            (true, outcome) => outcome,
            (false, Outcome::Failed(e)) => Outcome::Failed(format!("{e}; {}", failed.join("; "))),
            (false, _) => Outcome::Failed(failed.join("; ")),
        }
    }

    fn storm(&mut self, settings: &WakeSettings) -> Outcome {
        let (storm, read) = {
            let hub = hold(&self.hub);
            (hub.storm.clone(), hub.storm_read.clone())
        };
        let mut ep = hold(&self.episodes);
        if storm != ep.storm {
            ep.storm = storm.clone();
            let said = ep.save_onsets();
            hold(&self.hub).wake_error = said;
        }
        let Some(held) = storm.filter(|s| !s.paged && ep.opened != Some(s.at)) else { return Outcome::Unchanged };
        let Some(Asked { seat, .. }) = settings.ask("hub", &self.front.duties) else { return Outcome::Unchanged };
        ep.opened = Some(held.at);
        drop(ep);
        // What the look read at the storm's first look; a storm held over a restart has only what reads now.
        let (item, from) = match read.filter(|r| r.0 == held.at) {
            Some((_, item, from)) => (Some(item), from),
            None => {
                let hub = hold(&self.hub);
                let item = hub
                    .settings
                    .as_ref()
                    .zip(hub.births.as_ref())
                    .and_then(|(s, b)| births::items(&s.births, b, &[]).into_iter().next());
                (item, hub.births.as_ref().and_then(|b| b.from.clone()))
            }
        };
        let storm = item.as_ref().map_or(births::NAME.to_owned(), |i| format!("{} {} (bar {})", births::NAME, i.reading, i.bar));
        // The storm's frame card: the births by cgroup the look already read, reused, never re-read.
        let facts = Facts {
            pid: self.front.pid,
            proc_root: &self.front.proc_root,
            front: FrontRead::Onset { baseline: None, now: held.at as f64 },
            native: None,
            python_steady: None,
            rungs: None,
            births_from: from.as_ref(),
            clock_job_parts: None,
        };
        let card = item.map_or_else(Vec::new, |i| for_items(&[i], &facts, &settings.card));
        let at = held.at;
        let ob = Obligation {
            id: format!("stack/hub-storm/{at}"),
            owner: seat.clone(),
            deadline: safe_epoch_time(at as f64),
            remedy: REMEDY.into(),
            args: json!({"seat": seat, "layer": "hub", "at": at, "storm": storm, "card": card}),
            why: format!("a births storm since {}: paged at its onset", clock_hm(Some(at as f64))),
            keep_breached: false,
            revisable: None,
            inputs: Vec::new(),
            discharge: Box::new(|_| Ok(None)),
        };
        match self.opener.obligate(ob) {
            Ok(_) => Outcome::Changed,
            Err(e) => Outcome::Failed(format!("stack/hub-storm/{at}: {e}")),
        }
    }
}

fn storm_page(hub: &Hub, episodes: &Mutex<Episodes>, tell: &Tell, b: &Breach, seat: &str, at: i64, storm: &str) -> Answer {
    let mut text = format!(
        "@{seat} layer 1 hub: a births storm since {}: {storm}. Name what spawns it and put a fixer on it. fleet q stack",
        clock_hm(Some(at as f64))
    );
    for line in b.args["card"].as_array().into_iter().flatten().filter_map(Value::as_str) {
        text.push('\n');
        text.push_str(line);
    }
    if let Err(e) = tell(seat, &text, &format!("bones/stack/hub-storm/{at}")) {
        return Answer::Done(format!("storm wake undelivered: {e}"));
    }
    let paged = {
        let mut h = hold(hub);
        if let Some(s) = h.storm.as_mut().filter(|s| s.at == at) {
            s.paged = true;
        }
        h.storm.clone()
    };
    let mut ep = hold(episodes);
    if paged.as_ref().is_some_and(|s| s.at == at) {
        ep.storm = paged;
        let said = ep.save_onsets();
        drop(ep);
        hold(hub).wake_error = said;
    }
    Answer::Done(format!("woke @{seat} for the storm"))
}

/// The median between the look's memory and the onset file: a new process takes the file's, and from then on the file
/// follows the look. `told` is set by the page's delivery and dropped when the median falls. True: write the file.
fn carry_median(kept: &mut Median, rise: &mut Rise) -> bool {
    if !rise.holds(kept) {
        rise.restore(kept);
        return false;
    }
    let mut now = rise.median();
    now.told &= kept.told;
    let moved = now != *kept;
    *kept = now;
    moved
}

fn births_rise_page(state_root: &Path, tell: &Tell, bar: &SeatBar, kind: &str, b: &Breach) -> Answer {
    let (Some(seat), Some(minute), Some(said)) = (
        b.args["seat"].as_str(),
        b.args["minute"].as_i64(),
        b.args["text"].as_str(),
    ) else {
        return Answer::Done("not woken: the births-rise obligation names no seat, minute or text".into());
    };
    // The median page is for whose script it is: the lead of the seat that runs the top spawner, where one is read.
    let lead = b.args["about"].as_str().and_then(|about| bar.leads.as_ref().and_then(|leads| leads(about).into_iter().next()));
    let seat = lead.as_deref().unwrap_or(seat);
    let what = if b.args.get("about").is_some() || kind == "births-sustained" { "births over the bar" } else { "a births rise" };
    let text = format!(
        "@{seat} layer 1 hub: {what} since {}: {said}. Name what spawns it and put a fixer on it. fleet q stack",
        clock_hm(Some(minute as f64 * 60.0))
    );
    match tell(seat, &text, &format!("bones/stack/births-rise/{kind}/{minute}")) {
        Ok(()) => Answer::Done(format!("woke @{seat} for the births rise ({kind})")),
        Err(why) => {
            let look_s = LookSettings::load(state_root).unwrap_or_else(|_| LookSettings::defaults()).look_s;
            Answer::Retry { why: format!("births rise wake undelivered: {why}"), after: safe_duration_secs(look_s) }
        }
    }
}

/// The remedy: one page to the seat naming the layer, how long it has been broken and its broken items, then the card.
/// `bar` is the seat bar's stop arm (births.rs `SeatBar`): only the live resident binds it, so a built or test kernel
/// reads and asks but stops nothing.
fn wake(
    hub: &Hub,
    episodes: &Mutex<Episodes>,
    state_root: &Path,
    front: &Front,
    tell: &Tell,
    bar: &SeatBar,
    b: &Breach,
) -> Answer {
    wake_at(hub, episodes, state_root, front, tell, bar, b, secs(SystemTime::now()))
}

#[allow(clippy::too_many_arguments)]
fn wake_at(
    hub: &Hub,
    episodes: &Mutex<Episodes>,
    state_root: &Path,
    front: &Front,
    tell: &Tell,
    bar: &SeatBar,
    b: &Breach,
    now: f64,
) -> Answer {
    if b.args.get("seat_births").is_some() {
        return seat_births_page(hub, state_root, front, tell, bar, b);
    }
    if let Some(kind) = b.args["settings_rise"].as_str() {
        let seat = b.owner;
        let text = format!("@{seat} layer {} work: {}. Check the census and assign a fix. fleet q stack", LAYERS.len(), b.why);
        if let Err(why) = tell(seat, &text, &format!("bones/{}", b.id)) {
            let look_s = LookSettings::load(state_root).unwrap_or_else(|_| LookSettings::defaults()).look_s;
            return Answer::Retry { why: format!("settings rise wake undelivered: {why}"), after: safe_duration_secs(look_s) };
        }
        if let (Some(i), Some(serial)) = (COUNTERS.iter().position(|&k| k == kind), b.args["serial"].as_u64()) {
            let mut ep = hold(episodes);
            ep.debt[i].pending.remove(&serial);
            let said = ep.save_onsets();
            drop(ep);
            hold(hub).wake_error = said;
        }
        return Answer::Done(format!("woke @{seat} for the settings rise ({kind})"));
    }
    // A births rise over the trailing hour (rise.rs): the look read it and named its parents; this sends it.
    if let Some(kind) = b.args["births_rise"].as_str() {
        let answer = births_rise_page(state_root, tell, bar, kind, b);
        if kind == RiseKind::Sustained.as_str() && matches!(answer, Answer::Done(_)) {
            let mut ep = hold(episodes);
            ep.median.told = true;
            let said = ep.save_onsets();
            drop(ep);
            hold(hub).wake_error = said;
        }
        return answer;
    }
    // A tool call at its memory line (toolcall.rs): the look worded it for the call's own seat.
    if let Some(text) = b.args["tool_call"].as_str() {
        return match tell_once(tell, b.owner, text, b.id) {
            Ok(()) => Answer::Done(format!("told @{}: {}", b.owner, b.why)),
            Err(why) => undelivered(state_root, &why),
        };
    }
    if let (Some(_), Some(text)) = (b.args["guard_fact"].as_str(), b.args["text"].as_str()) {
        return match tell_once(tell, b.owner, text, b.id) {
            Ok(()) => Answer::Done(format!("told @{} of a guard fact over its cap", b.owner)),
            Err(why) => undelivered(state_root, &why),
        };
    }
    if b.args["land_clear"].as_bool() == Some(true) {
        let episode = b.id.split("/clear/").next().unwrap_or(b.id);
        let text = format!("@{} {episode} cleared: {}. fleet q stack", b.owner, b.why);
        if let Err(why) = tell_once(tell, b.owner, &text, b.id) {
            return undelivered(state_root, &why);
        }
        let mut ep = hold(episodes);
        ep.land_clears.remove(b.id);
        let said = ep.save_onsets();
        drop(ep);
        hold(hub).wake_error = said;
        return Answer::Done(format!("told @{} land cleared", b.owner));
    }
    let (Some(seat), Some(layer), Some(at)) = (b.args["seat"].as_str(), b.args["layer"].as_str(), b.args["at"].as_i64()) else {
        return Answer::Done("not woken: the obligation names no seat, layer or onset".into());
    };
    if let Some(storm) = b.args["storm"].as_str() {
        return storm_page(hub, episodes, tell, b, seat, at, storm);
    }
    let page = page_rows(hub, now);
    let Some(row) = page.iter().find(|r| r.layer == layer && r.state == LayerState::Broken) else {
        let state = page.iter().find(|r| r.layer == layer).map_or("unread", |r| r.state.as_str());
        if hold(episodes).onsets.get(layer) == Some(&at) {
            return owed_still(state_root, format!("{layer} reads {state} and its break is not over"));
        }
        return Answer::Done(format!("not woken: {layer} reads {state}"));
    };
    let mut settings = WakeSettings::load(state_root);
    if let Some(m) = front.wake_min_override {
        settings.wake_min = m;
    }
    let (notice, episode) = (b.args["notice"].as_u64().unwrap_or(1), format!("stack/{layer}/{at}"));
    if layer == "land" {
        // Read outside both locks: the routes are duty 8's record. One that does not read holds nothing.
        let routes = hold(hub).land_routes.clone();
        let route = routes.and_then(|r| r.read(&episode).ok().flatten());
        let Some(pages) = hold(episodes).land.clone().filter(|p| p.at == at && p.sent + 1 == notice) else {
            return Answer::Done(format!("not woken: notice {notice} is not the next one"));
        };
        if let Some((after, why)) = pages.wait(&settings, route, now) {
            return Answer::Retry { why, after: safe_duration_secs(after) };
        }
    }
    let baseline = hold(episodes).threads.remove(b.id);
    let clock_job_parts = row
        .items
        .iter()
        .find(|i| i.state == LayerState::Broken && i.item == "bones clock job")
        .and_then(|i| i.reading.split_whitespace().next())
        .map(|job| (job.to_owned(), (front.job_parts)(job)));
    let facts = Facts {
        pid: front.pid,
        proc_root: &front.proc_root,
        front: FrontRead::Onset { baseline: baseline.as_ref(), now },
        native: None,
        python_steady: None,
        rungs: None,
        births_from: None,
        clock_job_parts: clock_job_parts.as_ref(),
    };
    if let Some((debtor, n, id)) = row.items.iter().find(|i| i.state == LayerState::Broken).and_then(|i| i.owes.clone()) {
        let wait_s = if settings.wake_min > 0.0 {
            settings.wake_min * MINUTE_S
        } else {
            LookSettings::load(state_root).unwrap_or_else(|_| LookSettings::defaults()).look_s.max(1.0)
        };
        let say_book = SayBook::open(state_root);
        let debtor_norm = norm_seat(&debtor);
        let about = format!("{}/{debtor_norm}", b.id);
        let _ = say_book.clear_prefix(OWES_SAY_KIND, &format!("{}/", b.id), Some(&about), now);
        let up_target = if norm_seat(seat) != debtor_norm {
            Some(seat.to_owned())
        } else {
            settings.seat().filter(|lead| norm_seat(lead) != debtor_norm).map(str::to_owned)
        };
        let plural = if n == 1 { "" } else { "s" };
        let debtor_text = format!(
            "@{debtor} you owe {n} addressed row{plural} unanswered, oldest row {id}. fleet chat pending lists them: answer, \
             or fleet chat ack {id} done"
        );
        let index = layer_index(layer).unwrap_or(0) + 1;
        let since = clock_hm(Some(at as f64));
        let span = pk_span((now - at as f64).max(0.0));
        let keeper_label = up_target.as_deref().unwrap_or(seat);
        let keeper_text = format!(
            "@{keeper_label} layer {index} {layer} has been broken {span} (since {since}): @{debtor} still owes {n} \
             addressed row{plural} unanswered (oldest row {id}) after 2 wakes. fleet q stack"
        );
        let still = Still::once(now)
            .repeat_after(wait_s)
            .escalate_after(Some(3))
            .up(up_target.into_iter().collect())
            .stop_after_up(true)
            .escalated_text(keeper_text);
        return match say_book.say(OWES_SAY_KIND, &about, &debtor, &debtor_text, &still, |d| {
            let key = format!("{}/{debtor_norm}/{}", b.id, d.notice);
            tell_once(tell, d.to, d.text, &key)
        }) {
            Ok(SayOutcome::Sent { to, notice, escalated: false, .. }) => Answer::Retry {
                why: format!("woke @{to} ({notice}/2) for the rows it owes"),
                after: safe_duration_secs(wait_s),
            },
            Ok(SayOutcome::Sent { to, escalated: true, .. }) => {
                Answer::Done(format!("escalated @{debtor} to layer keeper @{to} after 2 wakes"))
            }
            Ok(SayOutcome::Quiet { next_due: Some(due) } | SayOutcome::Waiting { due }) => Answer::Retry {
                why: format!("waiting before next wake for @{debtor}"),
                after: safe_duration_secs((due - now).max(1.0)),
            },
            Ok(_) => Answer::Done(format!("already escalated @{debtor} for {layer}")),
            Err(why) => undelivered(state_root, &why),
        };
    }
    let index = layer_index(layer).unwrap_or(0) + 1;
    let mut text = format!(
        "layer {index} {layer} has been broken {}, {}: {}. Everything above it rests on it: put a fixer on it before \
         new work starts there (a spawn brief states `LAYER: {layer}` to serve it). fleet q stack",
        pk_span(now - at as f64),
        legs_phrase(row, LayerState::Broken),
        broken_reading(row, Some(now)),
    );
    for line in for_items(&row.items, &facts, &settings.card) {
        text.push('\n');
        text.push_str(&line);
    }
    if layer != "land" {
        return match tell(seat, &format!("@{seat} {text}"), &format!("bones/{}", b.id)) {
            Ok(()) => Answer::Done(format!("woke @{seat}")),
            Err(e) => Answer::Done(format!("wake undelivered: {e}")),
        };
    }
    // The typical wait is the owner's and the lead's both: a round that names one seat a notice told the lead a day late.
    let held_by = settings.ask("land", &front.duties).map(|a| a.seat);
    let owner = held_by.as_deref();
    let typical = hold(episodes).land.as_ref().is_some_and(|p| p.owed().any(|leg| leg == P50_LEG));
    let mut told: Vec<&str> = vec![seat];
    for also in [owner, settings.seat()].into_iter().flatten().filter(|_| typical) {
        if !told.iter().any(|s| norm_seat(s) == norm_seat(also)) { told.push(also) }
    }
    let above = |to: &str| owner.filter(|owner| norm_seat(owner) != norm_seat(to));
    let notice_words = |to: &str| format!(
        "@{to} {text}\nNotice {notice}{}. Route a named cure: `fab task add \"<cure>\" --act \"<next step>\" --due <when> --owner <seat> \
         --ref {episode}`; while that task is open and not yet due, the next notice waits unless land gets worse.",
        above(to).map_or(String::new(), |owner| format!(", escalated from @{owner}"))
    );
    for to in &told {
        let id = if *to == seat { b.id.to_owned() } else { format!("{}/{}", b.id, norm_seat(to)) };
        if let Err(why) = tell_once(tell, to, &notice_words(to), &id) {
            return undelivered(state_root, &why);
        }
    }
    let mut ep = hold(episodes);
    let before = ep.land.clone();
    if let Some(pages) = ep.land.as_mut().filter(|p| p.at == at) {
        pages.went(notice, now);
        for to in told.iter().filter(|to| above(to).is_some()).map(|to| norm_seat(to)) {
            if !pages.told.contains(&to) { pages.told.push(to) }
        }
    }
    let said = ep.save_onsets();
    if said.is_some() {
        // Not on record: the same key again at the next look, or a restart would find this notice done and not counted.
        ep.land = before;
    }
    drop(ep);
    hold(hub).wake_error = said.clone();
    said.map_or_else(|| Answer::Done(format!("woke @{}", told.join(" and @"))), |why| undelivered(state_root, &why))
}

/// One keyed page. A key that already holds a row was sent before a restart, its words having moved since: it went.
fn tell_once(tell: &Tell, seat: &str, text: &str, id: &str) -> Result<(), String> {
    match tell(seat, text, &format!("bones/{id}")) {
        Err(why) if why.starts_with(crate::bnw::REUSED) => Ok(()),
        told => told,
    }
}

/// A page the DM lane refused, or one the file does not hold, is owed still: the same obligation and key, again at the next look.
fn undelivered(state_root: &Path, why: &str) -> Answer {
    owed_still(state_root, format!("wake undelivered: {why}"))
}

fn owed_still(state_root: &Path, why: String) -> Answer {
    let look_s = LookSettings::load(state_root).unwrap_or_else(|_| LookSettings::defaults()).look_s;
    Answer::Retry { why, after: safe_duration_secs(look_s) }
}

fn seat_births_page(hub: &Hub, state_root: &Path, front: &Front, tell: &Tell, bar: &SeatBar, b: &Breach) -> Answer {
    let (Some(seat), Some(step)) = (b.args["seat"].as_str(), b.args["seat_births"].as_str()) else {
        return Answer::Done("not woken: the seat-births obligation names no seat or step".into());
    };
    let run: SeatRun = match serde_json::from_value(b.args["run"].clone()) {
        Ok(run) => run,
        Err(e) => return Answer::Done(format!("not woken: the seat-births run did not read: {e}")),
    };
    let values = file_values(state_root);
    let mut s = births::BirthsSettings::read(&values)
        .or_else(|_| births::BirthsSettings::read(&Map::new()))
        .unwrap_or_else(|e| panic!("the named defaults are within their own bounds: {e}"));
    if let Some(held) = hold(hub).settings.as_ref().map(|l| &l.births) {
        s.seat_window_s = held.seat_window_s;
        s.seat_stop_s = held.seat_stop_s;
        s.seat_lead_s = held.seat_lead_s;
    }
    if step == "lead" {
        return seat_lead_page(state_root, tell, bar, b, &s, &run);
    }
    if run.is_parent_bar(&s) && step == "ask" {
        let seat_mains = run
            .seat
            .as_deref()
            .and_then(|name| bar.mains.as_ref().map(|m| m(name)))
            .unwrap_or_default();
        if seat_mains.contains(&run.read.spawner) {
            return Answer::Done(format!("not woken: pid {} is the seat's own main process", run.read.spawner));
        }
    }
    let (text, did) = if step == "ask" {
        (births::ask_text(&s, &run), String::new())
    } else {
        let (stopped, why) = births::stop_tree(
            &s,
            &run,
            &front.proc_root,
            bar.kill.as_ref(),
            bar.mains.as_ref(),
            u64::from(front.pid),
        );
        let did = why.as_ref().map_or_else(|| format!(": stopped {}", stopped.len()), |why| format!(": not stopped: {why}"));
        (births::stop_text(&s, &run, &stopped, why.as_deref()), did)
    };
    let key_tag = b.args["key_tag"]
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| (run.since as i64).to_string());
    let key = format!("bones/stack/seat-births/{step}/{}/{key_tag}", run.unit);
    match tell(seat, &text, &key) {
        Ok(()) => Answer::Done(format!("{step} @{seat} for {}{did}", run.unit)),
        Err(e) => Answer::Done(format!("seat births {step} undelivered: {e}{did}")),
    }
}

/// The page of an ask nobody answered, to the first live seat of the seat's paging order that is not the seat itself:
/// its project's lead, else the stack wake's own seats. It must reach somebody, so one that did not is sent again.
fn seat_lead_page(state_root: &Path, tell: &Tell, bar: &SeatBar, b: &Breach, s: &BirthsSettings, run: &SeatRun) -> Answer {
    let seat = run.seat.as_deref().unwrap_or("UNKNOWN");
    let lead = bar
        .leads
        .as_ref()
        .map_or_else(Vec::new, |leads| leads(seat))
        .into_iter()
        .chain(WakeSettings::load(state_root).seats)
        .find(|name| !name.is_empty() && !name.eq_ignore_ascii_case(seat));
    let said = &b.args["lead"];
    let asked = said["asked"].as_f64().unwrap_or(run.since);
    let commands: Vec<(String, u64)> = serde_json::from_value(said["commands"].clone()).unwrap_or_default();
    let sent = match &lead {
        Some(lead) => {
            let text = births::lead_text(s, run, lead, asked, said["looks"].as_u64().unwrap_or(0), &commands);
            tell(lead, &text, &format!("bones/{}", b.id))
        }
        None => Err("no project lead, stack.lead_seat, integrator or escalation seat but the seat itself".into()),
    };
    match sent {
        Ok(()) => Answer::Done(format!("lead @{} told of {seat} ({})", lead.unwrap_or_default(), run.unit)),
        Err(why) => Answer::Retry { why: format!("seat births lead undelivered: {why}"), after: safe_duration_secs(s.look_s) },
    }
}

/// Mount the wake over the stack look's held reading `hub` (look.rs `mount`), paging through `tell` (duty 9's DM lane);
/// the card breaks down this process's own threads.
pub fn mount(bones: &Bones, tell: Tell, hub: &Hub) -> Result<(), String> {
    mount_with(bones, tell, hub, Path::new("/proc"), std::process::id())
}

/// The same over a `/proc` and a front pid of the caller's.
pub fn mount_with(bones: &Bones, tell: Tell, hub: &Hub, proc_root: &Path, pid: u32) -> Result<(), String> {
    mount_bar(bones, tell, hub, proc_root, pid, SeatBar::default())
}

pub fn mount_bar(bones: &Bones, tell: Tell, hub: &Hub, proc_root: &Path, pid: u32, bar: SeatBar) -> Result<(), String> {
    mount_with_wake_min(bones, tell, hub, proc_root, pid, bar, None)
}

/// As [`mount_bar`], with a test-only override for [`WAKE_MIN_DEFAULT`] (minutes).
pub fn mount_with_wake_min(
    bones: &Bones,
    tell: Tell,
    hub: &Hub,
    proc_root: &Path,
    pid: u32,
    bar: SeatBar,
    wake_min: Option<f64>,
) -> Result<(), String> {
    let state_root = bones.state_root().to_path_buf();
    let mut held = Episodes { onset_path: state_root.join(".state").join(ONSET_FILE), ..Episodes::default() };
    {
        let mut h = hold(hub);
        h.wake_error = held.read_onsets();
        // A storm held before a restart is the look's to carry on: a run resuming within 120 s of its
        // last look is the same storm, its page already sent or not (births::hold).
        if h.storm.is_none() {
            h.storm = held.storm.clone();
        }
    }
    let episodes = Arc::new(Mutex::new(held));
    let front = Front {
        pid,
        proc_root: proc_root.to_path_buf(),
        duties: bones.duties(),
        job_parts: bones.pass_parts_reader(),
        wake_min_override: wake_min,
    };
    let (ground, eps, root, wake_front, bar, opener) =
        (Arc::clone(hub), Arc::clone(&episodes), state_root.clone(), front.clone(), bar, bones.opener());
    bones.remedy(REMEDY, true, Box::new(move |b: &Breach| {
        let Some(asked) = WakeSettings::load(&root).asks_now(b.args, &wake_front.duties) else {
            return wake(&ground, &eps, &root, &wake_front, &tell, &bar, b);
        };
        if asked.seat != b.owner { opener.reown(b.id, &asked.seat) }
        let mut args = b.args.clone();
        if args.get("seat").is_some() { args["seat"] = json!(asked.seat) }
        let (send, to) = (Arc::clone(&tell), asked.clone());
        let tell: Tell = Arc::new(move |seat: &str, text: &str, key: &str| send(seat, &to.say(text), key));
        wake(&ground, &eps, &root, &wake_front, &tell, &bar, &Breach { id: b.id, owner: &asked.seat, args: &args, why: b.why })
    }))?;
    // A missing lead can become available without either look changing.
    let routing = Input::File(state_root.join("settings.json"));
    let body = Wake { hub: Arc::clone(hub), episodes, state_root, opener: bones.opener(), front };
    bones.mount(
        SUB,
        Mount {
            inputs: vec![Input::Job(LOOK.into()), Input::Job(super::layers::LOOK.into()), routing],
            due_in: None,
            at_start: false,
            doc: "each broken layer opens stack/<layer>/<onset> on the seat that holds it, else the lead".into(),
            body: Box::new(body),
        },
    )?;
    // The look runs at its own mount, before this subscription existed: judge what it read now, once.
    bones.ask(SUB)
}

#[cfg(test)]
mod rise_tests {
    use super::*;

    #[test]
    fn settings_rises_are_independent_and_keep_each_edge_without_a_lead() {
        let mut ep = Episodes::default();
        let now = SystemTime::UNIX_EPOCH;
        let [owed, overdue] = &mut ep.debt;
        assert!(!owed.observe(None, 100.0));
        assert!(owed.observe(Some(5), 100.0));
        assert!(overdue.observe(Some(3), 100.0));
        assert!(owed.pending.is_empty() && overdue.pending.is_empty());
        assert!(!owed.observe(None, 100.0));
        assert!(owed.observe(Some(6), 100.0));
        assert!(!owed.observe(Some(6), 100.0));
        assert!(overdue.observe(Some(1), 100.0));
        assert!(ep.settings_rises(None, now).is_empty());
        ep.debt[0].observe(Some(5), 100.0);
        ep.debt[0].observe(Some(6), 100.0);
        ep.debt[1].observe(Some(2), 100.0);
        let obs = ep.settings_rises(Some("lead"), now);
        assert_eq!(obs.len(), 3);
        assert_ne!(obs[0].id, obs[1].id);
        assert!(obs[..2].iter().all(|ob| ob.why.contains("owed rose from 5 to 6")));
        assert!(obs[2].why.contains("overdue rose from 1 to 2"));
    }

    /// fleetd restarts with every release: a median held only in memory never had its 30 minutes, and one that did
    /// would be told again after each.
    #[test]
    fn the_births_median_neither_blanks_nor_repeats_across_restarts() {
        use super::super::rise::{MinuteSample, RiseSettings};
        let dir = std::env::temp_dir().join(format!("g5-births-median-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let s = RiseSettings { sustained_bar: 350.0, ..BirthsSettings::read(&serde_json::Map::new()).unwrap().rise };
        // One process: it reads the file, then a look and a wake a minute; a page is delivered at once.
        let process = |from: i64, to: i64, births: f64| {
            let mut ep = Episodes { onset_path: dir.join(ONSET_FILE), ..Episodes::default() };
            assert_eq!(ep.read_onsets(), None);
            let (mut rise, mut pages) = (Rise::default(), 0);
            for m in from..to {
                carry_median(&mut ep.median, &mut rise);
                let sample = MinuteSample { at: m as f64 * 60.0, births_per_s: Some(births), ..MinuteSample::default() };
                if rise.observe(&sample, &s).iter().any(|p| p.kind == RiseKind::Sustained) {
                    pages += 1;
                    ep.median.told = true;
                }
                carry_median(&mut ep.median, &mut rise);
                assert_eq!(ep.save_onsets(), None);
            }
            pages
        };
        assert_eq!(process(1000, 1015, 600.0), 0, "15 minutes are not yet 30");
        assert_eq!(process(1016, 1031, 600.0), 1, "the 15 before the restart count");
        assert_eq!(process(1032, 1090, 600.0), 0, "told before the restart, not fallen");
        assert_eq!(process(1091, 1130, 100.0), 0);
        assert_eq!(process(1131, 1170, 600.0), 1, "it fell, so it is told again");
        // A restart inside a minute: the new process's first look reads that minute again, and the kept reading stands.
        assert_eq!(process(1970, 2012, 100.0), 0);
        assert_eq!(process(2012, 2027, 700.0), 1);
        assert_eq!(process(2026, 2027, 100.0), 0);
        assert_eq!(process(2027, 2028, 700.0), 0, "one reading of a minute, however often it restarts");
    }

    #[test]
    fn settings_rise_retries_across_restart_then_stays_quiet() {
        let dir = std::env::temp_dir().join(format!("g5-settings-rise-{}", std::process::id()));
        let fresh = || Episodes { onset_path: dir.join(ONSET_FILE), ..Episodes::default() };
        let mut ep = fresh();
        ep.debt[0].observe(Some(0), 99.0);
        ep.debt[0].observe(Some(1), 100.0);
        assert_eq!(ep.save_onsets(), None);
        let calls = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&calls);
        let tell: Tell = Arc::new(move |seat, text, key| {
            hold(&seen).push((seat.to_owned(), text.to_owned(), key.to_owned()));
            if hold(&seen).len() == 1 { Err("offline".into()) } else { Ok(()) }
        });
        let attempt = || {
            let mut restored = fresh();
            assert_eq!(restored.read_onsets(), None);
            assert!(!restored.debt[0].observe(Some(1), 101.0));
            let ob = restored.settings_rises(Some("lead"), SystemTime::UNIX_EPOCH).pop().unwrap();
            let breach = Breach { id: &ob.id, owner: &ob.owner, args: &ob.args, why: &ob.why };
            let front = Front { pid: 1, proc_root: dir.clone(), duties: Duties::new(&dir, Arc::new(|_| None), Arc::new(|_| None)), job_parts: Arc::new(|_| Vec::new()), wake_min_override: None };
            let bar = SeatBar::default();
            wake(&Hub::default(), &Mutex::new(restored), &dir, &front, &tell, &bar, &breach)
        };
        assert!(matches!(attempt(), Answer::Retry { .. }));
        assert!(matches!(attempt(), Answer::Done(_)));
        let calls = hold(&calls);
        assert_eq!(calls[0], calls[1]);
        assert_eq!(calls[0].2, "bones/stack/settings-rise/owed/100");
        let mut done = fresh();
        assert_eq!(done.read_onsets(), None);
        assert!(!done.debt[0].observe(Some(1), 102.0));
        assert!(done.settings_rises(Some("lead"), SystemTime::UNIX_EPOCH).is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_undelivered_rise_retries_at_the_look_interval_with_the_same_key() {
        let dir = std::env::temp_dir().join(format!("g5-wake-rise-retry-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("settings.json"), json!({"stack.look_s": 17}).to_string()).unwrap();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&calls);
        let tell: Tell = Arc::new(move |seat, text, key| {
            let mut seen = hold(&seen);
            seen.push((seat.to_owned(), text.to_owned(), key.to_owned()));
            if seen.len() == 1 { Err("fixture temporarily unavailable".into()) } else { Ok(()) }
        });
        let args = json!({"seat": "lead-a", "births_rise": "births", "minute": 100, "text": "original rise reading"});
        let breach = Breach {
            id: "stack/births-rise/births/100",
            owner: "lead-a",
            args: &args,
            why: "rise qualified",
        };
        let first = births_rise_page(&dir, &tell, &SeatBar::default(), "births", &breach);
        let second = births_rise_page(&dir, &tell, &SeatBar::default(), "births", &breach);
        std::fs::remove_dir_all(&dir).unwrap();

        assert!(matches!(first, Answer::Retry { why, after }
            if why.contains("fixture temporarily unavailable") && after == std::time::Duration::from_secs(17)));
        assert!(matches!(second, Answer::Done(text) if text.contains("woke @lead-a")));
        let calls = hold(&calls);
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0], calls[1]);
        assert_eq!(calls[0].0, "lead-a");
        assert!(calls[0].1.contains("original rise reading"));
        assert_eq!(calls[0].2, "bones/stack/births-rise/births/100");
    }
}

#[cfg(test)]
mod hardening_w2_tests {
    use super::*;
    #[test]
    fn the_land_onset_survives_a_restart() {
        let dir = std::env::temp_dir().join(format!("g5-wake-land-onset-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".state")).unwrap();
        let path = dir.join(".state").join(ONSET_FILE);
        let mut ep = Episodes { onset_path: path.clone(), ..Episodes::default() };
        ep.onsets.insert("land".into(), 1_797_482_000);
        assert_eq!(ep.save_onsets(), None);
        let mut again = Episodes { onset_path: path, ..Episodes::default() };
        let said = again.read_onsets();
        assert_eq!(again.onsets.get("land"), Some(&1_797_482_000), "the kept land onset reads back after a restart ({said:?})");
        let _ = std::fs::remove_dir_all(&dir);
    }


    #[test]
    fn wake_run_does_not_panic_on_huge_persisted_onset() {

        let dir = std::env::temp_dir().join(format!("g5-wake-onset-ovf-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".state")).unwrap();
        std::fs::write(
            dir.join("settings.json"),
            json!({"stack.lead_seat": "lead"}).to_string(),
        )
        .unwrap();
        let bones = Bones::start(&dir).unwrap();
        let hub = Hub::default();
        {
            let mut h = hold(&hub);
            h.at = Some(1.0);
            h.settings = Some(super::super::look::LookSettings::defaults());
        }
        let mut ep = Episodes {
            onset_path: dir.join(".state").join(ONSET_FILE),
            ..Episodes::default()
        };
        ep.onsets.insert("hub".into(), i64::MAX);
        let mut body = Wake {
            hub: Arc::clone(&hub),
            episodes: Arc::new(Mutex::new(ep)),
            state_root: dir.clone(),
            opener: bones.opener(),
            front: Front {
                pid: std::process::id(),
                proc_root: dir.join("proc"),
                duties: Duties::new(&dir, Arc::new(|_| None), Arc::new(|_| None)),
                job_parts: Arc::new(|_| Vec::new()),
                wake_min_override: None,
            },
        };
        let mut ctx = Ctx::for_test(SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000));
        let out = body.run(&mut ctx);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(matches!(out, Outcome::Changed), "expected Changed, got {out:?}");
    }

    #[test]
    fn an_owes_break_pages_the_agent_who_owes_and_a_deaf_one_the_keeper() {
        use super::super::layers::Taken;
        use super::super::needs::{CommsSeat, Read};
        let dir = std::env::temp_dir().join(format!("g5-wake-owes-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("settings.json"), json!({"stack.breach_breakdown": false}).to_string()).unwrap();
        let now = secs(SystemTime::now());
        let paged = |wake_path: &str| {
            let calls = Arc::new(Mutex::new(Vec::new()));
            let seen = Arc::clone(&calls);
            let tell: Tell = Arc::new(move |seat, text, key| {
                hold(&seen).push((seat.to_owned(), text.to_owned(), key.to_owned()));
                Ok(())
            });
            let hub = Hub::default();
            {
                let mut h = hold(&hub);
                h.layers.bound.comms = true;
                h.layers.comms = Some(Taken {
                    asked: now,
                    good: Some((
                        now,
                        vec![CommsSeat {
                            seat: "node-a".into(),
                            wake: Read::Known(wake_path.into()),
                            owed: Read::Known(Some((5, now - 7200.0, "abc123".into()))),
                            in_a_turn: Read::Known(false),
                            walled_until: None,
                        }],
                    )),
                    why: None,
                });
            }
            let front = Front {
                pid: std::process::id(),
                proc_root: dir.join("proc"),
                duties: Duties::new(&dir, Arc::new(|_| None), Arc::new(|_| None)),
                job_parts: Arc::new(|_| Vec::new()),
                wake_min_override: None,
            };
            let args = json!({"seat": "node-b", "layer": "comms", "at": now as i64, "notice": 1});
            let breach = Breach { id: "stack/comms/1", owner: "node-b", args: &args, why: "broken" };
            let said = wake(&hub, &Mutex::new(Episodes::default()), &dir, &front, &tell, &SeatBar::default(), &breach);
            let seen = hold(&calls).clone();
            (said, seen)
        };
        let (said, owed) = paged("WORKING");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            matches!(said, Answer::Retry { .. }),
            "first live debtor wake must stay open via Retry so an ignored break escalates"
        );
        assert_eq!(owed.len(), 1, "one page, to one seat: {owed:?}");
        assert_eq!(owed[0].0, "node-a", "the page goes to the agent who owes, not the keeper: {owed:?}");
        assert!(
            owed[0].1.contains("5 addressed rows") && owed[0].1.contains("abc123") && owed[0].1.contains("fleet chat pending"),
            "the owed page carries its count, the oldest id and the way to answer: {}",
            owed[0].1
        );
        assert!(!owed[0].1.contains("put a fixer on it"), "no frame card and no fixer ask on the owed page");
        let (_, deaf) = paged("DEAF");
        assert_eq!(deaf.len(), 1, "a DEAF seat is still paged, once: {deaf:?}");
        assert_eq!(deaf[0].0, "node-b", "a DEAF seat cannot read a page: the keeper keeps it: {deaf:?}");
    }

    #[test]
    fn an_ignored_owes_break_wakes_debtor_twice_then_escalates_once_to_keeper() {
        use super::super::layers::Taken;
        use super::super::needs::{CommsSeat, Read};
        let dir = std::env::temp_dir().join(format!("g5-wake-owes-esc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("settings.json"),
            json!({"stack.breach_breakdown": false}).to_string(),
        )
        .unwrap();
        let t0 = 1_798_400_000.0;
        let onset = (t0 - 600.0) as i64;
        let wait_s = 600.0;
        let calls = Arc::new(Mutex::new(Vec::<(String, String, String)>::new()));
        let seen = Arc::clone(&calls);
        let tell: Tell = Arc::new(move |seat, text, key| {
            hold(&seen).push((seat.to_owned(), text.to_owned(), key.to_owned()));
            Ok(())
        });
        let make_hub = |now: f64, debtor: &str, wake_path: &str, count: i64| {
            let hub = Hub::default();
            {
                let mut h = hold(&hub);
                h.layers.bound.comms = true;
                h.layers.comms = Some(Taken {
                    asked: now,
                    good: Some((
                        now,
                        vec![CommsSeat {
                            seat: debtor.into(),
                            wake: Read::Known(wake_path.into()),
                            owed: Read::Known(Some((count, now - 7200.0, "row789".into()))),
                            in_a_turn: Read::Known(false),
                            walled_until: None,
                        }],
                    )),
                    why: None,
                });
            }
            hub
        };
        let front = Front {
            pid: std::process::id(),
            proc_root: dir.join("proc"),
            duties: Duties::new(&dir, Arc::new(|_| None), Arc::new(|_| None)),
            job_parts: Arc::new(|_| Vec::new()),
            wake_min_override: None,
        };
        let episodes = Mutex::new(Episodes::default());
        let args = json!({"seat": "node-b", "layer": "comms", "at": onset, "notice": 1});
        let breach = Breach { id: "stack/comms/1798399400", owner: "node-b", args: &args, why: "broken" };

        // Step 1: first fire -> pages debtor #1, NOT keeper, returns Retry (after 10m wait).
        let hub1 = make_hub(t0, "node-a", "WORKING", 5);
        let ans1 = wake_at(&hub1, &episodes, &dir, &front, &tell, &SeatBar::default(), &breach, t0);
        assert!(matches!(ans1, Answer::Retry { .. }), "first debtor wake must Retry, not Done");
        assert_eq!(hold(&calls).len(), 1, "step 1: 1 page total");
        assert_eq!(hold(&calls)[0].0, "node-a", "step 1: goes to debtor");

        // Early tick before wait elapses -> 0 extra pages, still Retry.
        let hub_early = make_hub(t0 + 60.0, "node-a", "WORKING", 5);
        let ans_early = wake_at(&hub_early, &episodes, &dir, &front, &tell, &SeatBar::default(), &breach, t0 + 60.0);
        assert!(matches!(ans_early, Answer::Retry { .. }), "early tick must stay Retry");
        assert_eq!(hold(&calls).len(), 1, "early tick must send 0 extra pages");

        // Step 2: after wait, still broken with same debtor -> pages debtor #2, NOT keeper, still Retry.
        let t2 = t0 + wait_s;
        let hub2 = make_hub(t2, "node-a", "WORKING", 5);
        let ans2 = wake_at(&hub2, &episodes, &dir, &front, &tell, &SeatBar::default(), &breach, t2);
        assert!(matches!(ans2, Answer::Retry { .. }), "second debtor wake must Retry before keeper escalation");
        assert_eq!(hold(&calls).len(), 2, "step 2: 2 pages total");
        assert_eq!(hold(&calls)[1].0, "node-a", "step 2: second page goes to debtor");
        let (k0, k1) = {
            let log = hold(&calls);
            (log[0].2.clone(), log[1].2.clone())
        };
        assert_ne!(k0, k1, "step 2 must use a distinct delivery key");

        // Step 3: after another wait, still broken with same debtor -> escalates ONCE to keeper naming debtor, count, id, since-when.
        let t3 = t0 + 2.0 * wait_s;
        let hub3 = make_hub(t3, "node-a", "WORKING", 5);
        let ans3 = wake_at(&hub3, &episodes, &dir, &front, &tell, &SeatBar::default(), &breach, t3);
        assert!(matches!(ans3, Answer::Done(_)), "keeper escalation must end Done");
        assert_eq!(hold(&calls).len(), 3, "step 3: 3 pages total (2 debtor + 1 keeper)");
        assert_eq!(hold(&calls)[2].0, "node-b", "step 3: goes to layer keeper");
        let keeper_msg = hold(&calls)[2].1.clone();
        assert!(
            keeper_msg.contains("@node-a")
                && keeper_msg.contains("5 addressed rows")
                && keeper_msg.contains("row789")
                && keeper_msg.contains(&clock_hm(Some(onset as f64))),
            "keeper escalation must name debtor, count, oldest id, and since-when: {keeper_msg}"
        );

        // Step 4: further ticks while still broken -> 0 extra pages, Done.
        let t4 = t0 + 3.0 * wait_s;
        let hub4 = make_hub(t4, "node-a", "WORKING", 5);
        let ans4 = wake_at(&hub4, &episodes, &dir, &front, &tell, &SeatBar::default(), &breach, t4);
        assert!(matches!(ans4, Answer::Done(_)), "post-escalation tick must stay Done");
        assert_eq!(hold(&calls).len(), 3, "no extra pages after keeper notified once");

        // Recovery before escalation: a fresh episode that recovers after wake #1 never pages keeper,
        // and a debtor turning DEAF after wake #1 falls through to the layer keeper immediately.
        let onset2 = (t4 + 100.0) as i64;
        let args2 = json!({"seat": "node-b", "layer": "comms", "at": onset2, "notice": 1});
        let breach2 = Breach { id: "stack/comms/1798401900", owner: "node-b", args: &args2, why: "broken" };
        let hub_w1 = make_hub(t4 + 700.0, "node-c", "WORKING", 2);
        let a_w1 = wake_at(&hub_w1, &episodes, &dir, &front, &tell, &SeatBar::default(), &breach2, t4 + 700.0);
        assert!(matches!(a_w1, Answer::Retry { .. }));
        assert_eq!(hold(&calls).len(), 4);
        assert_eq!(hold(&calls)[3].0, "node-c");
        let hub_deaf = make_hub(t4 + 1300.0, "node-c", "DEAF", 2);
        let a_deaf = wake_at(&hub_deaf, &episodes, &dir, &front, &tell, &SeatBar::default(), &breach2, t4 + 1300.0);
        assert!(matches!(a_deaf, Answer::Done(_)), "DEAF debtor falls through to keeper");
        assert_eq!(hold(&calls).len(), 5);
        assert_eq!(hold(&calls)[4].0, "node-b");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
