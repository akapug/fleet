//! The route rollout count the pulse holds up: how many routes on main still name legacy handlers.
//!
//! Source `routes` (`Tick("routes", bones.pulse.routes_look_s, tick)`): for main's newest land
//! (duty 4's lands fold) and the land standing `bones.pulse.routes_window_min` ago, each not counted yet, reads
//! `routes.json` at that commit (one `git show` per land, never per prompt) and emits `routes.counted`
//! {sha, old} (`old` = the routes whose value is in `bones.pulse.old_route_values`). A commit whose `routes.json` will
//! not read emits `routes.counted` with its `why` instead, retried on the next bounded look. At rest (main unmoved)
//! a look reads two list entries and runs nothing.
//!
//! Projection `rollout` (`fleet q rollout`, [`PROJECTION`]): folds `routes.counted` into [`RolloutState`]
//! (`ops_passes::rollout`), and the query reports the count and its change over the
//! window, the old counts by land, or UNKNOWN with why / stale / suspect past the counter freshness,
//! min-observations, and stuck bounds.

use crate::clock::{Body, Ctx, Input, Mount, Outcome};
use crate::ops_passes::rollout::{count, RolloutConfig, RolloutState, KEPT};
use crate::settings::Settings;
use crate::Bones;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::UNIX_EPOCH;

/// The ledger's `timer:kernel:tick:routes`.
pub const TICK: &str = "timer:kernel:tick:routes";
/// The `fleet q rollout` projection.
pub const PROJECTION: &str = "rollout";
pub(crate) struct Alias;
/// The kernel event the tick emits and the projection folds.
pub const EVENT: &str = "routes.counted";

/// Main's lands as the lands fold holds them, oldest first: (the land's epoch, its new tip).
pub type Lands = Arc<dyn Fn() -> Vec<(f64, String)> + Send + Sync>;

/// The text of `routes.json` at `sha` in the measured checkout: Ok(text), else the why word
/// (e.g. `CalledProcessError`).
pub type Show = Arc<dyn Fn(&str) -> Result<String, String> + Send + Sync>;

/// The settings the tick and the projection read, as they stand at each look and each question.
#[derive(Clone, Debug)]
pub struct Knobs {
    pub look_s: f64,
    pub window_s: f64,
    pub old_values: BTreeSet<String>,
    pub freshness_s: f64,
    pub min_observations: usize,
    pub stuck_s: f64,
}

/// Seconds between route-rollout counter ticks.
const ROUTES_LOOK_S: f64 = 60.0;
/// Window in minutes over which route-rollout compares main's old-route count.
const ROUTES_WINDOW_MIN: f64 = 60.0;
/// Route status values counted as old-generation in routes.json.
const OLD_ROUTE_VALUES: &[&str] = &["old", "not-yet"];

/// Seconds past which a counter observation reads stale.
const COUNTER_FRESHNESS_S: f64 = 300.0;
/// Minimum observations before judging a counter stuck.
const COUNTER_MIN_OBSERVATIONS: usize = 3;
/// Seconds without movement before judging a counter stuck.
const COUNTER_STUCK_S: f64 = 172_800.0;

impl Knobs {
    pub fn of(_s: &Settings) -> Knobs {
        Knobs {
            look_s: ROUTES_LOOK_S,
            window_s: ROUTES_WINDOW_MIN * 60.0,
            old_values: OLD_ROUTE_VALUES.iter().map(|v| (*v).to_owned()).collect(),
            freshness_s: COUNTER_FRESHNESS_S,
            min_observations: COUNTER_MIN_OBSERVATIONS,
            stuck_s: COUNTER_STUCK_S,
        }
    }

    pub fn config(&self) -> RolloutConfig {
        RolloutConfig { freshness_s: self.freshness_s, min_observations: self.min_observations, stuck_s: self.stuck_s }
    }
}

/// An epoch second as a `SystemTime` for an event's own instant (the epoch for anything malformed, never a panic).
fn instant(at: f64) -> std::time::SystemTime {
    crate::clock::safe_system_time(at)
}

/// The `routes.counted` events one look emits.
fn tick(lands: &Lands, show: &Show, knobs: &Knobs, counted: &mut (BTreeMap<String, usize>, VecDeque<String>), now: f64) -> Vec<(f64, String, serde_json::Value)> {
    let rows = lands();
    let Some(tip) = rows.last() else {
        return vec![(now, format!("routes/unread/{now}"), json!({"why": "main has no observed revision", "checked_at": now}))];
    };
    let window = knobs.window_s;
    let base = rows.iter().rev().find(|(at, _)| *at <= now - window);
    let mut out = Vec::new();
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    for (at, sha) in [base, Some(tip)].into_iter().flatten() {
        if !seen.insert(sha.as_str()) {
            continue;
        }
        let n = match counted.0.get(sha) {
            Some(n) => *n,
            None => match (show)(sha).and_then(|text| count(&text, &knobs.old_values)) {
                Ok(n) => {
                    counted.0.insert(sha.clone(), n);
                    counted.1.push_back(sha.clone());
                    n
                }
                Err(kind) => {
                    out.push((now, format!("routes/unread/{sha}/{now}"), json!({"why": format!("routes.json unread at {sha}: {kind}"), "checked_at": now})));
                    continue;
                }
            },
        };
        out.push((*at, format!("routes/{sha}/{now}"), json!({"sha": sha, "old": n, "checked_at": now})));
    }
    while counted.0.len() > KEPT {
        if let Some(old) = counted.1.pop_front() {
            counted.0.remove(&old);
        } else {
            break;
        }
    }
    out
}

/// `timer:kernel:tick:routes`: one look each `bones.pulse.routes_look_s`.
struct Tick {
    lands: Lands,
    show: Show,
    /// The values `counted` was counted under: a changed list counts every held commit again.
    old_values: BTreeSet<String>,
    counted: (BTreeMap<String, usize>, VecDeque<String>),
}

impl Body for Tick {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let now = ctx.now.duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
        let knobs = Knobs::of(&ctx.settings());
        if self.old_values != knobs.old_values {
            self.old_values.clone_from(&knobs.old_values);
            self.counted = Default::default();
        }
        let events = tick(&self.lands, &self.show, &knobs, &mut self.counted, now);
        let moved = !events.is_empty();
        for (at, key, data) in events {
            ctx.emit_at(EVENT, &key, data, instant(at));
        }
        ctx.wake_in(fleetd_infra::time::safe_duration_secs(knobs.look_s.max(1.0)));
        if moved {
            Outcome::Changed
        } else {
            Outcome::Unchanged
        }
    }
}

/// `fleet q rollout`: the projection folding `routes.counted`.
struct Projection {
    state: Arc<Mutex<RolloutState>>,
    live: crate::settings::Live,
}

impl Body for Projection {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let mut changed = false;
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        for e in ctx.events() {
            if e.etype != EVENT {
                continue;
            }
            let why = e.data.get("why").and_then(serde_json::Value::as_str).map(str::to_owned);
            let sha = e.data.get("sha").and_then(serde_json::Value::as_str);
            let old = e.data.get("old").and_then(serde_json::Value::as_u64).and_then(|n| usize::try_from(n).ok());
            let checked_at = e.data.get("checked_at").and_then(serde_json::Value::as_f64);
            let at = e.at.duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
            state.apply(at, sha, old, checked_at, why);
            changed = true;
        }
        if changed {
            Outcome::Changed
        } else {
            Outcome::Unchanged
        }
    }

    fn query(&self, args: &[String]) -> Option<Vec<String>> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let now = crate::kernel::secs(crate::clock::now_system_time());
        let knobs = Knobs::of(&self.live.now());
        Some(state.query_args(args, now, knobs.window_s, &knobs.config()))
    }
}

/// Mount `timer:kernel:tick:routes` and `fleet q rollout`: `lands` is the
/// lands fold's read, `show(sha)` reads `routes.json` at `sha`.
pub fn mount(bones: &Bones, lands: Lands, show: Show) -> Result<(), String> {
    let state = Arc::new(Mutex::new(RolloutState::default()));
    bones.project(
        PROJECTION,
        5,
        Mount {
            inputs: vec![Input::Event(EVENT.into())],
            due_in: None,
            at_start: false,
            doc: "old-generation routes in routes.json on main, by land, and their change over the window [--json]".into(),
            body: Box::new(Projection { state, live: bones.live() }),
        },
    )?;
    bones.mount(
        TICK,
        Mount {
            inputs: Vec::new(),
            due_in: None,
            at_start: true,
            doc: "old-generation routes on main's newest land and the land one window (60m) before it, once per commit".into(),
            body: Box::new(Tick { lands, show, old_values: BTreeSet::new(), counted: (BTreeMap::new(), VecDeque::new()) }),
        },
    )
}
