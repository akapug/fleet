//! The stack wake (gen3 bones stack `_mount_wake` and its `frame_card`), on the bones clock: the
//! `timer:kernel:sub:stack-wake` subscription over the stack look (`timer:kernel:tick:stack-hub`, look.rs) and the
//! `stack-wake` remedy. It judges the page `fleet q stack` prints (view.rs `verdict`), never a page of its own.
//!
//! THE WAKE. A layer below the work that reads broken has an onset (its first broken look, kept in `.state/stack-onsets.json`
//! so a restart keeps one id and wakes no one twice). Each new set of broken layers opens `stack/<layer>/<onset>` on the
//! lead seat (`stack.lead_seat`, else `seats.integrator_seat`, else `tasks.trunk_keeper.escalation_seat`), due
//! `stack.wake_min` after the onset and discharged when the layer no longer reads broken. Its remedy pages the seat ONCE:
//! the layer, how long it has been broken and its broken items, then the frame card (`framecard::for_items`): each broken
//! item's number by its own parts, then FRAME. A hub obligation takes the front's thread read as it opens
//! (`framecard::sample`), so the page reads the front's CPU parts over the breach's own window and never waits. Every
//! setting is read from settings.json at each run, never once at start.
//!
//! THE STORM (gen3 hotfix 101e0cb2e15f, FIX 673018347891). A births storm (births.rs) is held by the hub look itself, so a
//! storm that ended before this subscription ran is still held; this pages it ONCE, at its onset, not `stack.wake_min`
//! later: `stack/hub-storm/<onset>` with the births item's reading and bar as the look read them and the frame card of
//! the slice that look took. The held storm rides in the onset file with whether it was paged, so a restart mid-storm
//! pages nothing twice. The land onset from main's red run waits on the keeper's main projection.
//!
//! THE RISE (rise.rs, gap-hub-load-pages-fork-rate.json). The hub look opens `stack/births-rise/<kind>/<minute>` on the
//! lead seat when births or short-lived cores stay over a multiple of the trailing hour; this sends the text it read
//! and retries an undelivered page on the same obligation and delivery key.

use super::births::{self, Kill, Mains, SeatBar, SeatRun, Storm};
use super::framecard::{for_items, sample, Facts, FrameCardSettings, FrontRead, Sample};
use super::look::{safe_duration_secs, Held as Hub, LookSettings, LOOK};
use super::{broken_reading, view, LayerRow, LayerState, LAYERS};
use crate::bnw::Tell;
use crate::clock::{hold, Body, Ctx, Input, Mount, Outcome};
use crate::kernel::{clock_hm, secs, Answer, Breach, Obligation};
use crate::settings::file_values;
use fleetd_infra::time::pk_span;
use crate::{Bones, Opener};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

/// The stack wake subscription's ledger id. The front names it when it does NOT mount the wake (task/13744), so it is
/// public beside `ONSET_FILE`.
pub const SUB: &str = "timer:kernel:sub:stack-wake";
const REMEDY: &str = "stack-wake";
/// The resident small state the onsets live in, under the state root's `.state` (gen3's state dir).
pub const ONSET_FILE: &str = "stack-onsets.json";
const ONSET_MAX_BYTES: u64 = 4 << 20;
fn safe_epoch_time(epoch_s: f64) -> SystemTime {
    crate::clock::safe_system_time(epoch_s)
}

/// The wake's settings, each at gen3's shipped default; a key absent, of another type or outside its catalog bounds keeps
/// the default (gen3 `pk.setting_or`).
#[derive(Clone, Debug, PartialEq)]
pub struct WakeSettings {
    /// `stack.wake_min` (10, 0..10080): minutes a layer stays broken before its one wake.
    pub wake_min: f64,
    /// The wake's seat, in order: `stack.lead_seat`, `seats.integrator_seat`, `tasks.trunk_keeper.escalation_seat`.
    pub seats: [String; 3],
    pub card: FrameCardSettings,
}

impl WakeSettings {
    pub fn from_values(values: &Map<String, Value>) -> Self {
        let wake_min = values.get("stack.wake_min").and_then(Value::as_f64).filter(|v| (0.0..=10080.0).contains(v));
        let text = |key: &str| values.get(key).and_then(Value::as_str).map_or(String::new(), |s| s.trim().to_owned());
        Self {
            wake_min: wake_min.unwrap_or(10.0),
            seats: [text("stack.lead_seat"), text("seats.integrator_seat"), text("tasks.trunk_keeper.escalation_seat")],
            card: FrameCardSettings::from_values(values),
        }
    }

    /// The settings file under `state_root` as it reads now.
    pub fn load(state_root: &Path) -> Self {
        Self::from_values(&file_values(state_root))
    }

    /// Who the stack wakes; None: no seat is named, and no wake goes.
    pub fn seat(&self) -> Option<&str> {
        self.seats.iter().map(String::as_str).find(|s| !s.is_empty())
    }
}

/// The page `fleet q stack` prints now, from the look's held reading.
fn page_rows(hub: &Hub, now: f64) -> Vec<LayerRow> {
    view::verdict(&hold(hub), now).0
}

/// A layer's break is over when it reads no broken item and at least one item it does read is ok: a reading gen5 does not
/// take yet (UNMEASURED beside it) neither holds a break open nor ends one, and a stale whole-layer read keeps its onset.
fn recovered(row: &LayerRow) -> bool {
    row.state != LayerState::Broken && row.items.iter().any(|i| i.state == LayerState::Ok)
}

/// What the wake holds between its runs: the onsets, the subscription's last key, each hub obligation's onset thread read.
#[derive(Default)]
struct Episodes {
    onsets: BTreeMap<String, i64>,
    onset_path: PathBuf,
    /// The subscription's last key: the broken layers with their onsets, `hub@1794400690 land@...`.
    key: Option<String>,
    threads: BTreeMap<String, Sample>,
    /// The births storm as the file holds it (gen3 `_read_storm`), and the onset this process opened its page for.
    storm: Option<Storm>,
    opened: Option<i64>,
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
        // A malformed storm is none (gen3 `_read_storm`).
        self.storm = doc
            .get("storm")
            .and_then(|s| serde_json::from_value::<Storm>(s.clone()).ok())
            .filter(|s| s.seen.is_finite());
        let Some(rows) = doc.get("onsets").and_then(Value::as_object).filter(|_| doc.get("v") == Some(&json!(1))) else {
            return Some("onset file has no v1 onsets mapping; current breaks start in memory".into());
        };
        for (name, _) in LAYERS.iter().filter(|(n, _)| *n != "land") {
            if let Some(at) = rows.get(*name).and_then(Value::as_f64).filter(|a| a.is_finite() && *a >= 0.0) {
                self.onsets.insert((*name).into(), at as i64);
            }
        }
        (self.onsets.len() != rows.len()).then(|| "some onset rows are invalid; current or new breaks start in memory".into())
    }

    /// One write per transition: the file keeps the CURRENT episodes, not an event log. A failed write keeps the id in
    /// memory and says so on `fleet q stack`.
    fn save_onsets(&self) -> Option<String> {
        let mut doc = json!({"v": 1, "onsets": self.onsets});
        if let Some(storm) = &self.storm {
            doc["storm"] = json!(storm);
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
        let settings = WakeSettings::load(&self.state_root);
        let stormed = self.storm(&settings);
        let rows: Vec<LayerRow> = page_rows(&self.hub, now).into_iter().filter(|r| r.layer != "work").collect();
        let mut ep = hold(&self.episodes);
        let before = ep.onsets.clone();
        for row in &rows {
            if row.state == LayerState::Broken {
                ep.onsets.entry(row.layer.clone()).or_insert(now as i64);
            } else if recovered(row) {
                ep.onsets.remove(&row.layer);
            }
        }
        if before != ep.onsets {
            let said = ep.save_onsets();
            hold(&self.hub).wake_error = said;
        }
        let broken: Vec<(String, i64)> =
            rows.iter().filter(|r| r.state == LayerState::Broken).map(|r| (r.layer.clone(), ep.onsets[&r.layer])).collect();
        let key = (!broken.is_empty()).then(|| broken.iter().map(|(n, at)| format!("{n}@{at}")).collect::<Vec<_>>().join(" "));
        if key.is_none() || key == ep.key {
            ep.key = key;
            return stormed;
        }
        ep.key = key;
        let open: Vec<String> = broken.iter().map(|(n, at)| format!("stack/{n}/{at}")).collect();
        ep.threads.retain(|id, _| open.contains(id));
        let Some(seat) = settings.seat().map(str::to_owned) else { return stormed };
        let mut obs = Vec::new();
        for (name, at) in broken {
            let id = format!("stack/{name}/{at}");
            if name == "hub" && settings.card.enabled && !ep.threads.contains_key(&id) {
                // The first half of the card's front CPU parts, read once as the episode's obligation opens: the page
                // reads the second half when sent, so the parts span the breach and no call waits.
                ep.threads.insert(id.clone(), sample(self.front.pid, &self.front.proc_root, now));
            }
            let index = LAYERS.iter().position(|(n, _)| *n == name).unwrap_or(0) + 1;
            let (ground, layer) = (Arc::clone(&self.hub), name.clone());
            let due = at as f64 + settings.wake_min * 60.0;
            obs.push(Obligation {
                id,
                owner: seat.clone(),
                deadline: safe_epoch_time(due),
                remedy: REMEDY.into(),
                args: json!({"seat": seat, "layer": name, "at": at}),
                why: format!("layer {index} {name} broken since {}; discharged when it reads not broken", clock_hm(Some(at as f64))),
                keep_breached: false,
                revisable: None,
                inputs: vec![Input::Job(LOOK.into())],
                discharge: Box::new(move |_| {
                    let now = secs(SystemTime::now());
                    Ok(page_rows(&ground, now)
                        .into_iter()
                        .find(|r| r.layer == layer && r.state != LayerState::Broken)
                        .map(|r| format!("{layer} reads {} again", r.state.as_str())))
                }),
            });
        }
        drop(ep);
        let failed: Vec<String> = obs
            .into_iter()
            .filter_map(|ob| {
                let id = ob.id.clone();
                self.opener.obligate(ob).err().map(|e| format!("{id}: {e}"))
            })
            .collect();
        match (failed.is_empty(), stormed) {
            (true, _) => Outcome::Changed,
            (false, Outcome::Failed(e)) => Outcome::Failed(format!("{e}; {}", failed.join("; "))),
            (false, _) => Outcome::Failed(failed.join("; ")),
        }
    }
}

impl Wake {
    /// The storm the look holds (gen3 stack.py `_storm`): kept in the onset file as it moves, and its one page opened at
    /// its onset while it is not paged and a seat is named.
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
        let Some(seat) = settings.seat().map(str::to_owned) else { return Outcome::Unchanged };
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

/// The storm's one page (gen3 stack.py `wake`'s storm arm): what the look read at its onset, whether or not it still
/// blows. Once delivered the held storm is marked paged, in the hub and the onset file.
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

fn births_rise_page(state_root: &Path, tell: &Tell, kind: &str, b: &Breach) -> Answer {
    let (Some(seat), Some(minute), Some(said)) = (
        b.args["seat"].as_str(),
        b.args["minute"].as_i64(),
        b.args["text"].as_str(),
    ) else {
        return Answer::Done("not woken: the births-rise obligation names no seat, minute or text".into());
    };
    let text = format!(
        "@{seat} layer 1 hub: a births rise since {}: {said}. Name what spawns it and put a fixer on it. fleet q stack",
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
    // The seat bar's ask and stop (gen3 stack.py `wake`'s seat_births arm): the look opened the obligation, this pages
    // the seat — the ask names the spawner and the cure; the stop SIGSTOPs the spawner's tree first, then names the
    // exact SIGCONT.
    if b.args.get("seat_births").is_some() {
        return seat_births_page(state_root, front, tell, bar, b);
    }
    // A births rise over the trailing hour (rise.rs): the look read it and named its parents; this sends it.
    if let Some(kind) = b.args["births_rise"].as_str() {
        return births_rise_page(state_root, tell, kind, b);
    }
    let (Some(seat), Some(layer), Some(at)) = (b.args["seat"].as_str(), b.args["layer"].as_str(), b.args["at"].as_i64()) else {
        return Answer::Done("not woken: the obligation names no seat, layer or onset".into());
    };
    if let Some(storm) = b.args["storm"].as_str() {
        return storm_page(hub, episodes, tell, b, seat, at, storm);
    }
    let now = secs(SystemTime::now());
    let page = page_rows(hub, now);
    let Some(row) = page.iter().find(|r| r.layer == layer && r.state == LayerState::Broken) else {
        let state = page.iter().find(|r| r.layer == layer).map_or("unread", |r| r.state.as_str());
        return Answer::Done(format!("not woken: {layer} reads {state}"));
    };
    let baseline = hold(episodes).threads.remove(b.id);
    let settings = WakeSettings::load(state_root);
    let facts = Facts {
        pid: front.pid,
        proc_root: &front.proc_root,
        front: FrontRead::Onset { baseline: baseline.as_ref(), now },
        native: None,
        python_steady: None,
        rungs: None,
        births_from: None,
    };
    let index = LAYERS.iter().position(|(n, _)| *n == layer).unwrap_or(0) + 1;
    let mut text = format!(
        "@{seat} layer {index} {layer} has been broken {}: {}. Everything above it rests on it: put a fixer on it before new \
         work starts there (a spawn brief states `LAYER: {layer}` to serve it). fleet q stack",
        pk_span(now - at as f64),
        broken_reading(row, Some(now)),
    );
    for line in for_items(&row.items, &facts, &settings.card) {
        text.push('\n');
        text.push_str(&line);
    }
    match tell(seat, &text, &format!("bones/stack/{layer}/{at}")) {
        Ok(()) => Answer::Done(format!("woke @{seat}")),
        Err(e) => Answer::Done(format!("wake undelivered: {e}")),
    }
}

/// The seat bar's one page (gen3 stack.py `wake`'s seat_births arm): the ask carries what spawns, what it spawns, the
/// cure and what comes next; the stop SIGSTOPs the spawner's tree first, then tells the seat the exact SIGCONT — or
/// why nothing was stopped.
fn seat_births_page(
    state_root: &Path,
    front: &Front,
    tell: &Tell,
    bar: &SeatBar,
    b: &Breach,
) -> Answer {
    let (Some(seat), Some(step)) = (b.args["seat"].as_str(), b.args["seat_births"].as_str()) else {
        return Answer::Done("not woken: the seat-births obligation names no seat or step".into());
    };
    let run: SeatRun = match serde_json::from_value(b.args["run"].clone()) {
        Ok(run) => run,
        Err(e) => return Answer::Done(format!("not woken: the seat-births run did not read: {e}")),
    };
    let stop_on = b.args["stop_on"].as_bool().unwrap_or(true);
    // The births keys as the settings file reads now (gen3 `setting` at wake time), the named defaults when it does not.
    let values = file_values(state_root);
    let s = births::BirthsSettings::read(&values)
        .or_else(|_| births::BirthsSettings::read(&Map::new()))
        .unwrap_or_else(|e| panic!("the named defaults are within their own bounds: {e}"));
    let text = if step == "ask" {
        births::ask_text(&s, &run, stop_on)
    } else {
        let (stopped, why) = births::stop_tree(
            &s,
            &run,
            &front.proc_root,
            bar.kill.as_ref(),
            bar.mains.as_ref(),
            u64::from(front.pid),
        );
        births::stop_text(&s, &run, &stopped, why.as_deref())
    };
    let key = format!("bones/stack/seat-births/{step}/{}/{}", run.unit, run.since as i64);
    match tell(seat, &text, &key) {
        Ok(()) => Answer::Done(format!("{step} @{seat} for {}", run.unit)),
        Err(e) => Answer::Done(format!("seat births {step} undelivered: {e}")),
    }
}

/// Mount the wake over the stack look's held reading `hub` (look.rs `mount`), paging through `tell` (duty 9's DM lane);
/// the card breaks down this process's own threads.
pub fn mount(bones: &Bones, tell: Tell, hub: &Hub) -> Result<(), String> {
    mount_with(bones, tell, hub, Path::new("/proc"), std::process::id())
}

/// The same over a `/proc` and a front pid of the caller's.
pub fn mount_with(bones: &Bones, tell: Tell, hub: &Hub, proc_root: &Path, pid: u32) -> Result<(), String> {
    mount_kill(bones, tell, hub, proc_root, pid, None, None)
}

/// The same with the seat bar's signaller and seat-main reader bound (gen3 stack.py `_mount_wake`'s `kill` and
/// `births.stop_tree`'s `mains`): only the live resident binds them, so a built or test kernel reads and asks but
/// stops nothing.
pub fn mount_kill(
    bones: &Bones,
    tell: Tell,
    hub: &Hub,
    proc_root: &Path,
    pid: u32,
    kill: Option<Kill>,
    mains: Option<Mains>,
) -> Result<(), String> {
    let state_root = bones.state_root().to_path_buf();
    let mut held = Episodes { onset_path: state_root.join(".state").join(ONSET_FILE), ..Episodes::default() };
    {
        let mut h = hold(hub);
        h.wake_error = held.read_onsets();
        // A storm held before a restart is the look's to carry on: a run resuming within stack.hub.births_storm_s of its
        // last look is the same storm, its page already sent or not (births::hold).
        if h.storm.is_none() {
            h.storm = held.storm.clone();
        }
    }
    let episodes = Arc::new(Mutex::new(held));
    let front = Front { pid, proc_root: proc_root.to_path_buf() };
    let bar = SeatBar { kill, mains };
    let (ground, eps, root, wake_front, bar) =
        (Arc::clone(hub), Arc::clone(&episodes), state_root.clone(), front.clone(), bar);
    bones.remedy(REMEDY, true, Box::new(move |b: &Breach| {
        wake(&ground, &eps, &root, &wake_front, &tell, &bar, b)
    }))?;
    let body = Wake { hub: Arc::clone(hub), episodes, state_root, opener: bones.opener(), front };
    bones.mount(
        SUB,
        Mount {
            inputs: vec![Input::Job(LOOK.into())],
            due_in: None,
            at_start: false,
            doc: "each broken layer opens stack/<layer>/<onset> on the lead seat".into(),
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
        let first = births_rise_page(&dir, &tell, "births", &breach);
        let second = births_rise_page(&dir, &tell, "births", &breach);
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
            },
        };
        let mut ctx = Ctx::for_test(SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000));
        let out = body.run(&mut ctx);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(matches!(out, Outcome::Changed), "expected Changed, got {out:?}");
    }
}
