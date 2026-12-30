
use crate::actuator::Actuator;
use fleetd_bones::clock::{Body, Ctx, Input, Mount, Outcome};
use fleetd_bones::Bones;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

const TERMINAL: [&str; 2] = ["woken", "cancelled"];

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Episode {
    pub seat: String,
    pub id: String,
    pub observed_at: f64,
    pub phase: String,
}

pub(crate) fn wall_episodes(state: &Value, _now: f64) -> Option<Vec<Episode>> {
    let mut held: Vec<Episode> = state
        .as_object()
        .into_iter()
        .flat_map(|m| m.iter())
        .filter_map(|(seat, episode)| {
            let episode = episode.as_object()?;
            // `episode.get("phase") not in TERMINAL`: a missing phase is not terminal, so it stands.
            let phase = episode.get("phase").and_then(Value::as_str).unwrap_or("");
            (!TERMINAL.contains(&phase)).then(|| Episode {
                seat: seat.clone(),
                id: episode.get("id").and_then(Value::as_str).unwrap_or("").to_owned(),
                observed_at: episode.get("observed_at").and_then(Value::as_f64).unwrap_or(0.0),
                phase: phase.to_owned(),
            })
        })
        .collect();
    held.sort_by(|a, b| {
        a.seat
            .cmp(&b.seat)
            .then_with(|| a.id.cmp(&b.id))
            .then_with(|| a.observed_at.partial_cmp(&b.observed_at).unwrap_or(std::cmp::Ordering::Equal))
            .then_with(|| a.phase.cmp(&b.phase))
    });
    (!held.is_empty()).then_some(held)
}

pub enum Fire {
    Done,
    More(String),
}

pub(crate) struct WallHandoffs<A> {
    key: Option<Vec<Episode>>,
    /// Seats walked under the current key: a budget split resumes without walking a seat twice, and a seat
    /// whose walk was not read is never retried while other seats wait.
    tried: BTreeSet<String>,
    /// A seat walked at an episode with a read answer (`items` present, every item acted or proposed):
    /// the episode it was walked at, kept across keys only while that exact episode still stands.
    done: BTreeMap<String, Episode>,
    action: A,
}

impl<A> WallHandoffs<A>
where
    A: FnMut(&mut Pass, &str) -> Value,
{
    pub(crate) fn new(action: A) -> WallHandoffs<A> {
        WallHandoffs {
            key: None,
            tried: BTreeSet::new(),
            done: BTreeMap::new(),
            action,
        }
    }

    /// One fire: `wall_handoff` for each seat the key names that `done` has not seen at this exact episode and `tried` has not walked under this key.
    pub(crate) fn fire(&mut self, key: &[Episode], over_budget: &dyn Fn() -> bool) -> Fire {
        let key = key.to_vec();
        if self.key.as_ref() != Some(&key) {
            self.key = Some(key.clone());
            self.tried.clear();
            self.done
                .retain(|seat, episode| key.iter().any(|e| e.seat == *seat && e == episode));
        }
        let mut pass = Pass::default();
        let mut ran = 0usize;
        for episode in &key {
            if self.done.get(&episode.seat) == Some(episode) || self.tried.contains(&episode.seat) {
                continue;
            }
            if ran > 0 && over_budget() {
                return Fire::More(format!(
                    "{} of {} parked seats handed off",
                    self.done.len(),
                    key.len()
                ));
            }
            let got = (self.action)(&mut pass, &episode.seat);
            self.tried.insert(episode.seat.clone());
            // A walk that only parks (no `items`), a failed or UNKNOWN answer, or a row with no eligible
            // target is never done: the seat is walked again at the next change. An empty `items` counts.
            if let Some(items) = got["items"].as_array() {
                if items
                    .iter()
                    .all(|item| matches!(item["state"].as_str(), Some("acted") | Some("proposed")))
                {
                    self.done.insert(episode.seat.clone(), episode.clone());
                }
            }
            ran += 1;
        }
        Fire::Done
    }
}

pub struct Wall<'a> {
    pub custody: &'a Actuator,
    pub read: Option<&'a dyn Fn() -> Value>,
    pub reliability: &'a dyn Fn(&Value) -> Value,
    pub actor: Option<&'a str>,
}

impl<'a> Wall<'a> {
    pub(crate) fn new(custody: &'a Actuator, reliability: &'a dyn Fn(&Value) -> Value) -> Wall<'a> {
        Wall {
            custody,
            read: None,
            reliability,
            actor: None,
        }
    }

    pub fn custody_read(&self) -> Value {
        match self.read {
            Some(read) => read(),
            None => self.custody.snapshot(),
        }
    }
}

#[derive(Default)]
pub struct Pass {
    snap: Option<Value>,
    reliability: Option<Value>,
    revs: BTreeMap<(String, String), u64>,
}

impl Pass {
    /// The pass's one custody reading: the first seat's `custody_read`, shared by every seat after it.
    fn snapshot(&mut self, wall: &Wall) -> Value {
        self.snap.get_or_insert_with(|| wall.custody_read()).clone()
    }

    /// The pass's one reliability reading over that snapshot.
    fn reliability(&mut self, wall: &Wall, snap: &Value) -> Value {
        self.reliability.get_or_insert_with(|| (wall.reliability)(snap)).clone()
    }

    fn absorb(&mut self, versions: &Value) {
        for kind in ["row", "seat"] {
            let Some(entries) = versions[kind].as_object() else { continue };
            for (ident, rev) in entries {
                if let Some(rev) = rev.as_u64() {
                    self.revs.insert((kind.to_owned(), ident.clone()), rev);
                }
            }
        }
    }

    fn absorb_acted(&mut self, wall: &Wall, got: &Value) {
        if got["state"].as_str() == Some("acted") {
            if let Some(versions) = got["receipt_id"].as_str().and_then(|rid| wall.custody.versions(rid)) {
                self.absorb(&versions);
            }
        }
    }

    fn rev(&self, kind: &str, ident: &str, fallback: u64) -> u64 {
        self.revs.get(&(kind.to_owned(), ident.to_owned())).copied().unwrap_or(fallback)
    }
}

pub fn wall_handoff(wall: &Wall, seat: &str, approve: bool, pass: &mut Pass) -> Value {
    let snap = pass.snapshot(wall);
    if snap["state"].as_str() != Some("OK") {
        return snap;
    }
    let Some(source) = snap["seats"].get(seat) else {
        return json!({"state": "UNKNOWN", "why": "source seat unread"});
    };
    let blocked = crate::actuator::truthy(&source["native_claims"]);
    let at_rest = source.get("parked") == Some(&Value::Bool(true))
        && !crate::actuator::neq_zero(&source["requests"])
        && !crate::actuator::neq_zero(&source["running"]);
    if !blocked && !at_rest {
        let got = wall.custody.park(seat, pass.rev("seat", seat, source["rev"].as_u64().unwrap_or(0)), approve);
        pass.absorb_acted(wall, &got);
        return got;
    }

    let reliability = pass.reliability(wall, &snap);
    let score = |s: &Value| reliability["seats"][s["name"].as_str().unwrap_or("")]["score"].as_f64().unwrap_or(0.0);
    let load = |s: &Value| s.get("running").and_then(Value::as_u64).unwrap_or(0) as f64 / crate::actuator::width(s).unwrap_or(1) as f64;
    let mut candidates: Vec<&Value> = snap["seats"].as_object().into_iter().flat_map(|m| m.values()).collect();
    candidates.sort_by(|a, b| {
        score(b)
            .partial_cmp(&score(a))
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| load(a).partial_cmp(&load(b)).unwrap_or(std::cmp::Ordering::Equal))
            .then_with(|| a["name"].as_str().unwrap_or("").cmp(b["name"].as_str().unwrap_or("")))
    });

    let mut moves: Vec<Value> = Vec::new();
    let active: Vec<&Value> = snap["active"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|lease| lease["seat"].as_str() == Some(seat))
        .collect();
    for lease in active {
        let row_id = lease["row_id"].as_str().unwrap_or("");
        let Some(row) = snap["rows"].get(row_id) else {
            moves.push(json!({"state": "UNKNOWN", "why": "held row unread"}));
            continue;
        };
        let mut moved = false;
        for target in &candidates {
            let target_name = target["name"].as_str().unwrap_or("");
            if target_name == seat || wall.custody.advise_answer(row, target, &snap, true)["state"].as_str() != Some("OK") {
                continue;
            }
            let got = wall.custody.handoff(
                row["id"].as_str().unwrap_or(row_id),
                seat,
                target_name,
                pass.rev("row", row_id, row["rev"].as_u64().unwrap_or(0)),
                pass.rev("seat", seat, source["rev"].as_u64().unwrap_or(0)),
                pass.rev("seat", target_name, target["rev"].as_u64().unwrap_or(0)),
                snap["policy_rev"].as_u64().unwrap_or(1),
                approve && !blocked,
                blocked,
                Actuator::claim_policy(&snap, row, target),
                wall.actor,
            );
            pass.absorb_acted(wall, &got);
            moves.push(got);
            moved = true;
            break;
        }
        if !moved {
            moves.push(json!({"state": "UNKNOWN",
                              "why": "no eligible same-project seat with measured headroom",
                              "row_id": row_id}));
        }
    }
    json!({"state": if blocked && !moves.is_empty() { "proposed" } else { "ok" },
           "items": moves,
           "why": if blocked { source.get("handoff_blocker").cloned().unwrap_or(Value::Null) } else { Value::Null }})
}

// -- the kernel subscription --------------------------------------------------------------------------------------

pub const JOB: &str = "timer:kernel:sub:wall-custody-handoff";

pub type Members =
    Arc<dyn Fn() -> Result<BTreeMap<String, Map<String, Value>>, String> + Send + Sync>;

/// The fire's per-seat act, boxed so the body's type names nothing of the closure's captures.
type Action = Box<dyn FnMut(&mut Pass, &str) -> Value + Send>;

pub(crate) fn unbound_reliability(_snap: &Value) -> Value {
    json!({"state": "UNKNOWN", "why": "no reliability reader is bound", "seats": {}})
}

/// The subscription body: standing `walldoor` wall episodes keyed by [`wall_episodes`], each
/// handed off by [`WallHandoffs::fire`] over the duty's bound custody. An unreadable `wall-door.json`
/// keeps the last valid standing episodes it held (UNKNOWN never erases a formerly owned deadline).
struct WallHandoff {
    global_dir: PathBuf,
    _members: Members,
    handoffs: WallHandoffs<Action>,
    held: BTreeMap<String, Value>,
    /// Seats the current fire walked, so the run answers Changed only when it acted.
    walked: Arc<AtomicUsize>,
}

impl WallHandoff {
    /// One evaluation: standing `walldoor` rest records keyed by [`wall_episodes`], the walk fired under
    /// `over_budget`.
    fn sweep(&mut self, now: f64, over_budget: &dyn Fn() -> bool) -> Result<(usize, Option<String>), String> {
        let mut current: BTreeMap<String, Value> = BTreeMap::new();
        match fleetd_seats::walldoor::Door::new(&self.global_dir).standing_walls(now) {
            Ok(walls) => current.extend(walls),
            Err(_) => current.extend(self.held.clone()),
        }
        let state = Value::Object(
            current
                .iter()
                .map(|(seat, held)| (seat.clone(), held.clone()))
                .collect::<Map<String, Value>>(),
        );
        self.held = current;
        let Some(key) = wall_episodes(&state, now) else {
            return Ok((0, None));
        };
        self.walked.store(0, Ordering::SeqCst);
        Ok(match self.handoffs.fire(&key, over_budget) {
            Fire::Done => (self.walked.load(Ordering::SeqCst), None),
            Fire::More(why) => (self.walked.load(Ordering::SeqCst), Some(why)),
        })
    }
}

impl Body for WallHandoff {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let now = ctx
            .now
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        let budget = ctx.job_budget_until;
        let over_budget = move || budget.is_some_and(|until| std::time::Instant::now() > until);
        match self.sweep(now, &over_budget) {
            Err(why) => Outcome::Failed(format!("the seat register did not read: {why}")),
            Ok((walked, more)) => {
                let split = more.is_some();
                if let Some(why) = more {
                    ctx.more(why);
                }
                if walked > 0 || split {
                    Outcome::Changed
                } else {
                    Outcome::Unchanged
                }
            }
        }
    }
}

pub fn mount(
    bones: &Bones,
    tasks: Arc<crate::Tasks>,
    members: Members,
    records_dir: PathBuf,
) -> Result<(), String> {
    let walked = Arc::new(AtomicUsize::new(0));
    let walked2 = Arc::clone(&walked);
    let reliability: Arc<dyn Fn(&Value) -> Value + Send + Sync> = Arc::new(unbound_reliability);
    let tasks2 = Arc::clone(&tasks);
    let action: Action = Box::new(move |pass: &mut Pass, seat: &str| {
        walked2.fetch_add(1, Ordering::SeqCst);
        let (tasks, reliability) = (Arc::clone(&tasks2), Arc::clone(&reliability));
        tasks
            .with_custody(|custody| {
                let rel = move |snap: &Value| reliability(snap);
                let wall = Wall::new(custody.actuator(), &rel);
                wall_handoff(&wall, seat, false, pass)
            })
            .unwrap_or_else(|why| json!({"state": "UNKNOWN", "why": why}))
    });
    let global_dir = tasks.global_dir().to_path_buf();
    let door_file = global_dir.join(".state").join(fleetd_seats::walldoor::RECORD);
    let rest_dir = fleetd_seats::lifecycle::rest_dir_at(&global_dir, None);
    let mut body = WallHandoff {
        global_dir,
        _members: members,
        handoffs: WallHandoffs::new(action),
        held: BTreeMap::new(),
        walked,
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    let never = || false;
    let _ = body.sweep(now, &never);
    bones
        .mount(
            JOB,
            Mount {
                inputs: vec![Input::Dir(records_dir), Input::Dir(rest_dir), Input::File(door_file)],
                due_in: None,
                at_start: true,
                doc: "each standing walldoor episode's seat parked, then its held rows offered to the best measured same-project seat (prior queue_pull.wall_handoffs)".to_owned(),
                body: Box::new(body),
            },
        )
        .map_err(|e| format!("{JOB}: {e}"))
}

#[cfg(test)]
mod teeth {

use super::{wall_episodes, Fire, Pass, WallHandoffs};
use serde_json::{json, Map, Value};
use std::sync::{Arc, Mutex};

fn wall_state(episodes: &[(&str, &str, &str, f64)]) -> Value {
    let mut state = Map::new();
    for (seat, id, phase, observed_at) in episodes {
        state.insert(
            seat.to_string(),
            json!({"id": id, "phase": phase, "observed_at": observed_at,
                   "reset_at": 2000.0, "binding": {"seat": seat, "handle": "term-1"}}),
        );
    }
    Value::Object(state)
}

#[test]
fn the_handoff_key_is_the_standing_episodes_and_the_fire_walks_only_what_it_names() {
    assert_eq!(wall_episodes(&json!({}), 0.0), None, "no state is no key");
    assert_eq!(
        wall_episodes(
            &wall_state(&[("a", "e", "woken", 1.0), ("b", "e", "cancelled", 1.0)]),
            0.0
        ),
        None,
        "ended episodes alone are no key"
    );

    let handed = Arc::new(Mutex::new(Vec::<String>::new()));
    let handed2 = handed.clone();
    let mut handoffs = WallHandoffs::new(move |_pass: &mut Pass, seat: &str| {
        handed2.lock().unwrap().push(seat.to_owned());
        json!({"state": "ok"})
    });
    let standing = wall_state(&[
        ("parked-a", "e1", "parked", 900.0),
        ("parked-b", "e2", "parked", 900.0),
        ("woken-c", "e3", "woken", 900.0),
        ("cancelled-d", "e4", "cancelled", 900.0),
    ]);
    let key = wall_episodes(&standing, 1000.0).expect("standing episodes make a key");
    assert_eq!(
        key.iter().map(|e| e.seat.as_str()).collect::<Vec<_>>(),
        ["parked-a", "parked-b"],
        "only the standing episodes are keyed"
    );

    assert!(matches!(handoffs.fire(&key, &|| false), Fire::Done));
    assert_eq!(
        handed.lock().unwrap().as_slice(),
        ["parked-a", "parked-b"],
        "the fire walked only the key's seats"
    );

    // The same standing walls with a moved non-key field (a binding stamp, an ended episode's tombstone):
    // the key is unmoved, the done set holds, and nothing fires again.
    let mut moved = standing.clone();
    moved["parked-a"]["binding"] = json!({"seat": "parked-a", "handle": "term-2"});
    moved["parked-a"]["parked_at"] = json!(1001.0);
    moved["woken-c"]["ended_at"] = json!(1002.0);
    let same_key = wall_episodes(&moved, 1003.0).expect("the standing walls still key");
    assert_eq!(same_key, key, "a moved non-key field is not a new key");
    assert!(matches!(handoffs.fire(&same_key, &|| false), Fire::Done));
    assert_eq!(
        handed.lock().unwrap().len(),
        2,
        "an unchanged set of standing walls fired nothing"
    );

    // A new episode (or a phase that moved) is a new wall: the walk starts over and hands off every seat
    // the new key names.
    let mut grown = moved;
    grown["woken-c"] = json!({"id": "e5", "phase": "parked", "observed_at": 900.0,
                              "reset_at": 2000.0, "binding": {"seat": "woken-c", "handle": "term-1"}});
    let new_key = wall_episodes(&grown, 1004.0).expect("a new standing wall keys");
    assert!(matches!(handoffs.fire(&new_key, &|| false), Fire::Done));
    assert_eq!(
        handed.lock().unwrap().as_slice(),
        ["parked-a", "parked-b", "parked-a", "parked-b", "woken-c"],
        "the new key walked its seats over from the top"
    );
}

#[test]
fn a_repark_under_the_same_episode_id_is_a_new_handoff_key() {
    // 714222604884: the episode id hashes binding, process and reset only, so a cancel then repark under the
    // same id leaves (seat, id, phase) unmoved — the key carries observed_at, the opening observation, and the
    // repark is a new handoff, never folded into the old done set.
    let handed = Arc::new(Mutex::new(Vec::<String>::new()));
    let handed2 = handed.clone();
    let mut handoffs = WallHandoffs::new(move |_pass: &mut Pass, seat: &str| {
        handed2.lock().unwrap().push(seat.to_owned());
        json!({"state": "ok"})
    });
    let first = wall_state(&[("parked-a", "e1", "parked", 900.0)]);
    let key = wall_episodes(&first, 1000.0).expect("a standing wall keys");
    assert!(matches!(handoffs.fire(&key, &|| false), Fire::Done));
    assert_eq!(handed.lock().unwrap().as_slice(), ["parked-a"]);

    // Cancelled then reparked under the same episode id, folded in one pass: only observed_at moved.
    let reparked = wall_state(&[("parked-a", "e1", "parked", 1002.0)]);
    let new_key = wall_episodes(&reparked, 1003.0).expect("the repark keys");
    assert_ne!(new_key, key, "a new opening observation is a new key");
    assert!(matches!(handoffs.fire(&new_key, &|| false), Fire::Done));
    assert_eq!(
        handed.lock().unwrap().as_slice(),
        ["parked-a", "parked-a"],
        "the repark handed off again"
    );
}

#[test]
fn draft_17398_only_the_changed_wall_and_the_unread_walk_are_walked_again() {
    let handed = Arc::new(Mutex::new(Vec::<String>::new()));
    let handed2 = handed.clone();
    let mut handoffs = WallHandoffs::new(move |_pass: &mut Pass, seat: &str| {
        handed2.lock().unwrap().push(seat.to_owned());
        match seat {
            "read" | "moves" => json!({"state": "ok", "items": []}),
            "no-target" => json!({"state": "ok", "items": [{"state": "UNKNOWN"}]}),
            "park-only" => json!({"state": "acted"}),
            _ => json!({"state": "UNKNOWN", "why": "source seat unread"}),
        }
    });
    let walls = |at: f64| {
        let seats = [("moves", at), ("no-target", 1.0), ("park-only", 1.0), ("read", 1.0), ("unread", 1.0)];
        wall_episodes(&wall_state(&seats.map(|(seat, at)| (seat, "e", "parked", at))), 0.0).expect("walls stand")
    };
    assert!(matches!(handoffs.fire(&walls(1.0), &|| false), Fire::Done));
    handed.lock().unwrap().clear();
    assert!(matches!(handoffs.fire(&walls(2.0), &|| false), Fire::Done));
    assert_eq!(handed.lock().unwrap().as_slice(), ["moves", "no-target", "park-only", "unread"]);
}
}

#[cfg(test)]
mod estate_teeth {

use super::{wall_handoff, Episode, Fire, Pass, Wall, WallHandoffs};
use crate::actuator::Actuator;
use crate::settings::Settings;
use serde_json::{json, Map, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs_f64()
}

fn tmpdir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "wallhandoff-estate-{}-{}-{}",
        tag,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// A state root with `settings.json` holding `extra` merged over the defaults, and the settings it loads to.
fn root_with(extra: Value) -> (PathBuf, Settings) {
    let root = tmpdir("root");
    let doc = match extra {
        Value::Object(fields) => fields,
        _ => Map::new(),
    };
    fs::write(
        root.join("settings.json"),
        fleetd_infra::json::encode(&Value::Object(doc)).unwrap(),
    )
    .unwrap();
    let settings = Settings::load(&root).expect("settings load");
    (root, settings)
}

fn reading(rows: Value, seats: Value, pools: Value) -> Value {
    json!({
        "complete": true,
        "at": now(),
        "valid_until": now() + 30.0,
        "rows": rows,
        "seats": seats,
        "pools": pools,
        "policy_rev": 1,
        "policy": {
            "custody.any_project_seats": [],
            "capacity.provider_families": ["anthropic=claude", "codex=codex"],
        },
    })
}

fn row(id: &str, owner: Value, status: &str) -> (String, Value) {
    (
        id.to_owned(),
        json!({"project": "proj", "status": status, "owner": owner, "refs": [],
               "title": format!("task {id}"), "kind": "task"}),
    )
}

fn seat(name: &str, family: &str) -> (String, Value) {
    (
        name.to_owned(),
        json!({"project": "proj", "family": family, "running": 0, "width": 6,
               "parked": false, "walled": false, "program_alive": true, "requests": 0,
               "running_rows": [], "finished_rows": []}),
    )
}

/// A shared pool a `claude` family seat draws from, with `left` percent measured.
fn pool(left: f64) -> Value {
    json!([{"family": "claude", "scope": "shared", "left_pct": left,
            "valid_until": now() + 300.0, "state": "ON PACE", "quota_known": true}])
}

/// A fixture reader: the doc it answers, and how many times it was called.
#[derive(Clone)]
struct Reader {
    doc: Arc<Mutex<Value>>,
    calls: Arc<Mutex<usize>>,
}

impl Reader {
    fn new(doc: Value) -> Reader {
        Reader {
            doc: Arc::new(Mutex::new(doc)),
            calls: Arc::new(Mutex::new(0)),
        }
    }
    fn set(&self, doc: Value) {
        *self.doc.lock().unwrap() = doc;
    }
    /// Each call answers the doc dated at that call, as the live reader does: a doc dated once, when the estate was
    /// built, went stale under the claims of a slow run ("custody evidence stale or undated").
    fn port(&self) -> impl Fn() -> Result<Value, String> + Send + Sync + 'static {
        let (doc, calls) = (self.doc.clone(), self.calls.clone());
        move || {
            *calls.lock().unwrap() += 1;
            let mut answer = doc.lock().unwrap().clone();
            answer["at"] = json!(now());
            answer["valid_until"] = json!(now() + 30.0);
            for pool in answer["pools"].as_array_mut().into_iter().flatten() {
                pool["valid_until"] = json!(now() + 300.0);
            }
            Ok(answer)
        }
    }
}

/// An effect owner that records every delivery and answers `reply`.
#[derive(Clone)]
struct Effects {
    seen: Arc<Mutex<Vec<(String, Value)>>>,
    reply: Arc<Mutex<Value>>,
}

impl Effects {
    fn new() -> Effects {
        Effects {
            seen: Arc::new(Mutex::new(Vec::new())),
            reply: Arc::new(Mutex::new(json!({"state": "OK"}))),
        }
    }
    fn port(&self) -> impl Fn(&str, &Value) -> Result<Value, String> + Send + Sync + 'static {
        let (seen, reply) = (self.seen.clone(), self.reply.clone());
        move |id: &str, body: &Value| {
            seen.lock().unwrap().push((id.to_owned(), body.clone()));
            Ok(reply.lock().unwrap().clone())
        }
    }
}

fn store_doc(root: &Path) -> Value {
    fleetd_infra::json::decode(&fs::read(root.join("custody.json")).expect("the custody store exists"))
        .expect("the custody store reads")
}

fn lease_seat(doc: &Value, row_id: &str) -> Option<String> {
    doc["leases"][row_id]["seat"].as_str().map(str::to_owned)
}

fn state_of(answer: &Value) -> &str {
    answer["state"].as_str().unwrap_or("<none>")
}

fn u64_of(v: &Value) -> u64 {
    v.as_u64().expect("a revision count")
}

fn policy_rev(snap: &Value) -> u64 {
    snap["policy_rev"].as_u64().unwrap_or(1)
}

/// An estate where `target-0` is free and each `parked-i` seat holds one open row: rows and the UNPARKED seat
/// census the claims run against, plus the reader and effect ports. The seats park only after their claims —
/// a parked seat cannot claim (the admission judgement refuses it), exactly as a real estate's leases predate
/// the wall.
fn walled_estate(
    n: usize,
) -> (
    PathBuf,
    Settings,
    Vec<String>,
    Value,
    Value,
    Reader,
    Effects,
) {
    let (root, settings) = root_with(json!({"custody.trust": "yolo"}));
    let parked: Vec<String> = (0..n).map(|i| format!("parked-{i}")).collect();
    let mut rows = Map::new();
    let mut seats = Map::new();
    let mut target = seat("target-0", "claude").1;
    target["width"] = json!(16);
    seats.insert("target-0".to_owned(), target);
    for (i, name) in parked.iter().enumerate() {
        let (id, body) = row(&format!("task/{}", i + 1), Value::Null, "open");
        rows.insert(id, body);
        seats.insert(name.clone(), seat(name, "claude").1);
    }
    let rows = Value::Object(rows);
    let seats = Value::Object(seats);
    let reader = Reader::new(reading(rows.clone(), seats.clone(), pool(80.0)));
    let effects = Effects::new();
    (root, settings, parked, rows, seats, reader, effects)
}

/// The same census with the parked seats' `parked`/`requests`/`running` facts set — the reading the wall pass
/// acquires once its seats have actually parked.
fn parked_reading(rows: &Value, seats: &Value, parked: &[String]) -> Value {
    let mut seats = seats.clone();
    for name in parked {
        seats[name.as_str()]["parked"] = json!(true);
        seats[name.as_str()]["requests"] = json!(0);
        seats[name.as_str()]["running"] = json!(0);
    }
    reading(rows.clone(), seats, pool(80.0))
}

/// Lease each parked seat its row while the census still reads it unparked.
fn lease_rows(act: &Actuator, parked: &[String]) {
    for (i, name) in parked.iter().enumerate() {
        let snap = act.snapshot();
        let rid = format!("task/{}", i + 1);
        let claim = act.claim(
            &rid,
            name,
            u64_of(&snap["rows"][rid.as_str()]["rev"]),
            u64_of(&snap["seats"][name.as_str()]["rev"]),
            policy_rev(&snap),
            false,
            None,
            None,
        );
        assert_eq!(state_of(&claim), "acted", "setup claim for {name}: {claim}");
    }
}

/// The reliability reader both estate tests share: every seat scores 1.0 and counts its reads.
fn reliability(reads: &Arc<Mutex<usize>>) -> impl Fn(&Value) -> Value + Send + Sync + 'static {
    let reads = reads.clone();
    move |snap: &Value| {
        *reads.lock().unwrap() += 1;
        let seats: Map<String, Value> = snap["seats"]
            .as_object()
            .map(|m| {
                m.iter()
                    .map(|(name, _)| (name.clone(), json!({"score": 1.0})))
                    .collect()
            })
            .unwrap_or_default();
        json!({"state": "OK", "seats": Value::Object(seats)})
    }
}

fn episode_key(parked: &[String]) -> Vec<Episode> {
    parked
        .iter()
        .enumerate()
        .map(|(i, name)| Episode {
            seat: name.clone(),
            id: format!("ep-{i}"),
            observed_at: 900.0,
            phase: "parked".to_owned(),
        })
        .collect()
}

#[test]
fn a_wall_handoffs_pass_reads_custody_and_reliability_once_and_shares_revisions() {
    let (root, settings, parked, rows, seats, reader, effects) = walled_estate(5);
    let act = Actuator::open(&root, &settings)
        .reading(reader.port())
        .effect(effects.port());
    lease_rows(&act, &parked);
    reader.set(parked_reading(&rows, &seats, &parked));
    act.snapshot(); // fold the park: the pass's first read sees the walled census

    let reads = Arc::new(Mutex::new(0usize));
    let rel_reads = Arc::new(Mutex::new(0usize));
    let r2 = reads.clone();
    let act_ref = &act;
    let counted = move || {
        *r2.lock().unwrap() += 1;
        act_ref.snapshot()
    };
    let rel = reliability(&rel_reads);
    let wall = Wall {
        custody: &act,
        read: Some(&counted),
        reliability: &rel,
        actor: None,
    };
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen2 = seen.clone();
    let mut handoffs = WallHandoffs::new(move |pass: &mut Pass, seat: &str| {
        let got = wall_handoff(&wall, seat, false, pass);
        // The pass answers "ok"; each held row's move carries its own state — record those.
        let moves: Vec<String> = got["items"]
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .map(|m| m["state"].as_str().unwrap_or("<none>").to_owned())
                    .collect()
            })
            .unwrap_or_default();
        seen2.lock().unwrap().push((seat.to_owned(), moves));
        got
    });

    let key = episode_key(&parked);

    let fire = handoffs.fire(&key, &|| false);
    assert!(matches!(fire, Fire::Done), "the pass finished");
    assert_eq!(
        *reads.lock().unwrap(),
        1,
        "one custody_read for the whole pass"
    );
    assert_eq!(
        *rel_reads.lock().unwrap(),
        1,
        "one reliability_read for the whole pass"
    );
    let handed = seen.lock().unwrap().clone();
    assert_eq!(handed.len(), parked.len(), "{handed:?}");
    assert!(
        handed
            .iter()
            .all(|(_, moves)| moves == &["acted".to_owned()]),
        "every handoff acted on carried CAS revisions: {handed:?}"
    );
    for (i, _) in parked.iter().enumerate() {
        assert_eq!(
            lease_seat(&store_doc(&root), &format!("task/{}", i + 1)).as_deref(),
            Some("target-0"),
            "task/{}'s lease moved to the measured seat",
            i + 1
        );
    }
}

#[test]
fn a_wall_handoffs_pass_reads_fresh_each_pass_and_nothing_when_empty() {
    let (root, settings, parked, rows, seats, reader, effects) = walled_estate(4);
    let act = Actuator::open(&root, &settings)
        .reading(reader.port())
        .effect(effects.port());
    lease_rows(&act, &parked);
    reader.set(parked_reading(&rows, &seats, &parked));
    act.snapshot();

    let reads = Arc::new(Mutex::new(0usize));
    let rel_reads = Arc::new(Mutex::new(0usize));
    let r2 = reads.clone();
    let act_ref = &act;
    let counted = move || {
        *r2.lock().unwrap() += 1;
        act_ref.snapshot()
    };
    let rel = reliability(&rel_reads);
    let wall = Wall {
        custody: &act,
        read: Some(&counted),
        reliability: &rel,
        actor: None,
    };
    let mut handoffs = WallHandoffs::new(move |pass: &mut Pass, seat: &str| {
        wall_handoff(&wall, seat, false, pass)
    });

    // An empty key reads nothing at all.
    let empty = handoffs.fire(&[], &|| false);
    assert!(matches!(empty, Fire::Done));
    assert_eq!(*reads.lock().unwrap(), 0, "an empty pass acquired nothing");
    assert_eq!(*rel_reads.lock().unwrap(), 0);

    let key = episode_key(&parked);

    // The job budget splits the walk after two seats; the next pass reads fresh and finishes the rest.
    let budget_calls = std::cell::Cell::new(0usize);
    let first = handoffs.fire(&key, &|| {
        budget_calls.set(budget_calls.get() + 1);
        budget_calls.get() >= 2
    });
    assert!(matches!(first, Fire::More(_)), "the budget split the pass");
    assert_eq!(*reads.lock().unwrap(), 1, "the first pass read once");
    let second = handoffs.fire(&key, &|| false);
    assert!(matches!(second, Fire::Done), "the resumed pass finished");
    assert_eq!(
        *reads.lock().unwrap(),
        2,
        "each pass reads fresh, never per seat"
    );
    assert_eq!(*rel_reads.lock().unwrap(), 2);
    for (i, _) in parked.iter().enumerate() {
        assert_eq!(
            lease_seat(&store_doc(&root), &format!("task/{}", i + 1)).as_deref(),
            Some("target-0"),
            "task/{}'s lease moved across the split",
            i + 1
        );
    }
}

#[test]
fn the_wall_handoff_fire_hands_off_past_its_budget_on_the_next_pass() {
    let (root, settings, parked, rows, seats, reader, effects) = walled_estate(4);
    let act = Actuator::open(&root, &settings)
        .reading(reader.port())
        .effect(effects.port());
    lease_rows(&act, &parked);
    reader.set(parked_reading(&rows, &seats, &parked));
    act.snapshot();
    let rel = reliability(&Arc::new(Mutex::new(0usize)));
    let wall = Wall {
        custody: &act,
        read: None,
        reliability: &rel,
        actor: None,
    };
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen2 = seen.clone();
    let mut handoffs = WallHandoffs::new(move |pass: &mut Pass, seat: &str| {
        let got = wall_handoff(&wall, seat, false, pass);
        seen2.lock().unwrap().push(seat.to_owned());
        got
    });
    let key = episode_key(&parked);

    let calls = std::cell::Cell::new(0usize);
    let first = handoffs.fire(&key, &|| {
        calls.set(calls.get() + 1);
        calls.get() >= 2
    });
    assert!(matches!(first, Fire::More(_)), "the spent budget split the pass");
    let second = handoffs.fire(&key, &|| false);
    assert!(matches!(second, Fire::Done), "the resumed pass finished");

    let handed = seen.lock().unwrap().clone();
    let mut sorted = handed.clone();
    sorted.sort();
    let mut once: Vec<String> = parked.clone();
    once.sort();
    assert_eq!(sorted, once, "each parked seat handed off exactly once: {handed:?}");
    for (i, _) in parked.iter().enumerate() {
        assert_eq!(
            lease_seat(&store_doc(&root), &format!("task/{}", i + 1)).as_deref(),
            Some("target-0"),
            "task/{}'s lease moved across the budget split",
            i + 1
        );
    }
}
}
