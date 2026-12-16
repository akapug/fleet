//! gen3 fleetd/queue_pull.py's wall-custody-handoff pass, ported as the pieces a subscription mount binds:
//! `wall_episodes` (the predicate key), `WallHandoffs` (the fire with its done-set and job budget) and
//! `wall_handoff` (one parked seat's park-then-offer act) over the custody `Actuator`.
//!
//! Gen3 hotfixes: 1bbc15b6 (one custody_read + one reliability_read + shared CAS revisions per pass),
//! 2cc74f2e (the key is the standing wall episodes' (seat, id, observed_at, phase), never the whole wall-park
//! state), 71422260 (observed_at rides the key, so a cancel then repark under one episode id is a new key).
//!
//! What is NOT ported, exactly as gen3's mount leaves it to composition: `kernel.subscribe` itself (gen5 bones is
//! the event clock, a different kernel — the mount binds `wall_episodes` as its predicate and `WallHandoffs::fire`
//! as its body), the wall-park projection that produces the state (duty 5's wallpark port), `fleetd/override.py`
//! (`force` is always None here, so `blocked` is `native_claims` alone and no move is ever forced), and
//! `settings_catalog.hold_catalog` inside the custody_live reader (the acquisition's catalog sweep is the reader
//! composition's, not this pass's — ledger row 1bbc15b6's last clause stays owed there).

use crate::actuator::Actuator;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

/// gen3 fleetd/seats/wallpark.py `TERMINAL`: an ended wall episode holds nothing to hand off.
#[allow(dead_code)] // read only by `wall_episodes`, itself unserved until the mount lands
const TERMINAL: [&str; 2] = ["woken", "cancelled"];

/// One standing wall episode's key fields — gen3 `wall_episodes`' tuple member, in its sort order
/// (seat, episode id, opening observation, phase).
///
/// Crate-internal until the wallpark projection and the kernel subscription mount bind it (the reach law's
/// REACH_CALLERS_DEAD holds every pub item a composed duty's roots never call): its teeth live in `teeth` below.
#[allow(dead_code)] // unserved until the mount lands; exercised by `teeth`/`estate_teeth`
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Episode {
    pub seat: String,
    pub id: String,
    pub observed_at: f64,
    pub phase: String,
}

/// gen3 `queue_pull.wall_episodes(state, now)`: the sorted key of standing wall episodes, or None when none stands.
/// `now` is gen3's clock argument; the predicate reads only the state, as gen3 does.
///
/// Crate-internal until the wallpark projection and the kernel subscription mount bind it (the reach law's
/// REACH_CALLERS_DEAD holds every pub item a composed duty's roots never call): its teeth live in `teeth` below.
#[allow(dead_code)] // unserved until the mount lands; exercised by `teeth`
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

/// The fire's answer: the walk finished, or the job budget split it (gen3 kernel's `More`).
pub enum Fire {
    Done,
    More(String),
}

/// gen3 `queue_pull.wall_handoffs()`: the subscription fire. `progress` survives across fires — a new key
/// (a wall episode began, ended, changed phase or was re-observed) starts the walk over; the same key resumes
/// under its done set. `over_budget` is the kernel's job-budget check; the pass reads custody and reliability
/// once per fire call, never once per seat.
///
/// Crate-internal until the mount lands, exactly as `wall_episodes` (the reach law's REACH_CALLERS_DEAD).
#[allow(dead_code)] // unserved until the mount lands; exercised by `teeth`/`estate_teeth`
pub(crate) struct WallHandoffs<A> {
    key: Option<Vec<Episode>>,
    done: BTreeSet<String>,
    action: A,
}

impl<A> WallHandoffs<A>
where
    A: FnMut(&mut Pass, &str) -> Value,
{
    #[allow(dead_code)] // unserved until the mount lands; exercised by `teeth`/`estate_teeth`
    pub(crate) fn new(action: A) -> WallHandoffs<A> {
        WallHandoffs {
            key: None,
            done: BTreeSet::new(),
            action,
        }
    }

    /// One fire: `wall_handoff` for each seat the key names that the done set has not seen. `ran` counts only
    /// this call's handoffs, exactly as gen3's — a resumed pass may hand off its first seat without a budget
    /// check, then stop between two.
    #[allow(dead_code)] // unserved until the mount lands; exercised by `teeth`/`estate_teeth`
    pub(crate) fn fire(&mut self, key: &[Episode], over_budget: &dyn Fn() -> bool) -> Fire {
        let key = key.to_vec();
        if self.key.as_ref() != Some(&key) {
            self.key = Some(key.clone());
            self.done.clear();
        }
        let mut pass = Pass::default();
        let mut ran = 0usize;
        for episode in &key {
            if self.done.contains(&episode.seat) {
                continue;
            }
            if ran > 0 && over_budget() {
                return Fire::More(format!(
                    "{} of {} parked seats handed off",
                    self.done.len(),
                    key.len()
                ));
            }
            (self.action)(&mut pass, &episode.seat);
            self.done.insert(episode.seat.clone());
            ran += 1;
        }
        Fire::Done
    }
}

/// The ports a wall pass binds, exactly where gen3's module globals sit: `custody` is the actuator,
/// `read` is gen3 `queue_pull.custody_read` (None reads `custody.snapshot()`), `reliability` is gen3
/// `queue_pull.reliability_read(snap)` — ordering evidence only; custody's admission checks stay authoritative.
pub struct Wall<'a> {
    pub custody: &'a Actuator,
    pub read: Option<&'a dyn Fn() -> Value>,
    pub reliability: &'a dyn Fn(&Value) -> Value,
}

impl<'a> Wall<'a> {
    #[allow(dead_code)] // unserved until the mount lands; the estate teeth build `Wall` by literal
    pub(crate) fn new(custody: &'a Actuator, reliability: &'a dyn Fn(&Value) -> Value) -> Wall<'a> {
        Wall {
            custody,
            read: None,
            reliability,
        }
    }

    /// gen3 `custody_read()`: one complete custody snapshot for the pass.
    pub fn custody_read(&self) -> Value {
        match self.read {
            Some(read) => read(),
            None => self.custody.snapshot(),
        }
    }
}

/// gen3 `_hold_wall_pass`'s shared state, held for one fire call (or one standalone `wall_handoff`): one
/// custody snapshot, one reliability read, and the CAS revisions acted receipts carry forward so the next
/// seat's act never rescans the estate.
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

    /// Fold an acted receipt's `versions` into the carried CAS revisions (gen3's `revs[(kind, ident)] = rev`).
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

/// gen3 `queue_pull.wall_handoff(seat)`: park first, then offer the seat's held rows to the best measured
/// same-project seat. `force` is always None in this build (fleetd/override.py is not ported), so a seat with
/// native claims only ever records proposals. `approve` is the caller's deliberate-act flag; the fire passes
/// gen3's default false.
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
    // gen3 sorts candidates by (-score, running/width, name): reliability orders only; custody's admission
    // checks below remain authoritative.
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
                None,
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

#[cfg(test)]
mod teeth {
//! `wallhandoff` teeth: gen3 hotfixes 2cc74f2e (the handoff key is the standing wall episodes'
//! (seat, id, observed_at, phase), never the whole wall-park state) and 71422260 (observed_at rides
//! the key, so a cancel then repark under one episode id is a new key). Folded in from
//! `tests/actuator.rs` when `wall_episodes` went crate-internal for the reach law; the assertions
//! and the gen3 pins are unchanged.

use super::{wall_episodes, Fire, Pass, WallHandoffs};
use serde_json::{json, Map, Value};
use std::sync::{Arc, Mutex};

/// A wall-park state entry as gen3's `seat.wall_park` events fold it: the episode dict under its seat.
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
    // 2cc74f2e: the key is (seat, episode id, observed_at, phase) of STANDING wall episodes only — an ended
    // episode or a moved non-key field fires nothing, and the fire hands off only the seats the key names.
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
}

#[cfg(test)]
mod estate_teeth {
//! `wallhandoff` estate teeth: gen3 hotfix 1bbc15b6 (one wall_handoffs pass reads custody once and the
//! reliability index once and carries the CAS revisions across its parked seats). Folded in from
//! `tests/actuator.rs` when `WallHandoffs`/`Episode`/`Wall::new` went crate-internal for the reach law;
//! the fixtures are the actuator test file's own, kept private to this module.
//!
//! Every test was written to FAIL before `crate::wallhandoff` existed; the assertions name the
//! gen3 behaviour they pin.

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

/// The complete dated reading gen3's custody reader answers: rows, seats, pools, policy, validity window.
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
            "custody.headroom_floor_pct": 5.0,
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
    fn port(&self) -> impl Fn() -> Result<Value, String> + Send + Sync + 'static {
        let (doc, calls) = (self.doc.clone(), self.calls.clone());
        move || {
            *calls.lock().unwrap() += 1;
            Ok(doc.lock().unwrap().clone())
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
    // 1bbc15b6: N parked seats in one pass cost ONE custody_read and ONE reliability_read, and the CAS
    // revisions an acted handoff carries forward serve the next seat — never a rescan per seat.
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
    // 1bbc15b6: an empty or all-done key reads nothing; a budget-split pass reads once a pass and fresh on
    // the next — never once per seat, never a stale snapshot across the split.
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
}
