//! Duty 4's resident watches on duty 5's clock (gen3 fleetd/bones/land.py and fleetd/bones/lag.py at a8e73dcfbc): the trunk
//! keeper's record read as main's colour and its red episodes, main's moves read from the trunk reflog, and what the
//! kernel holds the keeper to. One shared fold (`Land`) is read by every job here; each job is the ledger registration
//! gen3 runs (ledger/duty5.jsonl, producer duty 4), mounted on the one clock (`fleetd_bones::Bones::mount`):
//!
//!   deferred `land`, `lag`   resolve the measured checkout on the clock's first turn (a git call), never at compose,
//!                            then mount what reads it; a checkout that does not resolve is tried again, its why said.
//!   source `keeper-record`   the keeper's record (`<repo state>/.state/trunk-keeper.json`) and the trunk reflog
//!                            (`<git common dir>/logs/<keeper_lag.trunk_ref>`, gen3's TrunkTail, which the ledger gives no
//!                            registration of its own: its one reader here is this source, whose verdict is graded against
//!                            main's current tip). Each change folds main's moves, the current fact, the judged tip and
//!                            each red episode whose state moved.
//!   tail `runs`              the lander's run record: one land call per landed run (the lands fold's call-to-main).
//!   red.rs                   subs `red-episode`, `main-red`, `main-unknown`; remedies `page`, `keeper`.
//!   lag.rs                   tick `trunk-fetch`; subs `keeper-lag`, `keeper-on-land`; remedy `owner-push`.
//!   cap.rs                   pass `landmeter` (the land meter's pass, its one path); sub `landmeter-cap` (the red cap the
//!                            land path reads); and `measured`, the checkout duty 5's self-healing reads.
//!
//! On startup, `Source` seeds `MainState` from the keeper's appended verdict ledger (`trunk-keeper.verdicts.jsonl` beside
//! `trunk-keeper.json`) through `lands::read_verdict_samples` so `fleet q main`'s spans and `landmeter-cap`'s red minutes
//! cover the full window across restarts. Not ported here, each with its reader: the `settled` count (the meter's
//! pre-existing reds).

pub mod cap;
pub mod lag;
pub mod lands;
pub mod mainsteps;
pub mod projectlands;
pub mod views;
#[path = "land/lander/queue_metrics.rs"]
pub mod queue_metrics;
pub mod red;

use crate::keeper::mainstate;
use fleetd_bones::clock::{hold, Body, Ctx, Input, Mount, Outcome};
use fleetd_bones::kernel::secs;
use fleetd_bones::land_passes::{lands_apply, main_apply, JudgedRow, LandEvent, LandsState, MainState};
use fleetd_bones::{Bones, Mounter};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub const DEFERRED_LAND: &str = "timer:kernel:deferred:land";
pub const DEFERRED_LAG: &str = "timer:kernel:deferred:lag";
pub const SOURCE: &str = "timer:kernel:source:keeper-record (KeeperRecord)";
pub const RUNS: &str = "timer:kernel:tail:runs";
/// gen3 bones/land.py OPEN_EPISODE.
pub const OPEN: &str = "OPEN";
/// gen3 bones/land.py EPISODE: the fields of an episode the kernel reads.
const EPISODE: [&str; 25] = [
    "culprit", "parent", "subject", "tests", "seat", "judged", "routed_at", "deadline", "window_min", "state", "room", "revert",
    "fixed_on", "why", "closed_at", "was", "superseded_by", "receipt", "override", "first_red_at", "first_red_tip", "first_seen",
    "curing", "seen_on", "claim_key",
];
const ZERO: &str = "0000000000000000000000000000000000000000";
const DAY: f64 = 86_400.0;

/// A keyed machine DM: (seat, text, key) (the front binds duty 9's, as `fleetd_bones::bnw::Tell`).
pub type Tell = fleetd_bones::bnw::Tell;
/// The owner push (duty 14's Notifier): (text) -> whether a channel took it.
pub type Push = Arc<dyn Fn(&str) -> bool + Send + Sync>;
/// Start a keeper unit unless it is already doing a pass: (unit) -> what was done (gen3 scripts/keeper_lag.py `remedy`).
pub type Wake = Arc<dyn Fn(&str, u64) -> String + Send + Sync>;
/// Bring the trunk ref up to date: (repo, ref, timeout s) (gen3 scripts/keeper_lag.py `fetch`).
pub type Fetch = Arc<dyn Fn(&Path, &str, u64) -> Result<(), String> + Send + Sync>;

/// What the front binds for these watches.
#[derive(Clone)]
pub struct Binds {
    pub tell: Tell,
    pub push: Push,
    pub wake: Wake,
    pub fetch: Fetch,
    /// The land service's meter pass (`LandDuty::meter_pass`); None mounts no `pass:landmeter`.
    pub meter: Option<cap::MeterPass>,
    /// Bounded Fab TEST job reader for `fleet q lands` phase attribution (`fleetd-front/src/landfab.rs`), refreshed by `pass:landmeter`.
    pub proof_jobs: Option<lands::ProofJobsRead>,
    /// The fleet home and fab home the lander reads (`land::duty::homes`).
    pub fleet_home: PathBuf,
    pub fab_home: PathBuf,
    /// This release's own root, whose `artifact-manifest.json` names its home checkout (gen3 measured_repo).
    pub release_root: Option<PathBuf>,
}

/// The fleet settings these watches run under, read once at mount from the state root's settings (`Bones::settings`), each
/// with gen3's default (fleetd/defaults.d/bones.json, land.json, landmeter.json).
#[derive(Clone, Debug)]
pub struct Conf {
    pub retain_s: f64,
    pub read_timeout_s: u64,
    pub measured: Option<String>,
    pub trunk_ref: String,
    pub keeper_unit: String,
    pub incremental_unit: String,
    /// The keeper's attribution unit (keeper/wake.rs ATTRIBUTION_SERVICE), the one pass whose converge reverts.
    pub attribution_unit: String,
    /// `keeper_lag.attribute_every` (gen3 "300s"): the attribution tick's cadence, in seconds.
    pub attribute_every_s: f64,
    pub git_timeout_s: u64,
    pub max_minutes: f64,
    pub lag_enabled: bool,
    pub fetch_every_s: f64,
    pub page_after_min: f64,
    pub start_on_land: bool,
    pub on_land_retry_s: f64,
    pub incremental_on_land: bool,
    pub wake_enabled: bool,
    pub red_after_min: f64,
    pub red_grace_min: f64,
    pub unattributed_after_min: f64,
    /// None: `bones.unknown.after_min` does not read as an int, and main-unknown pages nothing (gen3 `unknown_for`).
    pub unknown_after_min: Option<i64>,
    /// `land.meter.last_min` (gen3, 60): the short recent window `fleet q lands` prints beside the release window.
    pub meter_last_min: f64,
    /// `land.meter.every_s` (gen3 120): the meter's pass and the cap's re-judging cadence.
    pub meter_every_s: f64,
    /// `land.red_minutes_cap_per_day` (gen3 30).
    pub red_cap: i64,
    /// `land.phases.run_tail_bytes` (gen3, 8 MiB): the bounded land-runs tail the phases read.
    pub phases_run_tail_bytes: u64,
    /// `land.phases.top_modules` (gen3, 5): how many rung modules the phase line names.
    pub phases_top_modules: usize,
    /// `land.project_lands.hours` (gen3, 24): the window `fleet q lands --project P|--all` reads fab job records over.
    pub project_lands_hours: f64,
    /// `main_watch.*` (task/13713, the example-project gen5-main-watch timer): watch/mainsteps.rs.
    pub main_watch_enabled: bool,
    /// Explicit predecessor state directory. None leaves its timer and outputs alone.
    pub main_watch_handover_dir: Option<String>,
    pub main_watch_land_queues: Vec<String>,
    /// (seat, path glob) pairs, from `seat=glob` words.
    pub main_watch_seat_paths: Vec<(String, String)>,
    pub main_watch_settle_s: f64,
    pub main_watch_retry_s: f64,
    pub main_watch_max_steps: usize,
    pub main_watch_max_details: usize,
    pub main_watch_log_slack_s: f64,
    pub main_watch_log_file_bytes: u64,
    pub main_watch_log_scan_bytes: u64,
}

impl Conf {
    pub fn read(raw: &dyn Fn(&str) -> Option<Value>) -> Conf {
        let num = |k: &str, d: f64, lo: f64, hi: f64| raw(k).and_then(|v| v.as_f64()).filter(|x| (lo..=hi).contains(x)).unwrap_or(d);
        let flag = |k: &str, d: bool| raw(k).and_then(|v| v.as_bool()).unwrap_or(d);
        let text = |k: &str, d: &str| raw(k).and_then(|v| v.as_str().map(str::to_owned)).filter(|s| !s.is_empty()).unwrap_or_else(|| d.into());
        let named = |k: &str| raw(k).and_then(|v| v.as_str().map(str::trim).map(str::to_owned)).filter(|s| !s.is_empty());
        let words = |k: &str, d: &[&str]| -> Vec<String> {
            match raw(k) {
                Some(Value::Array(items)) => items.iter().filter_map(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned).collect(),
                Some(Value::String(s)) => s.split_whitespace().map(str::to_owned).collect(),
                _ => d.iter().map(|s| (*s).to_owned()).collect(),
            }
        };
        use mainsteps::defaults as md;
        Conf {
            retain_s: num("bones.retain_days", 7.0, 1.0, 90.0) * DAY,
            read_timeout_s: num("bones.read_timeout_s", 60.0, 5.0, 600.0) as u64,
            measured: named("land.meter.repo").or_else(|| named("keeper_lag.repo")),
            trunk_ref: text("keeper_lag.trunk_ref", "refs/remotes/origin/main"),
            keeper_unit: text("keeper_lag.unit", "fab-ci-trunk.service"),
            incremental_unit: text("keeper_lag.incremental_unit", "fab-ci-trunk-incremental.service"),
            attribution_unit: crate::keeper::wake::ATTRIBUTION_SERVICE.to_owned(),
            attribute_every_s: match crate::keeper::state::parse_period_s(&text("keeper_lag.attribute_every", "300s")) {
                s if s >= 60.0 => s,
                _ => 300.0,
            },
            git_timeout_s: num("keeper_lag.git_timeout_s", 60.0, 5.0, 600.0) as u64,
            max_minutes: num("keeper_lag.max_minutes", 60.0, 1.0, 10_080.0),
            lag_enabled: flag("bones.keeper_lag.enabled", true),
            fetch_every_s: num("bones.keeper_lag.fetch_every_s", 600.0, 60.0, 86_400.0),
            page_after_min: num("bones.keeper_lag.page_after_min", 20.0, 1.0, 10_080.0),
            start_on_land: flag("bones.keeper_lag.start_on_land", true),
            on_land_retry_s: num("bones.keeper_lag.on_land_retry_s", 60.0, 5.0, 3600.0),
            incremental_on_land: flag("bones.keeper_lag.incremental_on_land", true),
            wake_enabled: flag("bones.keeper.wake_enabled", true),
            red_after_min: num("bones.red.after_min", 20.0, 0.0, 10_080.0),
            red_grace_min: num("bones.red.keeper_grace_min", 20.0, 0.0, 10_080.0),
            unattributed_after_min: num("bones.red.unattributed_after_min", 30.0, 1.0, 10_080.0),
            unknown_after_min: match raw("bones.unknown.after_min") {
                None => Some(90),
                Some(v) => v.as_i64().filter(|n| (1..=10_080).contains(n) && (v.is_i64() || v.is_u64())),
            },
            meter_last_min: num("land.meter.last_min", 60.0, 1.0, 10_080.0),
            meter_every_s: num("land.meter.every_s", 120.0, 30.0, 3600.0),
            red_cap: num("land.red_minutes_cap_per_day", 30.0, 0.0, 1440.0) as i64,
            phases_run_tail_bytes: num("land.phases.run_tail_bytes", 8_388_608.0, 1024.0, 1_073_741_824.0) as u64,
            phases_top_modules: num("land.phases.top_modules", 5.0, 0.0, 100.0) as usize,
            project_lands_hours: num("land.project_lands.hours", 24.0, 0.04, 8760.0),
            main_watch_enabled: flag("main_watch.enabled", md::ENABLED),
            main_watch_handover_dir: named("main_watch.handover_dir"),
            main_watch_land_queues: words("main_watch.land_queues", md::LAND_QUEUES),
            main_watch_seat_paths: words("main_watch.seat_paths", md::SEAT_PATHS).iter()
                .filter_map(|w| w.split_once('=')).filter(|(s, g)| !s.is_empty() && !g.is_empty())
                .map(|(s, g)| (s.to_owned(), g.to_owned())).collect(),
            main_watch_settle_s: num("main_watch.settle_s", md::SETTLE_S, 0.0, 3600.0),
            main_watch_retry_s: num("main_watch.retry_s", md::RETRY_S, 10.0, 86_400.0),
            main_watch_max_steps: num("main_watch.max_steps", md::MAX_STEPS, 1.0, 10_000.0) as usize,
            main_watch_max_details: num("main_watch.max_details", md::MAX_DETAILS, 0.0, 100.0) as usize,
            main_watch_log_slack_s: num("main_watch.log_slack_s", md::LOG_SLACK_S, 0.0, 86_400.0),
            main_watch_log_file_bytes: num("main_watch.log_file_bytes", md::LOG_FILE_BYTES, 4096.0, 1_073_741_824.0) as u64,
            main_watch_log_scan_bytes: num("main_watch.log_scan_bytes", md::LOG_SCAN_BYTES, 4096.0, 4_294_967_296.0) as u64,
        }
    }
}

/// The measured checkout, resolved once (gen3 live.py `where`).
#[derive(Clone, Debug)]
pub struct Where {
    pub repo: PathBuf,
    pub trunk_ref: String,
    pub reflog: PathBuf,
    pub keeper_record: PathBuf,
    pub land_runs: PathBuf,
}

/// The keeper's whole verdicts, as the lag reads them (gen3 lag.py `state["verdict"]`).
#[derive(Clone, Debug, Default)]
pub struct Verdict {
    pub sha: String,
    pub colour: Option<String>,
    pub unread: Option<u64>,
    pub why: Option<String>,
    pub provenance: Option<String>,
    pub whole: bool,
}

/// The lag fold (gen3 lag.py `init`/`apply`).
#[derive(Clone, Debug, Default)]
pub struct Lag {
    pub moves: Vec<(f64, String)>,
    pub index: HashMap<String, usize>,
    pub judged: Option<String>,
    pub judged_at: Option<f64>,
    pub verdict: Option<Verdict>,
    pub off_since: Option<f64>,
}

/// gen3 lag.py MOVES_KEPT.
const MOVES_KEPT: usize = 2000;

impl Lag {
    fn settle(&mut self, on_judged: bool, at: f64) {
        let on = self.judged.as_ref().is_some_and(|j| self.index.contains_key(j));
        if on {
            self.off_since = None;
        } else if !self.moves.is_empty() && self.off_since.is_none() {
            self.off_since = Some(if on_judged { self.moves.last().map_or(at, |m| m.0) } else { at });
        }
    }

    /// gen3 apply(land.pushed).
    pub fn pushed(&mut self, at: f64, new: &str) {
        if !self.index.contains_key(new) {
            self.moves.push((at, new.to_string()));
            self.index.insert(new.to_string(), self.moves.len() - 1);
            if self.moves.len() > MOVES_KEPT {
                let drop = self.moves.len() - MOVES_KEPT;
                self.moves.drain(..drop);
                self.index = self.moves.iter().enumerate().map(|(i, (_, s))| (s.clone(), i)).collect();
            }
        }
        self.settle(false, at);
    }

    /// gen3 apply(keeper.judged): only a whole verdict settles a land.
    pub fn judged(&mut self, at: f64, v: Verdict) {
        if v.whole {
            self.judged = Some(v.sha.clone());
            self.judged_at = Some(at);
        }
        self.verdict = Some(v);
        self.settle(true, at);
    }

    /// gen3 `behind`: (since, key, lands behind) of the oldest land main carries that the keeper has not judged.
    pub fn behind(&self) -> Option<(f64, String, Option<usize>)> {
        let last = self.moves.last()?;
        if self.judged.as_deref() == Some(last.1.as_str()) {
            return None;
        }
        if let Some(at) = self.judged.as_ref().and_then(|j| self.index.get(j)) {
            let (since, sha) = &self.moves[at + 1];
            return Some((*since, sha.clone(), Some(self.moves.len() - at - 1)));
        }
        let since = self.off_since.unwrap_or(last.0);
        Some((since, format!("off@{}", since as i64), None))
    }

    /// gen3 `_unjudged`: the newest verdict's own words when it judged nothing.
    pub fn unjudged(&self) -> String {
        let Some(v) = self.verdict.as_ref().filter(|v| !v.whole) else { return String::new() };
        let said = v.why.clone().filter(|w| !w.is_empty()).unwrap_or_else(|| match (v.unread, v.provenance.as_deref()) {
            (Some(n), _) if n > 0 => format!("{n} unread"),
            (_, Some("incremental")) => "an incremental verdict, not a whole-suite pass".into(),
            _ => "not a whole verdict".into(),
        });
        let sha: String = v.sha.chars().take(12).collect();
        format!("; its newest verdict on {} judged nothing ({said})", if sha.is_empty() { "?".into() } else { sha })
    }
}

/// The trunk reflog's read state as gen3 `FileTail.read_state` names it; `Read` is the state whose empty fold is a real
/// zero, never an unknown.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum TrunkRead {
    #[default]
    Never,
    Read,
    Absent,
    Unreadable(String),
}

/// Everything the record, the trunk and the run record fold into, shared by every job here.
#[derive(Default)]
pub struct Land {
    pub where_: Option<Where>,
    /// Why the checkout did not resolve, or the record or reflog did not read; None while they read.
    pub why: Option<String>,
    pub trunk_read: TrunkRead,
    trunk_tail: Option<fleetd_bones::loops::FileTail>,
    pub current_tip: Option<String>,
    pub lands: LandsState,
    pub lag: Lag,
    pub main: MainState,
    /// The keeper's record as last read (gen3 KeeperRecord.snapshot): `judged`, `episodes`, `running`.
    pub snapshot: Option<Map<String, Value>>,
    verdicts_seeded: bool,
    record_stamp: Option<(u64, u64, i128)>,
    record_fact: Option<Map<String, Value>>,
    judged_shape: Option<(String, String, Option<String>, Option<String>)>,
    judged_whole: Option<(String, String, Option<String>, Option<String>)>,
    /// Each episode by `<culprit>@<routed_at>`, as the record last read it, and the fact its dedup keys on.
    pub episodes: BTreeMap<String, Map<String, Value>>,
    /// The episode ids in the order each was first folded (gen3's `by`, a Python dict): `fleet q episodes` breaks a tie of
    /// `routed_at` by it.
    pub episode_order: Vec<String>,
    seen: HashMap<String, (Value, Value, Value)>,
    /// True once `pass:landmeter` is mounted on the clock (`Binds::meter` is Some).
    pub meter_mounted: bool,
    /// The last `pass:landmeter` publication of Fab proof jobs for `fleet q lands`.
    pub meter_published: Option<lands::PublishedMeter>,
}

pub type Held = Arc<Mutex<Land>>;

fn text(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str).map(str::to_owned)
}

/// gen3 landmeter.py `parse_reflog`: (old, new, at, kind) of one reflog line.
pub fn parse_reflog(line: &str) -> Option<(String, String, f64, &'static str)> {
    let (head, msg) = line.split_once('\t').unwrap_or((line, ""));
    let words: Vec<&str> = head.split_whitespace().collect();
    if words.len() < 4 || words[0].len() != 40 || words[1].len() != 40 {
        return None;
    }
    let at: i64 = words[words.len() - 2].parse().ok()?;
    Some((words[0].into(), words[1].into(), at as f64, if msg.starts_with("update by push") { "push" } else { "fetch" }))
}

/// Build the freshness probe object for `row`, attaching the keeper's quiet-main heartbeat (`checked_at`) when it
/// matches `row.tip`.
pub(crate) fn freshness_judged(main: &MainState, row: &JudgedRow) -> Value {
    let mut doc = serde_json::json!({"sha": row.tip, "published_at": row.at});
    // Reflog timestamps have second precision: a zero count cannot overrule a known tip mismatch.
    if let Some(checked) = main.checked_for(row.tip.as_deref()).filter(|_| !row.stale) {
        doc["checked_at"] = serde_json::json!(checked);
    }
    doc
}

/// A row of the fold `main` from one `view` fact and the publication it read (gen3 KeeperRecord `_record_events`'
/// `judged`: the fact, and the publication's own `charge`).
pub fn judged_row(fact: &Map<String, Value>, judged: Option<&Value>) -> JudgedRow {
    let f = |k: &str| fact.get(k).and_then(Value::as_f64);
    let n = |k: &str| fact.get(k).and_then(Value::as_u64).unwrap_or(0);
    JudgedRow {
        at: f("at").unwrap_or(0.0),
        published_at: f("published_at"),
        tip: text(fact.get("tip")),
        main_tip: text(fact.get("main_tip")),
        colour: text(fact.get("colour")).unwrap_or_else(|| "UNKNOWN".into()),
        provenance: text(fact.get("provenance")),
        modules: fact.get("modules").and_then(Value::as_u64),
        red: n("red"),
        unread: n("unread"),
        stale: fact.get("stale").and_then(Value::as_bool).unwrap_or(false),
        gap: false,
        why: text(fact.get("why")),
        run_since: f("run_since"),
        run_tip: text(fact.get("run_tip")),
        reds: fact.get("reds").and_then(Value::as_array).map(|a| a.iter().map(fleetd_bones::tails::py_str).collect()).unwrap_or_default(),
        charge: Some(mainstate::charge(judged)),
    }
}

impl Land {
    /// gen3 TrunkTail: main's moves past the reflog cursor, each a land (`land.pushed`) the lag and the lands fold read.
    fn read_trunk(&mut self, w: &Where, now: f64, retain_s: f64, timeout_s: u64) -> bool {
        let before = self.trunk_read.clone();
        let mut tail = self
            .trunk_tail
            .take()
            .filter(|t| t.path == w.reflog)
            .unwrap_or_else(|| fleetd_bones::loops::FileTail::new("trunk", w.reflog.clone()));
        let mut lines = Vec::new();
        let gaps = tail.poll(now, |line, _| {
            lines.push(line.to_string());
            fleetd_bones::loops::DecodeAction::Events(Vec::new())
        });
        let state = tail.read_state;
        let tail_why = tail.why.clone();
        self.trunk_tail = Some(tail);
        self.trunk_read = match state {
            fleetd_bones::loops::ReadState::Never => TrunkRead::Never,
            fleetd_bones::loops::ReadState::Read => TrunkRead::Read,
            fleetd_bones::loops::ReadState::Absent => TrunkRead::Absent,
            fleetd_bones::loops::ReadState::Unreadable => TrunkRead::Unreadable(tail_why.clone().unwrap_or_else(|| "the trunk reflog could not be read".into())),
        };
        if self.trunk_read != TrunkRead::Read {
            self.why = match &self.trunk_read {
                TrunkRead::Absent => Some(format!("the trunk reflog {} is not there", w.reflog.display())),
                TrunkRead::Unreadable(why) => Some(why.clone()),
                _ => self.why.clone(),
            };
            self.current_tip = None;
            return before != self.trunk_read;
        }
        if tail_why.is_some() || !gaps.is_empty() {
            self.current_tip = None;
        }
        self.why = None;
        let mut moved = before != TrunkRead::Read;
        let mut moves = Vec::new();
        for line in lines {
            let Some((old, new, at, kind)) = parse_reflog(&line) else {
                self.current_tip = None;
                continue;
            };
            let tip = (new != ZERO).then(|| new.clone());
            moved |= tip != self.current_tip;
            self.current_tip = tip;
            if at >= now - retain_s && old != ZERO && new != ZERO && old != new {
                moves.push((old, new, at, kind));
            }
        }
        let pairs: Vec<(String, String)> = moves.iter().map(|(old, new, _, _)| (old.clone(), new.clone())).collect();
        let mut commit_reads = lands::moves_commits(&w.repo, &pairs, timeout_s).into_iter();
        for (old, new, at, kind) in moves {
            self.lag.pushed(at, &new);
            let got = commit_reads.next().unwrap_or_else(|| lands::move_commits(&w.repo, &old, &new, timeout_s));
            lands_apply(&mut self.lands, LandEvent::Pushed {
                key: format!("{new}@{}", at as i64),
                at,
                observed_at: Some(now),
                old: Some(old),
                new,
                kind: kind.into(),
                ref_name: Some(w.trunk_ref.clone()),
                forward: Some(got.forward),
                lane: got.lane,
                commits: got.commits,
            });
            moved = true;
        }
        moved
    }

    /// Seed `self.main` once from `trunk-keeper.verdicts.jsonl` (via `lands::read_verdict_samples`, the shared reader)
    /// so `fleet q main`'s spans and `landmeter-cap`'s 24h red minutes survive restarts. Only rows strictly older than
    /// the current record's `at` are seeded, retaining one preceding anchor row before `now - retain_s`.
    fn seed_verdicts(&mut self, keeper_record: &Path, doc: &Map<String, Value>, now: f64, retain_s: f64, tail_bytes: u64) -> bool {
        if self.verdicts_seeded {
            return false;
        }
        if !self.main.published.iter().all(|r| r.published_at.is_none()) {
            self.verdicts_seeded = true;
            return false;
        }
        let samples = match lands::read_verdict_samples(keeper_record, tail_bytes, now) {
            Ok((_, rows)) => {
                self.verdicts_seeded = true;
                rows
            }
            Err((_, lands::VerdictLedgerErr::Absent)) => {
                if self.snapshot.is_some() {
                    self.verdicts_seeded = true;
                }
                return false;
            }
            Err((_, lands::VerdictLedgerErr::Unreadable(_) | lands::VerdictLedgerErr::Corrupt(_))) => {
                self.verdicts_seeded = true;
                return false;
            }
        };
        let judged = doc.get("judged").filter(|j| j.is_object());
        let next_at = match self.current_tip.as_deref() {
            Some(tip) => {
                let fact = mainstate::view(judged, None, Some(tip));
                if fact.get("colour").and_then(Value::as_str) == Some("UNKNOWN") {
                    now
                } else {
                    fact.get("at").and_then(Value::as_f64).unwrap_or(now)
                }
            }
            None => now,
        };
        let mut deduped: Vec<lands::VerdictSample> = Vec::new();
        for s in samples {
            if s.at >= next_at {
                continue;
            }
            if let Some(last) = deduped.last_mut() {
                if (last.at - s.at).abs() < f64::EPSILON {
                    *last = s;
                    continue;
                }
            }
            deduped.push(s);
        }
        let cut = now - retain_s;
        let mut anchor: Option<lands::VerdictSample> = None;
        let mut in_window: Vec<lands::VerdictSample> = Vec::new();
        for s in deduped {
            if s.at < cut {
                anchor = Some(s);
            } else {
                in_window.push(s);
            }
        }
        if anchor.is_none() && in_window.is_empty() {
            return false;
        }
        self.main.published.clear();
        self.main.transitions.clear();
        self.main.history.clear();
        self.record_fact = None;
        for s in anchor.into_iter().chain(in_window) {
            let row = JudgedRow {
                at: s.at,
                published_at: Some(s.at),
                tip: Some(s.sha),
                main_tip: None,
                colour: s.colour,
                provenance: (!s.prov.is_empty()).then_some(s.prov),
                modules: s.modules,
                red: s.red_c,
                unread: s.unread_c,
                stale: false,
                gap: false,
                why: s.why,
                run_since: None,
                run_tip: None,
                reds: Vec::new(),
                charge: Some((s.red_c, s.unread_c)),
            };
            main_apply(&mut self.main, s.at, retain_s, row);
        }
        true
    }

    /// gen3 KeeperRecord.poll: re-read the record when its file moved, then fold the current fact, the judged tip and each
    /// episode whose state moved. A record caught mid-write reads as nothing this run and is read again on the next.
    fn read_record(&mut self, path: &Path, now: f64, retain_s: f64, tail_bytes: u64) -> bool {
        use std::os::unix::fs::MetadataExt;
        match std::fs::metadata(path) {
            Err(e) => {
                self.snapshot = None;
                self.record_stamp = None;
                if e.kind() != std::io::ErrorKind::NotFound {
                    self.why = Some(format!("stat {}: {e}", path.display()));
                }
            }
            Ok(st) => {
                let stamp = (st.ino(), st.size(), i128::from(st.mtime()) * 1_000_000_000 + i128::from(st.mtime_nsec()));
                if self.record_stamp != Some(stamp) {
                    match fleetd_infra::fs::read_regular(path).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()) {
                        Some(Value::Object(doc)) => {
                            self.record_stamp = Some(stamp);
                            self.snapshot = Some(doc);
                            self.why = None;
                        }
                        _ => {
                            self.snapshot = None;
                            self.record_stamp = None;
                            self.why = Some("the keeper's record is unreadable".into());
                        }
                    }
                }
            }
        }
        let doc = self.snapshot.clone().unwrap_or_default();
        let seeded = self.seed_verdicts(path, &doc, now, retain_s, tail_bytes);
        seeded | self.fold_record(&doc, now, retain_s)
    }

    /// gen3 KeeperRecord `_read`: what one already-read record document folds, graded against `current_tip`: the current
    /// fact (`main`), the judged tip (`lag`) and each episode whose state moved. `read_record` calls it on each read.
    pub fn fold_record(&mut self, doc: &Map<String, Value>, now: f64, retain_s: f64) -> bool {
        let judged = doc.get("judged").filter(|j| j.is_object()).cloned();
        let mut changed = self.record_events(judged.as_ref(), now, retain_s);
        changed |= self.judged_events(doc, judged.as_ref(), now);
        changed |= self.episode_events(doc, now);
        changed
    }

    /// gen3 `_record_events`: one complete current fact, graded against main's current tip.
    fn record_events(&mut self, judged: Option<&Value>, now: f64, retain_s: f64) -> bool {
        let next_checked = judged.and_then(|j| {
            let sha = j.get("sha").and_then(Value::as_str).filter(|s| !s.is_empty())?;
            let at = j.get("checked_at").filter(|v| mainstate::timestamp(Some(v))).and_then(Value::as_f64)?;
            Some((sha.to_string(), at))
        });
        let checked_changed = self.main.checked_at != next_checked;
        if checked_changed {
            self.main.checked_at = next_checked;
        }
        let mut fact = match self.current_tip.as_deref() {
            Some(tip) => mainstate::view(judged, None, Some(tip)),
            None => {
                let mut f = mainstate::view(None, None, None);
                f.insert("why".into(), "current main tip unavailable".into());
                f
            }
        };
        if self.record_fact.as_ref() == Some(&fact) {
            return checked_changed;
        }
        self.record_fact = Some(fact.clone());
        if fact.get("colour").and_then(Value::as_str) == Some("UNKNOWN") {
            fact.insert("at".into(), now.into());
        }
        main_apply(&mut self.main, now, retain_s, judged_row(&fact, judged));
        true
    }

    /// gen3 `_read`'s `keeper.judged`: what the verdict read, not only the tip it names; an UNKNOWN judged nothing.
    fn judged_events(&mut self, doc: &Map<String, Value>, judged: Option<&Value>, now: f64) -> bool {
        let whole_view = |v: &Map<String, Value>| {
            matches!(v.get("colour").and_then(Value::as_str), Some("GREEN" | "RED"))
                && v.get("provenance").and_then(Value::as_str) != Some("incremental")
        };
        let shape = |sha: &str, v: &Map<String, Value>| {
            (sha.to_string(), text(v.get("colour")).unwrap_or_default(), text(v.get("why")), text(v.get("provenance")))
        };
        let unread_n = |row: Option<&Value>| row.and_then(|r| r.get("unread")).and_then(Value::as_array).map(|a| a.len() as u64);
        let mut changed = false;
        let view = mainstate::view(judged, None, None);
        let current_whole = whole_view(&view);
        let mut whole_emitted = false;
        if !current_whole {
            let mut candidates: Vec<&Value> = judged.and_then(|j| j.get("late_whole")).filter(|r| r.is_object()).into_iter().collect();
            candidates.extend(doc.get("whole_green").and_then(Value::as_array).into_iter().flat_map(|a| a.iter().rev()));
            let prior = candidates.into_iter().filter(|r| r.is_object()).find_map(|row| {
                let sha = row.get("sha").and_then(Value::as_str).filter(|s| !s.is_empty())?;
                let v = mainstate::view(Some(row), None, None);
                whole_view(&v).then(|| (row, sha.to_string(), v))
            });
            if let Some((row, sha, v)) = prior {
                let s = shape(&sha, &v);
                if Some(&s) != self.judged_whole.as_ref() {
                    self.judged_whole = Some(s);
                    whole_emitted = true;
                    let at = ["at", "published_at"].iter().find_map(|k| row.get(*k).filter(|v| mainstate::timestamp(Some(v))).and_then(Value::as_f64)).unwrap_or(now);
                    self.lag.judged(at, Verdict { sha, colour: text(v.get("colour")), unread: unread_n(Some(row)), why: text(v.get("why")), provenance: text(v.get("provenance")), whole: true });
                    changed = true;
                }
            }
        }
        let Some(sha) = judged.and_then(|j| j.get("sha")).and_then(Value::as_str).filter(|s| !s.is_empty()) else { return changed };
        let s = shape(sha, &view);
        if Some(&s) != self.judged_shape.as_ref() || whole_emitted {
            self.judged_shape = Some(s.clone());
            if current_whole {
                self.judged_whole = Some(s);
            }
            let at = judged.and_then(|j| j.get("at")).filter(|a| mainstate::timestamp(Some(a))).and_then(Value::as_f64).unwrap_or(now);
            self.lag.judged(at, Verdict { sha: sha.into(), colour: text(view.get("colour")), unread: unread_n(judged), why: text(view.get("why")), provenance: text(view.get("provenance")), whole: current_whole });
            changed = true;
        }
        changed
    }

    /// gen3 `_read`'s `keeper.episode`: each episode whose state, cure claim or deadline moved; an OPEN one waits until routed.
    fn episode_events(&mut self, doc: &Map<String, Value>, now: f64) -> bool {
        let book = doc.get("converge").and_then(|c| c.get("episodes")).and_then(Value::as_array).cloned().unwrap_or_default();
        let mut changed = false;
        for e in book.iter().filter_map(Value::as_object) {
            let Some(culprit) = e.get("culprit").and_then(Value::as_str).filter(|c| !c.is_empty()) else { continue };
            let state = e.get("state").and_then(Value::as_str);
            if state == Some(OPEN) && !mainstate::timestamp(e.get("routed_at")) {
                continue;
            }
            let routed = e.get("routed_at").and_then(Value::as_f64).unwrap_or(0.0);
            let at = e.get("closed_at").and_then(Value::as_f64).filter(|t| *t != 0.0).unwrap_or(if routed != 0.0 { routed } else { now });
            if !(at.is_finite() && at > 0.0) {
                continue;
            }
            let id = format!("{culprit}@{}", routed as i64);
            let curing = e.get("curing").filter(|c| c.is_object()).and_then(|c| c.get("sha")).cloned().unwrap_or(Value::Null);
            let fact = (e.get("state").cloned().unwrap_or(Value::Null), curing, e.get("deadline").cloned().unwrap_or(Value::Null));
            if self.seen.get(&id) == Some(&fact) {
                continue;
            }
            self.seen.insert(id.clone(), fact);
            let mut row: Map<String, Value> = EPISODE.iter().map(|k| (k.to_string(), e.get(*k).cloned().unwrap_or(Value::Null))).collect();
            row.insert("id".into(), Value::String(id.clone()));
            if self.episodes.insert(id.clone(), row).is_none() {
                self.episode_order.push(id);
            }
            changed = true;
        }
        changed
    }
}

/// gen3 bones/land.py `open_episodes`: the OPEN episodes, oldest routed first.
pub fn open_episodes(land: &Land) -> Vec<&Map<String, Value>> {
    let mut out: Vec<_> = land.episodes.values().filter(|e| e.get("state").and_then(Value::as_str) == Some(OPEN)).collect();
    out.sort_by(|a, b| num(a.get("routed_at")).total_cmp(&num(b.get("routed_at"))));
    out
}

fn num(v: Option<&Value>) -> f64 {
    v.and_then(Value::as_f64).unwrap_or(0.0)
}

/// gen3 `run_episodes`: every episode the keeper opened for the red run main is in now, but a cure (FIXED, GONE).
pub fn run_episodes<'a>(land: &'a Land, since: f64, tip: &str) -> Vec<&'a Map<String, Value>> {
    let mut out: Vec<_> = land
        .episodes
        .values()
        .filter(|e| !matches!(e.get("state").and_then(Value::as_str), Some("FIXED" | "GONE")))
        .filter(|e| {
            e.get("judged").and_then(Value::as_str) == Some(tip)
                || e.get("first_red_at").filter(|v| v.is_number()).or(e.get("routed_at")).filter(|v| v.is_number()).and_then(Value::as_f64).is_some_and(|f| f >= since)
        })
        .collect();
    out.sort_by(|a, b| num(a.get("routed_at")).total_cmp(&num(b.get("routed_at"))));
    out
}

/// The source job: the keeper's record and the trunk reflog, folded into `Land`.
struct Source {
    land: Held,
    conf: Conf,
}

impl Body for Source {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let now = secs(ctx.now);
        let mut l = hold(&self.land);
        let Some(w) = l.where_.clone() else { return Outcome::Unchanged };
        let moved = l.read_trunk(&w, now, self.conf.retain_s, self.conf.read_timeout_s);
        let read = l.read_record(&w.keeper_record, now, self.conf.retain_s, self.conf.phases_run_tail_bytes);
        if moved || read { Outcome::Changed } else { Outcome::Unchanged }
    }
}

/// gen3 bones/land.py `land_call`/`runs_decoder`: one land call per landed `land` row inside the retain window. A gen5 land
/// driver row (scripts/land, its `ts` an ISO string) is read as `lands::gen5_driver_row` gives it: a pushed row is a
/// landed call at its waiter's start.
pub fn land_call(line: &str, now: f64, retain_s: f64) -> Option<(String, f64, Option<f64>)> {
    if !line.contains("\"landed\"") && !line.contains("\"pushed\"") {
        return None;
    }
    let row: Value = serde_json::from_str(line).ok()?;
    let row = if row.get("ts").is_some_and(Value::is_string) { lands::gen5_driver_row(&row)? } else { row };
    if row.get("kind").and_then(Value::as_str) != Some("land") || row.get("outcome").and_then(Value::as_str) != Some("landed") {
        return None;
    }
    let tip = row.get("pushed").and_then(Value::as_str).or_else(|| row.get("head").and_then(Value::as_str))?;
    let started = row.get("ts").filter(|t| mainstate::timestamp(Some(t))).and_then(Value::as_f64)?;
    let sha = tip.len() == 40 && tip.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    if !sha || (retain_s > 0.0 && started < now - retain_s) {
        return None;
    }
    // Older reconciliation rows stamped their confirmation, not the earlier push; leave those to the reflog too.
    let pushed_at = if fleetd_infra::json::truthy_opt(row.get("settled_unknown_push")) {
        None
    } else {
        row.get("pushed_ts").filter(|t| mainstate::timestamp(Some(t))).and_then(Value::as_f64)
    };
    Some((tip.to_string(), started, pushed_at))
}

/// The `runs` tail: each landed run's start is the land call the lands fold times from.
struct Runs {
    land: Held,
    conf: Conf,
}

impl Body for Runs {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let now = secs(ctx.now);
        let mut l = hold(&self.land);
        let mut changed = false;
        for (_, delta) in &ctx.deltas {
            for line in String::from_utf8_lossy(&delta.bytes).lines() {
                if let Some((tip, started, pushed_at)) = land_call(line, now, self.conf.retain_s) {
                    if lands_apply(&mut l.lands, LandEvent::Called { tip, started, pushed_at }) {
                        changed = true;
                    }
                }
            }
        }
        if changed { Outcome::Changed } else { Outcome::Unchanged }
    }
}

/// The measured checkout (gen3 landmeter.py `measured_repo` and live.py `where`): `land.meter.repo`, else
/// `keeper_lag.repo`, else the release's home repo, its main checkout and its land state found from the files (the lander's
/// own `project_root`, `common_gitdir` and state dir), so composing runs no process.
pub fn resolve(conf: &Conf, binds: &Binds) -> Result<Where, String> {
    let named = conf.measured.clone().map(PathBuf::from).or_else(|| {
        let root = binds.release_root.as_ref()?;
        let doc: Value = serde_json::from_slice(&fleetd_infra::fs::read_regular(&root.join("artifact-manifest.json")).ok()?).ok()?;
        doc.get("home_repo").and_then(Value::as_str).filter(|h| !h.is_empty()).map(PathBuf::from)
    });
    let repo = named.or_else(|| binds.release_root.clone()).ok_or("no measured checkout: land.meter.repo and keeper_lag.repo are empty and no release root names its home repo")?;
    let missing = || format!("no git checkout at {} (land.meter.repo, keeper_lag.repo)", repo.display());
    crate::land::lander::checkout_root(&repo).ok_or_else(missing)?;
    let top = crate::land::lander::project_root(&repo);
    let common = crate::land::lander::common_gitdir(&top).ok_or_else(missing)?;
    let landfast = crate::land::lander::state_dir_path(&binds.fab_home, &binds.fleet_home, &top);
    let state = landfast.parent().map(Path::to_path_buf).unwrap_or_else(|| landfast.clone());
    if !valid_full_ref(&conf.trunk_ref) {
        return Err(format!("invalid keeper_lag.trunk_ref: {:?}", conf.trunk_ref));
    }
    Ok(Where {
        reflog: common.join("logs").join(&conf.trunk_ref),
        trunk_ref: conf.trunk_ref.clone(),
        keeper_record: state.join("trunk-keeper.json"),
        land_runs: landfast.join(crate::land::lander::LEDGER),
        repo: top,
    })
}

/// One deferred resolve: the first run finds the checkout and mounts its jobs, then retires. One that does not resolve says
/// why and is tried again when the settings that name the checkout move (gen3 tried each pass; this clock has no pass, and
/// a timer would wake a fleet at rest for a checkout nobody named).
struct Deferred {
    land: Held,
    /// Whether its jobs are mounted (at compose, when the checkout resolved there).
    mounted: bool,
    root: PathBuf,
    conf: Conf,
    binds: Binds,
    mounter: Mounter,
    mount: fn(&Mounter, &Held, &Conf, &Binds, &Where) -> Result<(), String>,
}

impl Body for Deferred {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        if self.mounted {
            ctx.retire();
            return Outcome::Unchanged;
        }
        if let Ok(settings) = fleetd_bones::settings::Settings::load(&self.root) {
            self.conf = Conf::read(&|k| settings.raw(k).cloned());
        }
        let found = hold(&self.land).where_.clone();
        let w = match found.map_or_else(|| resolve(&self.conf, &self.binds), Ok) {
            Ok(w) => w,
            Err(why) => {
                hold(&self.land).why = Some(why.clone());
                return Outcome::Failed(why);
            }
        };
        hold(&self.land).where_ = Some(w.clone());
        match (self.mount)(&self.mounter, &self.land, &self.conf, &self.binds, &w) {
            Ok(()) => {
                self.mounted = true;
                ctx.retire();
                Outcome::Changed
            }
            Err(why) => Outcome::Failed(why),
        }
    }
}

fn mount_land(m: &Mounter, land: &Held, conf: &Conf, binds: &Binds, w: &Where) -> Result<(), String> {
    let source = Source { land: Arc::clone(land), conf: conf.clone() };
    let inputs = vec![Input::File(w.keeper_record.clone()), Input::File(w.reflog.clone())];
    m.mount(SOURCE, Mount { inputs, due_in: None, at_start: true, doc: "the keeper's record and main's moves: main's colour, the judged tip, the red episodes".into(), body: Box::new(source) })?;
    let runs = Runs { land: Arc::clone(land), conf: conf.clone() };
    // The gen5 land driver's record (scripts/land) beside the land service's: on gen5 every land call is there.
    let mut inputs = vec![Input::Ledger(w.land_runs.clone())];
    inputs.extend(lands::gen5_runs_path(&w.land_runs, &w.repo, &binds.fleet_home, &binds.fab_home).map(Input::Ledger));
    m.mount(RUNS, Mount { inputs, due_in: None, at_start: true, doc: "the lander's and the land driver's run records: one land call per landed run".into(), body: Box::new(runs) })?;
    cap::mount_pass(m, land, conf, binds, w)
}

/// Mount every duty 4 watch on `bones` over one shared fold: the subscriptions that read the source, the remedies, and
/// the two deferred resolves. A checkout that resolves now has its source, run tail and fetch mounted now (a file read, no
/// process); one that does not is the deferred resolves' to find, when the settings that name it move.
pub fn mount(bones: &Bones, binds: Binds) -> Result<Held, String> {
    mount_inner(bones, binds, None)
}

/// The resident binds the existing keyed room door for the opt-in watchdog. Other keeper watches
/// still use `Binds::tell`; this subscription never wakes an owner by both room and DM.
pub fn mount_with_room(bones: &Bones, binds: Binds, room: Arc<dyn crate::land::ports::RoomPost>) -> Result<Held, String> {
    mount_inner(bones, binds, Some(room))
}

fn mount_inner(bones: &Bones, binds: Binds, room: Option<Arc<dyn crate::land::ports::RoomPost>>) -> Result<Held, String> {
    let settings = bones.settings();
    let conf = Conf::read(&|k| settings.raw(k).cloned());
    let land: Held = Arc::new(Mutex::new(Land::default()));
    red::mount(bones, &land, &conf, &binds)?;
    lag::mount(bones, &land, &conf, &binds)?;
    mainsteps::mount(&bones.mounter(), &land, &conf, room)?;
    cap::mount(bones, &land, &conf, &binds)?;
    lands::mount_projection(bones, &land, &conf, &bones.state_root().join("seats"), &binds.fleet_home, &binds.fab_home)?;
    views::mount(bones, &land, &binds.fleet_home, &binds.fab_home)?;
    queue_metrics::mount_projection(bones)?;
    let found = resolve(&conf, &binds);
    let mounted = match &found {
        Ok(w) => {
            hold(&land).where_ = Some(w.clone());
            mount_land(&bones.mounter(), &land, &conf, &binds, w)?;
            lag::mount_ticks(&bones.mounter(), &land, &conf, &binds, w)?;
            true
        }
        Err(why) => {
            hold(&land).why = Some(why.clone());
            false
        }
    };
    let deferred = |mount: fn(&Mounter, &Held, &Conf, &Binds, &Where) -> Result<(), String>| Deferred {
        land: Arc::clone(&land),
        mounted,
        root: bones.state_root().to_path_buf(),
        conf: conf.clone(),
        binds: binds.clone(),
        mounter: bones.mounter(),
        mount,
    };
    let named = || vec![Input::File(bones.state_root().join("settings.json"))];
    bones.mount(DEFERRED_LAND, Mount { inputs: named(), due_in: None, at_start: true, doc: "resolve the measured checkout, then mount the keeper record and the run record".into(), body: Box::new(deferred(mount_land)) })?;
    bones.mount(DEFERRED_LAG, Mount { inputs: named(), due_in: None, at_start: true, doc: "resolve the measured checkout, then mount the trunk fetch and the attribution tick".into(), body: Box::new(deferred(lag::mount_ticks)) })?;
    Ok(land)
}

/// The measured checkout as duty 5's self-healing reads it (`fleetd_bones::Bones::bind_measured`): its keeper logs, land
/// ledger, the code that runs and git in it, read from this fold's resolution at each call.
pub fn measured(land: &Held, binds: &Binds) -> fleetd_bones::land_passes::Measured {
    let (land, release) = (Arc::clone(land), binds.release_root.clone());
    let conf = Conf::read(&|_| None);
    Arc::new(move || cap::checkout(&land, &conf, release.as_deref()))
}

/// The escalation seat (`tasks.trunk_keeper.escalation_seat`, fab), read at each use: None names nobody.
pub fn escalation(fab_home: &Path) -> Option<String> {
    let doc = crate::land::lander::override_doc(fab_home);
    crate::land::lander::over(&doc, "tasks.trunk_keeper.escalation_seat", now()).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned)
}

/// One keyed DM to `seat`, or why it was not delivered (gen3 Kernel.deliver).
pub fn deliver(tell: &Tell, seat: Option<&str>, text: &str, key: &str) -> Result<(), String> {
    match seat.filter(|s| !s.is_empty()) {
        Some(seat) => tell(seat, text, key),
        None => Err("tasks.trunk_keeper.escalation_seat names no seat".into()),
    }
}

fn now() -> f64 {
    secs(fleetd_bones::clock::utc_to_system_time(fleetd_bones::clock::now_utc()))
}

/// gen3 scripts/keeper_lag.py `remedy`: start a keeper unit unless it is already doing a pass.
pub fn systemctl_wake(unit: &str, timeout_s: u64) -> String {
    let run = |args: &[&str]| {
        let mut cmd = std::process::Command::new("systemctl");
        cmd.arg("--user").args(args);
        fleetd_infra::child::capped(&mut cmd, None, Duration::from_secs(timeout_s.max(1)), 64 * 1024)
    };
    let state = match run(&["is-active", unit]) {
        Ok(got) => Some(String::from_utf8_lossy(&got.out).trim().to_string()).filter(|s| !s.is_empty()).unwrap_or_else(|| "unknown".into()),
        Err(e) => format!("unread: {e}"),
    };
    if matches!(state.as_str(), "active" | "activating" | "reloading") {
        return format!("the keeper unit {unit} is already {state}; {}", lag::BUSY);
    }
    match run(&["start", "--no-block", unit]) {
        Ok(got) if got.code() == Some(0) => format!("started the keeper unit {unit} (it was {state})"),
        Ok(got) => format!("REFUSED: starting {unit}: {}", String::from_utf8_lossy(&got.err).trim().chars().take(200).collect::<String>()),
        Err(e) => format!("REFUSED: starting {unit}: {e}"),
    }
}

/// Validate a full git ref (`refs/...`) per `git-check-ref-format(1)` without rejecting legal nested branch
/// components (e.g. `refs/remotes/origin/release/-v1`, `refs/remotes/origin/foo./bar`).
fn valid_full_ref(reference: &str) -> bool {
    if !reference.starts_with("refs/")
        || reference.ends_with('/')
        || reference.ends_with('.')
        || reference.contains("..")
        || reference.contains("@{")
        || reference.bytes().any(|b| b <= 0x20 || b == 0x7f || b"~^:?*[\\".contains(&b))
    {
        return false;
    }
    let parts: Vec<&str> = reference.split('/').collect();
    if parts.len() < 3 || parts[1].starts_with('-') || parts.iter().any(|p| p.is_empty() || p.starts_with('.') || p.ends_with(".lock")) {
        return false;
    }
    match parts[1] {
        "remotes" => parts.len() >= 4 && !parts[2].starts_with('-') && !parts[3].starts_with('-'),
        "heads" => !parts[2].starts_with('-'),
        _ => true,
    }
}

/// gen3 scripts/keeper_lag.py `fetch`: bring a `refs/remotes/<remote>/<branch>` ref up to date, with no repo upkeep.
pub fn git_fetch(repo: &Path, trunk_ref: &str, timeout_s: u64) -> Result<(), String> {
    if !valid_full_ref(trunk_ref) {
        return Err(format!("invalid trunk_ref: {trunk_ref:?}"));
    }
    let Some(rest) = trunk_ref.strip_prefix("refs/remotes/") else {
        return Ok(());
    };
    let Some((remote, branch)) = rest.split_once('/') else {
        return Err(format!("invalid trunk_ref: {trunk_ref:?}"));
    };
    let spec = format!("+refs/heads/{branch}:{trunk_ref}");
    let args = ["-c", "maintenance.auto=false", "-c", "gc.auto=0", "fetch", "--quiet", "--end-of-options", remote, &spec];
    let r = crate::land::git::run(repo, &args, Duration::from_secs(timeout_s.max(1)), &[]);
    if r.ok() { Ok(()) } else { Err(format!("git fetch: {}", r.said(200))) }
}

#[cfg(test)]
mod security_tests {
    use super::{git_fetch, resolve, Binds, Conf};
    use std::path::Path;
    use std::process::Command;
    use std::sync::Arc;

    fn run_git(args: &[&str]) -> String {
        let out = Command::new("git")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    #[test]
    fn git_fetch_refuses_leading_dash_remote_upload_pack_rce() {
        let dir = std::env::temp_dir().join(format!("fleetd-gates-watch-optinj-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let repo = dir.join("repo");
        let marker = repo.join("pwned-watch");
        assert!(Command::new("git").args(["init", "-q"]).arg(&repo).status().unwrap().success());
        let evil_ref = "refs/remotes/--upload-pack=touch pwned-watch; false/main";
        let res = git_fetch(&repo, evil_ref, 10);
        let pwned = marker.exists();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!pwned, "watch::git_fetch executed attacker --upload-pack payload!");
        assert!(res.is_err(), "expected Err on leading-dash remote in trunk_ref");
    }

    #[test]
    fn resolve_validates_trunk_ref_before_reflog_path() {
        let dir = std::env::temp_dir().join(format!("fleetd-gates-watch-reflog-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let repo = dir.join("repo");
        run_git(&["init", "-q", repo.to_str().unwrap()]);
        let binds = Binds {
            tell: Arc::new(|_, _, _| Ok(())),
            push: Arc::new(|_| false),
            wake: Arc::new(|_, _| String::new()),
            fetch: Arc::new(|_, _, _| Ok(())),
            meter: None,
            proof_jobs: None,
            fleet_home: dir.join("fleet"),
            fab_home: dir.join("fab"),
            release_root: None,
        };
        let bad_refs = [
            "/etc/passwd",
            "../../../etc/passwd",
            "refs/remotes/origin/../../../etc/passwd",
            "refs/heads/../etc/passwd",
            "refs/remotes/origin/a/./b",
            "refs/remotes/origin/.hidden",
            "refs/remotes/origin/main.lock",
            "refs/remotes/origin/main.",
            "refs/remotes/origin/a:b",
            "refs/remotes/origin/a@{0}",
            "refs/remotes/origin/a\\b",
            "refs/remotes/--upload-pack=x/main",
            "refs/remotes/origin/-main",
            "refs/heads/-main",
            "refs/heads/a//b",
            "main",
        ];
        for bad in bad_refs {
            let mut conf = Conf::read(&|_| None);
            conf.measured = Some(repo.to_string_lossy().into_owned());
            conf.trunk_ref = bad.to_owned();
            let got = resolve(&conf, &binds);
            assert!(got.is_err(), "resolve must reject invalid trunk_ref {bad:?}, got {got:?}");
        }
        for good in ["refs/remotes/origin/main", "refs/remotes/origin/release/-v1", "refs/remotes/origin/foo./bar", "refs/heads/release/-v1"] {
            let mut conf = Conf::read(&|_| None);
            conf.measured = Some(repo.to_string_lossy().into_owned());
            conf.trunk_ref = good.to_owned();
            let w = resolve(&conf, &binds).unwrap_or_else(|e| panic!("resolve must accept valid ref {good:?}: {e}"));
            assert_eq!(w.reflog, repo.join(".git/logs").join(Path::new(good)));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn git_fetch_validates_full_nested_refs_without_rejecting_legal_branch_components() {
        let dir = std::env::temp_dir().join(format!("fleetd-gates-watch-nested-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let upstream = dir.join("upstream");
        let repo = dir.join("repo");
        run_git(&["init", "-q", "-b", "main", upstream.to_str().unwrap()]);
        run_git(&["-C", upstream.to_str().unwrap(), "config", "user.name", "t"]);
        run_git(&["-C", upstream.to_str().unwrap(), "config", "user.email", "t@e"]);
        std::fs::write(upstream.join("a"), "1\n").unwrap();
        run_git(&["-C", upstream.to_str().unwrap(), "add", "a"]);
        run_git(&["-C", upstream.to_str().unwrap(), "commit", "-qm", "init"]);
        run_git(&["-C", upstream.to_str().unwrap(), "checkout", "-qb", "release/-v1"]);
        std::fs::write(upstream.join("b"), "2\n").unwrap();
        run_git(&["-C", upstream.to_str().unwrap(), "add", "b"]);
        run_git(&["-C", upstream.to_str().unwrap(), "commit", "-qm", "rel"]);
        let want_rel = run_git(&["-C", upstream.to_str().unwrap(), "rev-parse", "HEAD"]);
        run_git(&["-C", upstream.to_str().unwrap(), "checkout", "-qb", "foo./bar"]);
        let want_dot = run_git(&["-C", upstream.to_str().unwrap(), "rev-parse", "HEAD"]);
        run_git(&["clone", "-q", "--single-branch", "--branch", "main", upstream.to_str().unwrap(), repo.to_str().unwrap()]);

        git_fetch(&repo, "refs/remotes/origin/release/-v1", 10)
            .expect("git_fetch must accept legal nested branch component release/-v1");
        assert_eq!(run_git(&["-C", repo.to_str().unwrap(), "rev-parse", "refs/remotes/origin/release/-v1"]), want_rel);
        git_fetch(&repo, "refs/remotes/origin/foo./bar", 10)
            .expect("git_fetch must accept legal nested branch component foo./bar");
        assert_eq!(run_git(&["-C", repo.to_str().unwrap(), "rev-parse", "refs/remotes/origin/foo./bar"]), want_dot);
        assert!(git_fetch(&repo, "refs/heads/main", 10).is_ok(), "valid local ref is a no-op");

        for bad in [
            "refs/remotes/origin/a/./b",
            "refs/remotes/origin/.hidden",
            "refs/remotes/origin/main.lock",
            "refs/remotes/origin/main.",
            "refs/remotes/origin/main:refs/heads/pwned",
            "refs/remotes/origin/a@{0}",
            "refs/remotes/origin/-main",
            "refs/heads/../etc/passwd",
            "/etc/passwd",
        ] {
            let got = git_fetch(&repo, bad, 10);
            assert!(got.is_err(), "git_fetch must reject invalid ref {bad:?}, got {got:?}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
