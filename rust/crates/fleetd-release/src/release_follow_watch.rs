//! What the watch judges, each a setting (`release.follow.watch_*`):
//! - the front crashed: its unit's NRestarts rose since the flip (an automatic restart, never an operator's reload);
//! - the front stopped answering: `ops.stats` on the hook socket unanswered on `watch_unanswered_ticks` ticks in a row;
//! - the front as a whole over its core limit: past its own start-up (`watch_warm_s`), over the newest span of samples at
//!   least `watch_sustain_s` long, more cores than `watch_cores_ceiling`, whatever its calls;
//! - its look loop stands: past its start-up, the board that loop writes every 30 s is older than `watch_board_age_s` on two
//!   readings in a row ([`board`]). Such a front answers every call and does none of the work its clock starts;
//! - it refuses one of our own services that the versions before it served ([`crate::release_follow_callers`]);
//! - its hooks unanswered, its latency, its refusals, and its units' crashes and cores (the judges below).
//!
//! What a call costs takes no release back. A cost is compared with the version before, kind by kind, and the kind
//! that grew is named to the land lead ([`CostByKind`]).
//!
//! The next ordinary version waits for [`holds`], not for the window's end; a version it replaces then has stood.

use crate::canary::{evaluate_canary_window, CanaryDecision, CanarySettings, ReleaseHealth};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The watch's settings (catalog keys `release.follow.watch_*` and `release.follow.notice_room`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WatchSettings {
    /// Seconds after a green flip the watch stays armed; 0 arms none.
    pub window_s: u64,
    /// Seconds without a watch that ran whole after which the next one does, before an ordinary version follows; 0 never.
    #[serde(default)]
    pub whole_every_s: u64,
    /// The revert arm: off, a breach is said and posted, never reverted.
    pub revert: bool,
    /// Cores more than the version before past which the front's work beside its calls is named; 0 names none.
    pub cores_max: f64,
    pub sustain_s: u64,
    pub warm_s: u64,
    /// The front's own cores, and what its calls cost by kind.
    #[serde(default)]
    pub cost: CostBars,
    /// The least pre-flip span (s) the baseline cores and call rate are read over.
    pub baseline_s: u64,
    /// Consecutive watch ticks with ops.stats unanswered that breach; 0 never.
    pub unanswered_ticks: u32,
    /// The board the front's look loop writes (`<global>/.state/sensor-board.json`); None reads none: the estate looks at nothing.
    #[serde(default)]
    pub look_board: Option<PathBuf>,
    /// The age (s) past which that board says the loop stands (`release.follow.watch_board_age_s`); 0 judges none.
    #[serde(default)]
    pub board_age_s: u64,
    /// Its age (s) at which the land lead is told, with a watch open or not (`release.follow.board_page_s`); 0 tells nobody.
    #[serde(default)]
    pub board_page_s: u64,
    /// The recorder's table of callers ([`crate::release_follow_callers`]); None asks nobody.
    #[serde(default)]
    pub callers: Option<PathBuf>,
    #[serde(default)]
    pub unit_cores_max: f64,
    /// The least span (s) of one release unit's samples its cores are read over; a shorter over-limit span keeps the watch open.
    #[serde(default)]
    pub unit_sustain_s: u64,
    /// A release unit's own start-up (s of its uptime) the per-unit bar does not sample.
    #[serde(default)]
    pub unit_warm_s: u64,
    /// Automatic restarts of a release unit running the watched release that breach; 0 judges none.
    #[serde(default)]
    pub unit_crashes: u32,
    #[serde(default)]
    pub answer_samples: u32,
    /// The least span (s) of one front-answer sample; no two samples share a call.
    #[serde(default)]
    pub answer_sample_s: u64,
    /// The least calls one front-answer sample holds.
    #[serde(default)]
    pub answer_min_calls: u64,
    /// The handback limit: this multiple of the pre-flip share, or the pre-flip share plus answer_points (%, whichever larger).
    #[serde(default)]
    pub answer_x: f64,
    #[serde(default)]
    pub answer_points: f64,
    /// The unanswered-rate limit: the least unanswered calls a minute a sample may carry (raised by answer_x x the pre-flip rate).
    #[serde(default)]
    pub answer_unanswered_per_min: f64,
    /// The front's page latency and refused calls (the old release canary's bars); absent judges neither.
    #[serde(default = "HealthBars::off")]
    pub health: HealthBars,
    pub notice_room: String,
    /// The service unit this tick runs in (its own cgroup, [`self_unit`]). A timer's process is no seat: the fleet client
    /// signs its post with this unit's enrolled key and no other (unitkey.go), and refuses it keyless when none is enrolled.
    #[serde(default)]
    pub own_unit: Option<String>,
    /// The trusted unit map (`<global>/unit-identities.json`, the record `fleet unit enrol` writes); None binds none.
    #[serde(default)]
    pub unit_map: Option<PathBuf>,
}

/// The release canary's latency and error bars (`release.follow.health_*`). The bars ship at the canary's own values and
/// the settle at the front's own start-up. One sample is `answer_sample_s` long and holds `answer_min_calls`, as a
/// front-answer sample is; a limit rises to `answer_x` times the pre-flip reading when that is larger.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HealthBars {
    /// The ops every seat needs: their refusals over the limit put the release back. On any other op they are named to the
    /// land lead with their loudest caller, because one client looping on a refused call is most of a quiet op's calls.
    pub revert_ops: Vec<String>,
    /// Consecutive disjoint samples over a bar that breach; 0 judges neither bar.
    pub samples: u32,
    /// The hooks' p95 answer time (ms) a sample may reach; 0 judges no latency.
    pub p95_ms: f64,
    /// The refused share (0..1) of one op's calls; 0 judges no refusals.
    pub error_rate: f64,
    /// The front's own start-up (s of its uptime) no sample starts in.
    pub settle_s: u64,
    /// Hub load5 a core at which a sample is the hub's and not the release's: it neither breaches nor clears.
    pub load_max: f64,
}

impl HealthBars {
    /// A front fills and warms for up to 391 s after every start, a reload inside the watch included (`watch_warm_s`).
    pub const DEFAULT_SETTLE_S: u64 = 420;
    pub const DEFAULT_REVERT_OPS: [&str; 2] = ["hook", "cli.run"];
    pub fn off() -> Self { Self { samples: 0, ..Self::default() } }
}

impl Default for HealthBars {
    fn default() -> Self {
        Self { revert_ops: Self::DEFAULT_REVERT_OPS.map(str::to_owned).to_vec(), samples: CanarySettings::DEFAULT_REQUIRED_CONSECUTIVE_SAMPLES as u32, p95_ms: CanarySettings::DEFAULT_MAX_P95_LATENCY_MS,
            error_rate: CanarySettings::DEFAULT_MAX_ERROR_RATE, settle_s: Self::DEFAULT_SETTLE_S,
            load_max: CanarySettings::DEFAULT_CONFOUND_HOST_LOAD_THRESHOLD }
    }
}

/// The front's own cores bars (`watch_cores_ceiling`, `watch_call_cost_x`, `watch_cost_min_calls`,
/// `watch_cost_min_cores`). The default judges and names nothing.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct CostBars {
    /// The front's whole cores past which it breaches whatever its calls; 0 sets no ceiling.
    pub ceiling: f64,
    /// A kind of call that costs over this multiple of what it cost in the version before is named; 0 names none.
    pub x: f64,
    /// The least calls of a kind, in both versions, it is compared over ([`CostBars::MIN_CALLS`]).
    pub min_calls: u64,
    /// The least cores more a kind must take to be named.
    pub min_cores: f64,
}

impl CostBars {
    pub const MIN_CALLS: u64 = 20;
}

impl WatchSettings {
    /// No watch: the shape a test or a channel that arms none builds.
    pub fn off() -> Self {
        Self { window_s: 0, whole_every_s: 0, revert: false, cores_max: 0.0, sustain_s: 300, warm_s: 420, cost: CostBars::default(), baseline_s: 60, unanswered_ticks: 0,
            look_board: None, board_age_s: 0, board_page_s: 0, callers: None, unit_cores_max: 0.0, unit_sustain_s: 300, unit_warm_s: 420, unit_crashes: 0, answer_samples: 0, answer_sample_s: 60, answer_min_calls: 100,
            answer_x: 2.0, answer_points: 5.0, answer_unanswered_per_min: 3.0, health: HealthBars::off(), notice_room: "release".to_owned(),
            own_unit: None, unit_map: None }
    }
}

/// One reading of the serving front: its main pid and restart count (systemd), its unit's cgroup CPU (systemd
/// CPUUsageNSec), and its own uptime and call count (`ops.stats` on the hook socket). A field that did not read is None.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Sample {
    pub pid: u32,
    pub restarts: u64,
    pub cpu_ns: Option<u64>,
    pub up_s: Option<u64>,
    pub calls: Option<u64>,
    /// The front's own hook answers since its start (its `ops.stats` front_answers): what a release that leaves hooks
    /// unanswered is judged by, whatever the hub load.
    #[serde(default)]
    pub answers: Option<Answers>,
    /// What the front's calls came to since its start ([`health_fields`]).
    #[serde(default)]
    pub health: Option<HealthCounts>,
    /// Its calls by kind since its start ([`kinds_fields`]); empty when unread.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub kinds: Kinds,
    /// When its look loop last wrote the board ([`board_at`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub board_at: Option<u64>,
}

/// The front's calls since its start: each op's answered-or-left and refused counts, and how long its hooks took to answer
/// (entry i counts the answers of i significant bits of microseconds, the front meter's own buckets; empty when it
/// publishes none).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HealthCounts {
    /// op -> [not refused, refused]
    pub ops: BTreeMap<String, [u64; 2]>,
    /// op -> caller -> its refused calls
    pub refused_by: BTreeMap<String, BTreeMap<String, u64>>,
    pub hook_wall: Vec<u64>,
}

/// What a counter grew by between two readings of one process; None when a count went back.
fn grown(before: &[u64], after: &[u64]) -> Option<Vec<u64>> {
    after.iter().enumerate().map(|(i, n)| n.checked_sub(before.get(i).copied().unwrap_or(0))).collect()
}

/// The least the hooks' p95 can have been (ms, [`least_ms`]).
fn p95_ms(wall: &[u64]) -> Option<f64> { least_ms(wall, P95) }

/// The least that share of the answers can have reached (ms): the lower edge of the bucket holding it. A bucket spans a
/// factor of two, and a release is not reverted on the half of it that was never measured.
fn least_ms(wall: &[u64], share: f64) -> Option<f64> {
    let rank = (wall.iter().sum::<u64>() as f64 * share).ceil() as u64;
    let mut seen = 0;
    wall.iter().position(|n| { seen += n; rank > 0 && seen >= rank })
        .map(|bits| if bits == 0 { 0.0 } else { 2f64.powi(bits as i32 - 1) / 1000.0 })
}

/// The refused share of one op's [not refused, refused] calls, when they are at least `least`.
fn refused_share(calls: &[u64], least: u64) -> Option<f64> {
    let (all, refused) = (calls.iter().sum::<u64>(), calls.get(1)?);
    (all > 0 && all >= least).then(|| *refused as f64 / all as f64)
}

const P95: f64 = 0.95;
const P99: f64 = 0.99;
/// The p99 a sample may reach (ms), the hub board's own bar for it. The three versions after that one read 131 to 262.
const P99_MS: f64 = 1000.0;

/// The front's own answers since its start: hooks answered whole, handed to another front, and left unanswered.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Answers {
    pub answered: u64,
    pub handed_back: u64,
    pub unanswered: u64,
}

/// The pre-flip front's cores and calls/s over at least `watch_baseline_s`; a rate that did not read is None.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Baseline {
    pub cores: Option<f64>,
    pub calls_per_s: Option<f64>,
    pub span_s: u64,
    /// The pre-flip front's handback share of its hook calls (0..1), when both reads carried answers.
    #[serde(default)]
    pub handback_share: Option<f64>,
    /// The pre-flip front's unanswered calls a minute, when both reads carried answers.
    #[serde(default)]
    pub unanswered_per_min: Option<f64>,
    /// The pre-flip front's hook p95 (ms, [`p95_ms`]), when both reads carried it.
    #[serde(default)]
    pub p95_ms: Option<f64>,
    /// Its p99, as it is read.
    #[serde(default)]
    pub p99_ms: Option<f64>,
    /// The pre-flip front's calls by op ([`HealthCounts::ops`]) over the span, and over its whole life: an op too rare to
    /// have a share in the span has one there.
    #[serde(default)]
    pub ops: BTreeMap<String, [u64; 2]>,
    #[serde(default)]
    pub ops_life: BTreeMap<String, [u64; 2]>,
}

/// The rates between two readings of one front process; None when it is not the same process or a field is unread.
pub fn baseline(a: &Sample, b: &Sample) -> Option<Baseline> {
    let span = b.up_s?.checked_sub(a.up_s?).filter(|s| *s > 0 && a.pid == b.pid)?;
    let per = |x: Option<u64>, y: Option<u64>| Some(y?.checked_sub(x?)? as f64 / span as f64);
    let (handback_share, unanswered_per_min) = match (a.answers, b.answers) {
        (Some(x), Some(y)) if y.handed_back >= x.handed_back && y.answered >= x.answered => {
            let calls = (y.answered - x.answered) + (y.handed_back - x.handed_back);
            let share = (calls > 0).then(|| (y.handed_back - x.handed_back) as f64 / calls as f64);
            let rate = (y.unanswered >= x.unanswered).then(|| (y.unanswered - x.unanswered) as f64 * 60.0 / span as f64);
            (share, rate)
        }
        _ => (None, None),
    };
    let health = a.health.as_ref().zip(b.health.as_ref());
    let ops = health.map(|(x, y)| y.ops.iter().filter_map(|(op, n)| {
        let got = grown(x.ops.get(op).map_or(&[][..], |b| &b[..]), n)?;
        Some((op.clone(), [got[0], got[1]]))
    }).collect()).unwrap_or_default();
    let wall = health.and_then(|(x, y)| grown(&x.hook_wall, &y.hook_wall)).unwrap_or_default();
    Some(Baseline { p95_ms: p95_ms(&wall), p99_ms: least_ms(&wall, P99),
        ops, ops_life: health.map(|(_, y)| y.ops.clone()).unwrap_or_default(),
        cores: per(a.cpu_ns, b.cpu_ns).map(|ns| ns / 1e9), calls_per_s: per(a.calls, b.calls), span_s: span,
        handback_share, unanswered_per_min })
}

/// One post-warm sample of the watched front: (its uptime, unit CPU ns, calls or None).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Point {
    pub up_s: u64,
    pub cpu_ns: u64,
    pub calls: Option<u64>,
}

/// How long a passed release's pre-flip reading stays the measure (s).
pub const READING_KEPT_S: u64 = 86_400;

/// What the front's calls came to, by kind: [calls, CPU us].
pub type Kinds = BTreeMap<String, [u64; 2]>;

/// The kind of what the front's own threads burned beside its calls, counted in seconds, not in calls. Each thread its
/// `ops.stats` folds by name (`duty_io`) is a kind of its own under it, so the one that grew is named.
const BESIDE: &str = "work beside the calls";
/// The kind of what its unit burned past its own threads: the commands it ran, for its clocks and for whoever
/// asked. A push runs the pushing project's own hooks there.
const COMMANDS: &str = "commands the front ran";

fn by_the_second(kind: &str) -> bool { kind == COMMANDS || kind.starts_with(BESIDE) }

/// One version's calls by kind past its front's start-up, over every process that ran it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct VersionCost {
    pub sha: String,
    pub span_s: u64,
    pub kinds: Kinds,
    /// Baseline counts for kinds whose own calls in this version fell under `min_calls`, gathered from the version
    /// before ([`CostByKind::gather`]). Kept apart from `kinds` so a rollback swap leaves `now` with its own counts.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub gathered: Kinds,
    /// The kinds of this version already named, so a kind stands for one line a version ([`CostByKind::compare`]).
    pub judged: Vec<String>,
    /// The one flag of the records written before `judged` stood in its place: it stands for every kind of the version
    /// then running, so a kind named by an older release is not named a second time.
    #[serde(default)]
    pub compared: bool,
    pid: u32,
    up_s: u64,
    mark: Kinds,
}

impl VersionCost {
    /// What this version holds for `kind` when it stands as `before`: its gathered total when its own calls fell
    /// under `min_calls`, else its own counts.
    fn baseline(&self, kind: &str) -> Option<[u64; 2]> {
        self.gathered.get(kind).or_else(|| self.kinds.get(kind)).copied()
    }
}

/// Whether a version was read over at least half of `watch_sustain_s`.
fn whole(v: &VersionCost, s: &WatchSettings) -> bool { v.span_s * 2 >= s.sustain_s }

/// A version whose calls cost more than the ones of the version before it.
#[derive(Debug, Clone, PartialEq)]
pub struct Dearer {
    pub sha: String,
    pub before: String,
    pub kinds: Vec<String>,
    pub grew: String,
}

/// The serving version's calls by kind beside those of the one before it (`<estate>/follow-state.json` `kinds`). It is no part of
/// the watch, so a version that is replaced early is compared too.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CostByKind {
    pub before: VersionCost,
    pub now: VersionCost,
}

impl CostByKind {
    /// Take one tick's reading of the front `sha` runs. -> what grew: each kind the first time both versions hold its floor,
    /// at any tick past `watch_sustain_s`, or when the next version comes.
    pub fn read(&mut self, sha: &str, r: &Sample, s: &WatchSettings) -> Option<Dearer> {
        let mut said = None;
        if self.now.sha != sha {
            said = self.compare(s);
            // A version that goes back finds its own counts; one that never ran past its start-up is no measure of the next.
            if self.before.sha == sha {
                std::mem::swap(&mut self.before, &mut self.now);
                self.now.gathered.clear();
            } else {
                let mut ended = std::mem::replace(&mut self.now, VersionCost { sha: sha.to_owned(), ..VersionCost::default() });
                if ended.span_s > 0 && (self.before.span_s == 0 || whole(&ended, s)) {
                    self.gather(&mut ended, s);
                    self.before = ended;
                }
            }
        }
        let v = &mut self.now;
        let Some(up_s) = r.up_s.filter(|up| *up >= s.warm_s && !r.kinds.is_empty()) else { v.mark.clear(); return said };
        if v.pid == r.pid && up_s > v.up_s && !v.mark.is_empty() {
            for (kind, n) in &r.kinds {
                let Some(got) = grown(v.mark.get(kind).map_or(&[][..], |m| &m[..]), n) else { continue };
                let sum = v.kinds.entry(kind.clone()).or_default();
                (sum[0], sum[1]) = (sum[0] + got[0], sum[1] + got[1]);
            }
            v.span_s += up_s - v.up_s;
        }
        (v.pid, v.up_s, v.mark) = (r.pid, up_s, r.kinds.clone());
        if v.span_s >= s.sustain_s { said = said.or_else(|| self.compare(s)); }
        said
    }

    /// The kinds that cost over `watch_call_cost_x` times what they cost in the version before, and took more cores for
    /// it than `watch_cost_min_cores` (`watch_cores_max` for a kind counted by the second), the largest first. A kind
    /// that was judged clean is judged again on a later tick, for a call that grows dearer as its version runs.
    fn compare(&mut self, s: &WatchSettings) -> Option<Dearer> {
        let (was, is) = (&self.before, &self.now);
        if s.cost.x <= 0.0 || (is.compared && is.judged.is_empty()) || was.span_s == 0 || is.span_s == 0 { return None; }
        let mut grew: Vec<(f64, String)> = Vec::new();
        let mut named: Vec<String> = Vec::new();
        for (kind, now) in &is.kinds {
            let second = by_the_second(kind);
            let before = if second { was.kinds.get(kind).copied() } else { was.baseline(kind) };
            let (least, room, each_of) = if second { (1, s.cores_max, "a second") } else { (s.cost.min_calls.max(1), s.cost.min_cores, "a call") };
            // A kind the two sides have not both answered enough of is no measure yet: it is judged on a later tick, or
            // when the next version comes and has gathered what one version could not hold ([`CostByKind::gather`]).
            let Some(before) = before else { continue };
            let each = |n: &[u64; 2]| n[1] as f64 / 1e6 / n[0] as f64;
            if room <= 0.0 || is.judged.iter().any(|j| j == kind) || now[0].min(before[0]) < least || second && !(whole(was, s) && whole(is, s)) { continue; }
            let (a, b) = (each(&before), each(now));
            let cores = (b - a) * now[0] as f64 / is.span_s as f64;
            let over = if second { format!(", read over {} s and {} s", was.span_s, is.span_s) } else { String::new() };
            if b > a * s.cost.x && cores >= room {
                grew.push((cores, format!("{kind} {a:.4} -> {b:.4} core seconds {each_of} ({cores:.2} cores more{over})")));
                named.push(kind.clone());
            }
        }
        grew.sort_by(|a, b| b.0.total_cmp(&a.0));
        let said = grew.into_iter().map(|(_, l)| l).reduce(|a, b| format!("{a}, {b}"))
            .map(|grew| Dearer { sha: is.sha.clone(), before: was.sha.clone(), kinds: named.clone(), grew });
        self.now.judged.extend(named);
        said
    }

    /// A kind of call too thin to be judged in one version (fewer than `watch_cost_min_calls`, including 0, and not one
    /// counted by the second) keeps the counts of the version before added to its own in `gathered`, so such a call
    /// gathers over versions and is judged when it has held its floor while `kinds` stays strictly this version's own.
    fn gather(&mut self, ended: &mut VersionCost, s: &WatchSettings) {
        ended.gathered.clear();
        if self.before.span_s == 0 { return; }
        let least = s.cost.min_calls.max(1);
        for kind in self.before.kinds.keys().chain(self.before.gathered.keys()) {
            if by_the_second(kind) || ended.gathered.contains_key(kind) { continue; }
            let own = ended.kinds.get(kind).copied().unwrap_or([0, 0]);
            if own[0] >= least { continue; }
            let Some(before) = self.before.baseline(kind) else { continue };
            ended.gathered.insert(kind.clone(), [own[0].saturating_add(before[0]), own[1].saturating_add(before[1])]);
        }
    }

    /// Where the cores of `sha` went, the five dearest kinds first; None before it has run past its start-up.
    pub fn dearest(&self, sha: &str) -> Option<String> {
        let v = Some(&self.now).filter(|v| v.sha == sha && v.span_s > 0)?;
        let mut all: Vec<(&String, u64)> = v.kinds.iter().map(|(kind, n)| (kind, n[1])).collect();
        all.sort_by_key(|(_, us)| std::cmp::Reverse(*us));
        all.into_iter().take(5).map(|(kind, us)| format!("{kind} {:.2}", us as f64 / 1e6 / v.span_s as f64)).reduce(|a, b| format!("{a}, {b}"))
    }
}

/// An armed watch (`<estate>/follow-state.json` `watch`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Watch {
    pub sha: String,
    pub previous: String,
    pub armed_at: u64,
    /// The switch itself: the trial runs between it and `armed_at`, and release.follow.min_interval_s and the front's
    /// start-up count from here. 0 in a watch written before this field: `armed_at` stands in.
    #[serde(default)]
    pub flipped_at: u64,
    pub pid: u32,
    pub restarts: u64,
    #[serde(default)]
    pub baseline: Option<Baseline>,
    #[serde(default)]
    pub points: Vec<Point>,
    #[serde(default)]
    pub unanswered: u32,
    #[serde(default)]
    pub units: Vec<String>,
    #[serde(default)]
    pub unit_floor: BTreeMap<String, Option<f64>>,
    /// Whether the arm's pre-flip unit read succeeded: false means every unit's floor is UNKNOWN and never reverts.
    #[serde(default)]
    pub unit_floor_known: bool,
    #[serde(default)]
    pub unit_points: BTreeMap<String, Vec<Point>>,
    /// Each named unit's automatic restarts at the arm (systemd NRestarts), then as first read on this release.
    #[serde(default)]
    pub unit_restarts: BTreeMap<String, UnitRestarts>,
    /// The front-answer judge's mark: the answers reading, uptime and pid its next sample is differenced from.
    #[serde(default)]
    pub answer_mark: Option<Answers>,
    #[serde(default)]
    pub answer_mark_up: Option<u64>,
    #[serde(default)]
    pub answer_mark_pid: u32,
    #[serde(default)]
    pub answer_streak: u32,
    /// The latency and error judge's mark and its newest samples.
    #[serde(default)]
    pub health: HealthWatch,
    /// What this tick read over its limit on a span too short to breach, or could not read: the next version waits ([`holds`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub over: Option<String>,
    /// When a reading first found the front's look board too old; None once it is fresh ([`board`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub board_since: Option<u64>,
}

/// The latency and error judge's memory between ticks: one track for the hooks' answer times and one for each op.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct HealthWatch {
    /// The front process the tracks count, and its newest uptime: another process starts them again.
    pub pid: u32,
    pub up_s: u64,
    pub latency: HealthTrack,
    /// The p99 of the same samples.
    pub slowest: HealthTrack,
    pub ops: BTreeMap<String, HealthTrack>,
    /// Whether any sample of this watch was judged, not held or left without a limit; the closing line says when none was.
    pub latency_judged: bool,
    pub errors_judged: bool,
    /// The ops outside `revert_ops` whose refusals broke their limit in this watch, each named to the land lead once.
    pub named: BTreeMap<String, NamedOp>,
}

/// An op's refusals over their limit, told and not reverted: what the first one read, and whether its page is written (once a watch).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct NamedOp {
    pub said: String,
    pub paged: bool,
}

/// One counter's mark, which its next sample is differenced from, and its newest samples, oldest first, at most as many
/// as a breach needs. Each op keeps its own, so a rare op's sample runs until it holds enough calls.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct HealthTrack {
    pub at: u64,
    pub counts: Vec<u64>,
    /// An op's refused calls by caller at the mark.
    pub refused_by: BTreeMap<String, u64>,
    pub samples: Vec<ReleaseHealth>,
    /// Whether the newest judged sample was over its limit.
    pub over: bool,
}

impl HealthTrack {
    /// The sample that ends now and when it began, once it is long and full enough; the mark moves only with a sample.
    fn sample(&mut self, counts: &[u64], now: u64, s: &WatchSettings) -> Option<(Vec<u64>, u64)> {
        let got = if self.at > 0 && now >= self.at { grown(&self.counts, counts) } else { None };
        let Some(got) = got else {
            *self = Self { at: now, counts: counts.to_vec(), ..Self::default() };
            return None;
        };
        if now - self.at < s.answer_sample_s || got.iter().sum::<u64>() < s.answer_min_calls { return None; }
        self.counts = counts.to_vec();
        Some((got, std::mem::replace(&mut self.at, now)))
    }
}

/// How a release's post-flip watch ended: `Passed` is the watch's own verdict at the end of its window; `Breached`
/// reverted it or said its breach; `Cut` is a watch that closed without a verdict (a later flip inside it, a hand mint, a
/// zero window); `Stood` was replaced before its window ended with nothing left to hold the next version ([`holds`]): main waits no
/// longer for it, and it is no green window; `NotJudged` ran its whole window and judged neither latency nor errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WatchOutcome {
    Passed,
    Breached,
    Cut,
    Stood,
    NotJudged,
}

impl WatchOutcome {
    /// Whether main's wait for a release ended with this one.
    pub fn stood(self) -> bool { matches!(self, Self::Passed | Self::Stood) }
}

/// One ended watch (`<estate>/follow-state.json` `watch_ends`, oldest first): the release, when its watch was armed and
/// ended, and how. A later flip keeps it, so the proofs pass reads which releases were live for a whole green window.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "StoredEnd", into = "StoredEnd")]
pub struct WatchEnd {
    pub sha: String,
    pub armed_at: u64,
    pub ended_at: u64,
    pub outcome: WatchOutcome,
}

/// [`WatchEnd`] as it is written. A release from before `NotJudged` or `Stood` refuses the whole record at an outcome it does not
/// know, and a follower put back to one would then never tick again: it reads `cut`, which is no green window to it either.
#[derive(Clone, Serialize, Deserialize)]
struct StoredEnd {
    sha: String,
    armed_at: u64,
    ended_at: u64,
    outcome: WatchOutcome,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    not_judged: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    stood: bool,
}

impl From<StoredEnd> for WatchEnd {
    fn from(e: StoredEnd) -> Self {
        let outcome = if e.not_judged && e.outcome != WatchOutcome::Breached { WatchOutcome::NotJudged } else if e.stood && e.outcome == WatchOutcome::Cut { WatchOutcome::Stood } else { e.outcome };
        Self { sha: e.sha, armed_at: e.armed_at, ended_at: e.ended_at, outcome }
    }
}

impl From<WatchEnd> for StoredEnd {
    fn from(e: WatchEnd) -> Self {
        let (not_judged, stood) = (e.outcome == WatchOutcome::NotJudged, e.outcome == WatchOutcome::Stood);
        Self { sha: e.sha, armed_at: e.armed_at, ended_at: e.ended_at, outcome: if not_judged || stood { WatchOutcome::Cut } else { e.outcome }, not_judged, stood }
    }
}

/// Ended watches the record keeps: what may go out is one of these releases (`source`), the newest that lacks nothing. At a
/// release every 18 minutes these are 19 hours, so that one proven the evening before is still there for the day's pass.
pub const WATCH_ENDS_KEPT: usize = 64;

/// Append how `w` ended to `ends`, keeping the newest [`WATCH_ENDS_KEPT`].
pub fn record_end(ends: &mut Vec<WatchEnd>, w: &Watch, ended_at: u64, outcome: WatchOutcome) {
    ends.push(WatchEnd { sha: w.sha.clone(), armed_at: w.armed_at, ended_at, outcome });
    let over = ends.len().saturating_sub(WATCH_ENDS_KEPT);
    ends.drain(..over);
}

/// The record before `watch_ends` was one `passed_watch` (sha, armed_at), the live release's passed watch, cleared at
/// every flip: read it as a pass that ended no earlier than that flip.
pub fn fold_legacy_pass(ends: &mut Vec<WatchEnd>, legacy: Option<(String, u64)>, last_flip_at: Option<u64>) {
    let Some((sha, armed_at)) = legacy else { return };
    if ends.iter().any(|e| e.sha == sha && e.armed_at == armed_at) { return; }
    let ended_at = armed_at.max(last_flip_at.unwrap_or(0));
    ends.push(WatchEnd { sha, armed_at, ended_at, outcome: WatchOutcome::Passed });
}

/// One reading of a release unit: its cgroup CPU seconds since it last started and how long ago that start was (seconds).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UnitReading {
    pub cpu_s: f64,
    /// 0 while systemd is putting a crashed unit back.
    pub up_s: u64,
    /// systemd's NRestarts: how often it failed and systemd put it back, counted from 0 again at each start by a person or
    /// a flip. None when unread, and for a unit whose restarts are no crash (`crash_restarts`).
    pub restarts: Option<u64>,
    /// The release its ExecStart names (40 hex, or `live`).
    pub release: Option<String>,
}

/// One release unit's automatic restarts the crash judge counts from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnitRestarts {
    pub at: u64,
    /// Read on the watched release, not only at the arm.
    #[serde(default)]
    pub on_release: bool,
    /// It had already failed on the release before, so its failures are not the watched release's.
    #[serde(default)]
    pub failed_before: bool,
}

/// Why a front gave no [`Sample`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoSample {
    /// Its pid or restart count did not read.
    Unread(String),
    /// systemd names no main process: the unit's ActiveState.
    NoProcess(String),
}

impl From<String> for NoSample { fn from(why: String) -> Self { Self::Unread(why) } }
impl From<&str> for NoSample { fn from(why: &str) -> Self { Self::Unread(why.to_owned()) } }
impl std::fmt::Display for NoSample {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self { Self::Unread(why) => f.write_str(why), Self::NoProcess(state) => write!(f, "MainPID 0: no front runs, its unit reads {state:?}") }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// Still armed; the line says what it read.
    Open(String),
    /// The window ran out with no breach.
    Passed(String),
    /// The release made the hub unusable: why.
    Breach(String),
}

/// Judge one reading of the watched front at `now` (the tick's wall clock): the pure core of the watch.
pub fn judge(w: &mut Watch, read: Result<Sample, NoSample>, now: u64, s: &WatchSettings) -> Verdict {
    let (armed_at, closes) = (w.armed_at, now >= w.armed_at.saturating_add(s.window_s));
    w.over = None;
    let end = |line: String, closes: bool| if closes { Verdict::Passed(format!("{line}; {} s since the flip, past watch_s {}", now.saturating_sub(armed_at), s.window_s)) } else { Verdict::Open(line) };
    let r = match read {
        // systemd gave up on it: there is nothing left to wait for.
        Err(NoSample::NoProcess(state)) if state == "failed" && s.unanswered_ticks > 0 => return Verdict::Breach("the front is gone: systemd runs no process for it and its unit reads failed".to_owned()),
        // A restart by hand passes through here too, so only a front that stays stopped breaches. Its ticks are its own, not
        // those of the silent process before it, and the window does not close between them.
        Err(NoSample::NoProcess(state)) if state == "inactive" && s.unanswered_ticks > 0 => {
            if w.pid != 0 { w.pid = 0; w.points.clear(); w.unanswered = 0; }
            w.unanswered += 1;
            let said = format!("the front is stopped, on {} watch tick(s) in a row (release.follow.watch_unanswered_ticks {})", w.unanswered, s.unanswered_ticks);
            return if w.unanswered >= s.unanswered_ticks { Verdict::Breach(said) } else { Verdict::Open(said) };
        }
        // A front whose pid or restart count did not read is UNKNOWN: missing evidence never reverts a release.
        Err(why) => {
            w.unanswered = 0;
            w.over = Some("its unit did not read".to_owned());
            return end(format!("unread, held UNKNOWN: {why}"), closes);
        }
        Ok(r) => r,
    };
    if r.restarts > w.restarts {
        return Verdict::Breach(format!("the front crashed: its unit restarted {} time(s) since the flip (NRestarts {} -> {})", r.restarts - w.restarts, w.restarts, r.restarts));
    }
    let mut said = Vec::new();
    if r.pid != w.pid {
        said.push(format!("main pid {} -> {} with no restart (a reload): its cores samples start again", w.pid, r.pid));
        w.pid = r.pid;
        w.points.clear();
        w.unanswered = 0;
    }
    let Some(up_s) = r.up_s else {
        w.unanswered += 1;
        if s.unanswered_ticks > 0 && w.unanswered >= s.unanswered_ticks {
            return Verdict::Breach(format!("the front left ops.stats unanswered on {} watch ticks in a row (release.follow.watch_unanswered_ticks {})", w.unanswered, s.unanswered_ticks));
        }
        said.push(format!("ops.stats unanswered ({} of release.follow.watch_unanswered_ticks {})", w.unanswered, s.unanswered_ticks));
        return end(said.join("; "), closes);
    };
    w.unanswered = 0;
    let looked = board(w, &r, up_s, now, s);
    if let Err(why) = looked { return Verdict::Breach(why); }
    match cores(w, &r, up_s, s) {
        Cores::Breach(why) => return Verdict::Breach(why),
        Cores::Line(line) => said.push(line),
    }
    said.extend(looked.ok().flatten());
    // One old reading at the window's end is asked again before the window closes.
    end(said.join("; "), closes && w.board_since.is_none())
}

/// The least time (s) between two readings of an old board that take a release back, and how soon the second one is due.
pub const BOARD_AGAIN_S: u64 = 60;

/// When the front's look loop last wrote its board (the document's own `at`); None when it did not read.
pub fn board_at(path: &Path) -> Option<u64> {
    let raw = fleetd_infra::fs::read_regular(path).ok()?;
    let at = serde_json::from_slice::<serde_json::Value>(&raw).ok()?.get("at")?.as_f64()?;
    (at > 0.0).then_some(at as u64)
}

/// The front's look loop, by the age of the board it writes. A front inside its start-up is not judged, and a board
/// that did not read is UNKNOWN: it breaches nothing and the count starts again. -> a note, or the breach.
fn board(w: &mut Watch, r: &Sample, up_s: u64, now: u64, s: &WatchSettings) -> Result<Option<String>, String> {
    let since = w.board_since.take();
    if s.board_age_s == 0 || s.look_board.is_none() || up_s < s.warm_s { return Ok(None); }
    let Some(at) = r.board_at else { return Ok(Some("its look board did not read, UNKNOWN".to_owned())) };
    let age = now.saturating_sub(at);
    if age <= s.board_age_s { return Ok(None); }
    let first = since.unwrap_or(now);
    w.board_since = Some(first);
    let said = format!("the front's look loop stands: its board is {age} s old at uptime {up_s} s (release.follow.watch_board_age_s {})", s.board_age_s);
    if now.saturating_sub(first) >= BOARD_AGAIN_S { Err(format!("{said}, and was too old {} s before", now - first)) } else { Ok(Some(format!("{said}, asked once more"))) }
}

/// What the trial asks before the live link moves. It ends inside the start-up the watch allows, so it asks less: has this front
/// written its board at all? The longest start pass of 189 starts took 166 s. -> why it has not; None also when unread.
pub fn board_never_written(r: &Sample, now: u64, s: &WatchSettings) -> Option<String> {
    let (up_s, at) = (r.up_s?, r.board_at?);
    (s.board_age_s > 0 && up_s > s.board_age_s && at.saturating_add(up_s) < now)
        .then(|| format!("the front's look loop has not written its board once in the {up_s} s since its start (release.follow.watch_board_age_s {})", s.board_age_s))
}

enum Cores { Breach(String), Line(String) }

/// The watched front as a whole against `watch_cores_ceiling`, whatever its calls. What a call costs takes no release back:
/// [`CostByKind`] names it.
fn cores(w: &mut Watch, r: &Sample, up_s: u64, s: &WatchSettings) -> Cores {
    if s.cost.ceiling <= 0.0 { return Cores::Line(format!("up {up_s} s, cores unjudged (watch_cores_ceiling 0)")); }
    let Some(cpu_ns) = r.cpu_ns else { return Cores::Line(format!("up {up_s} s, unit CPU unread, cores held UNKNOWN")) };
    if up_s < s.warm_s { return Cores::Line(format!("up {up_s} s, inside its {} s start-up (release.follow.watch_warm_s)", s.warm_s)); }
    if w.points.last().is_none_or(|p| up_s > p.up_s) { w.points.push(Point { up_s, cpu_ns, calls: r.calls }); }
    // The newest span at least sustain_s long: start at the newest sample at least that old, dropping the older ones.
    let start = w.points.iter().rposition(|p| p.up_s + s.sustain_s <= up_s).unwrap_or(0);
    w.points.drain(..start);
    let (first, span) = (w.points[0], up_s.saturating_sub(w.points[0].up_s));
    if span == 0 { return Cores::Line(format!("up {up_s} s, first cores sample")); }
    let got = cpu_ns.saturating_sub(first.cpu_ns) as f64 / 1e9 / span as f64;
    let rate = first.calls.zip(r.calls).and_then(|(a, b)| b.checked_sub(a)).map_or("unread".to_owned(), |n| format!("{:.1}", n as f64 / span as f64));
    let line = format!("{got:.2} cores over {span} s past its {} s start-up at {rate} calls/s (pre-flip {}, watch_cores_ceiling {})", s.warm_s,
        w.baseline.as_ref().and_then(|b| b.cores).map_or("unread".to_owned(), |f| format!("{f:.2}")), s.cost.ceiling);
    if got <= s.cost.ceiling { return Cores::Line(line); }
    if span < s.sustain_s {
        let line = format!("{line}: over the limit, not yet for watch_sustain_s {}", s.sustain_s);
        w.over = Some(line.clone());
        return Cores::Line(line);
    }
    Cores::Breach(format!("the front burned past watch_cores_ceiling: {line}"))
}

pub fn release_unit_names(unit_dir: &Path, estate_root: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(unit_dir) else { return out; };
    for entry in entries.flatten() {
        let Ok(name) = entry.file_name().into_string() else { continue; };
        if !name.ends_with(".service") { continue; }
        let path = entry.path();
        if !std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_file()) { continue; }
        // fail-open-allow: a unit file that does not read names no release here; missing evidence never reverts one
        let Ok(raw) = std::fs::read(&path) else { continue; };
        let Ok(text) = std::str::from_utf8(&raw) else { continue; };
        if text.lines().any(|l| unit_names_release(l, estate_root)) { out.push(name); }
    }
    out.sort();
    out.dedup();
    out
}

fn unit_names_release(line: &str, estate_root: &Path) -> bool {
    let trimmed = line.trim_start();
    let mut paths: Vec<&str> = Vec::new();
    if let Some(rest) = trimmed.strip_prefix("ExecStart=") {
        if let Some(first) = rest.split_ascii_whitespace().next() { paths.push(first); }
    } else if let Some(rest) = trimmed.strip_prefix("WorkingDirectory=") {
        paths.push(rest.split_ascii_whitespace().next().unwrap_or(""));
    } else {
        return false;
    }
    paths.into_iter().any(|p| {
        let Ok(rest) = Path::new(p).strip_prefix(estate_root) else { return false; };
        let mut comps = rest.components();
        match comps.next().map(|c| c.as_os_str()) {
            Some(c) if c == "live" => true,
            Some(c) if c == "releases" => comps.next().and_then(|c| c.as_os_str().to_str())
                .is_some_and(|sha| sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit())),
            _ => false,
        }
    })
}

/// Each named unit that started at or after the arm (its uptime does not reach back past the flip) is sampled on every
/// tick once past its own `unit_warm_s` start-up; its cores over the newest span of at least `unit_sustain_s` less its
/// pre-flip cores (0 for a unit new in this release) past `unit_cores_max` is a breach -- at any hub load and across any
/// environment change, because a unit's own CPU is the release's whatever else runs. A unit over the limit on a shorter
/// span keeps the watch open. A unit that restarts starts its samples again, and a unit that could not be read is
/// UNKNOWN: it never reverts a release.
///
/// -> (breach reason, note): the reason reverts the release; the note ALWAYS says what the tick sampled (each unit's
/// cores, also when all is well, and `sampled 0 units` marked RED when the bar judged none), with any pending over-limit
/// span or unread/UNKNOWN reading named beside it.
pub fn judge_units(w: &mut Watch, read: Option<&BTreeMap<String, Option<UnitReading>>>, now: u64, s: &WatchSettings) -> (Option<String>, Option<String>) {
    if s.unit_cores_max <= 0.0 { return (None, None); }
    let mut breaches = Vec::new();
    let mut pending = Vec::new();
    let mut floors_unknown = Vec::new();
    let mut unread: Vec<String> = Vec::new();
    let mut sampled = Vec::new();
    let mut inside = Vec::new();
    let empty = BTreeMap::<String, Option<UnitReading>>::new();
    let read = read.map(|r| if w.units.is_empty() { &empty } else { r });
    if let Some(read) = read {
        for unit in &w.units {
            // A unit absent from the read is not active (or never ran): it is not a unit this release started.
            let Some(entry) = read.get(unit) else { continue; };
            // An active unit whose CPU the read could not name is UNKNOWN: never a revert, and said on the tick line.
            let Some(r) = entry else { unread.push(unit.clone()); continue; };
            if r.up_s == 0 { unread.push(unit.clone()); continue; }
            if (now as i128) - (r.up_s as i128) < w.armed_at as i128 { continue; }
            if r.cpu_s < 0.0 { continue; }
            let points = w.unit_points.entry(unit.clone()).or_default();
            // A restart (a lower uptime than the newest sample) starts the samples again.
            if points.last().is_some_and(|p| r.up_s < p.up_s) { points.clear(); }
            if r.up_s >= s.unit_warm_s && points.last().is_none_or(|p| r.up_s > p.up_s) {
                points.push(Point { up_s: r.up_s, cpu_ns: (r.cpu_s * 1e9).round().max(0.0) as u64, calls: None });
            }
            while points.len() > 2 && r.up_s.saturating_sub(points[1].up_s) >= s.unit_sustain_s { points.remove(0); }
            if r.up_s < s.unit_warm_s {
                inside.push(format!("{unit} up {} s, inside its {} s start-up", r.up_s, s.unit_warm_s));
                continue;
            }
            if points.len() < 2 {
                sampled.push(format!("{unit} {:.2} cores (first sample, up {} s)", r.cpu_s / r.up_s as f64, r.up_s));
                continue;
            }
            let Some((got, span)) = span_cores(points) else { continue };
            sampled.push(format!("{unit} {got:.2} cores over {span} s"));
            // The floor: a succeeded arm read gives a rate for a unit that existed then and 0 for a unit new now; a
            // failed arm read or a unit the arm read could not name leaves the floor UNKNOWN: never a revert.
            let Some(floor) = floor_of(&w.unit_floor, w.unit_floor_known, unit) else { floors_unknown.push(unit.clone()); continue; };
            if got - floor <= s.unit_cores_max { continue; }
            let said = format!("{unit} {got:.2} cores over {span} s past its {} s start-up (pre-flip {}, limit {} over it)",
                s.unit_warm_s, if w.unit_floor.contains_key(unit) { format!("{floor:.2}") } else { "none: new".to_owned() }, s.unit_cores_max);
            if span >= s.unit_sustain_s { breaches.push(said); } else { pending.push(said); }
        }
    }
    let mut notes: Vec<String> = Vec::new();
    if !breaches.is_empty() {
        notes.push(format!("sampled {} unit(s): {}", sampled.len(), sampled.join(", ")));
        return (Some(format!("a unit the release started burned past release.follow.unit_cores_max for {} s: {}", s.unit_sustain_s, breaches.join("; "))), Some(notes.join("; ")));
    }
    if read.is_none() {
        notes.push("release units' CPU unread: the per-unit cores bar holds UNKNOWN".to_owned());
    }
    if !pending.is_empty() {
        notes.push(format!("unit cores over the limit, not yet for {} s: {}", s.unit_sustain_s, pending.join("; ")));
    }
    if !unread.is_empty() {
        notes.push(format!("unit CPU unread (UNKNOWN, never a revert) for {}", unread.join(", ")));
    }
    if !floors_unknown.is_empty() {
        notes.push(format!("pre-flip cores UNKNOWN for {}: never judged, never a revert", floors_unknown.join(", ")));
    }
    if !inside.is_empty() { notes.push(format!("start-up: {}", inside.join(", "))); }
    notes.push(if sampled.is_empty() {
        "sampled 0 unit(s) (RED: release.follow.unit_cores_max judged no unit this tick)".to_owned()
    } else {
        format!("sampled {} unit(s): {}", sampled.len(), sampled.join(", "))
    });
    (None, Some(notes.join("; ")))
}

/// Judged: a unit whose ExecStart names the watched release, or `live`, and whose process began since the arm. The first
/// reading of a unit on `live` may hold one restart that began on the release before (the link moved under the old process,
/// which crashed, and systemd started the new one). A unit that names the watched release was put there by a restart that
/// set its count to 0, so its first reading counts whole. From then on `unit_crashes` more automatic restarts breach. A unit still on an older release, or one that had
/// already failed before the flip, is said, never a breach, and an unread count is UNKNOWN.
pub fn judge_unit_crashes(w: &mut Watch, read: Option<&BTreeMap<String, Option<UnitReading>>>, now: u64, s: &WatchSettings) -> (Option<String>, Option<String>) {
    let Some(read) = read.filter(|_| s.unit_crashes > 0) else { return (None, None) };
    let (mut breaches, mut said) = (Vec::new(), Vec::new());
    for (unit, r) in read.iter().filter(|(u, _)| w.units.contains(u)) {
        let Some((r, restarts)) = r.as_ref().and_then(|r| Some((r, r.restarts?))) else { continue; };
        let mark = w.unit_restarts.entry(unit.clone()).or_default();
        let of_release = r.release.as_deref().is_some_and(|on| on == w.sha || on == "live") && now.saturating_sub(r.up_s) >= w.armed_at;
        if !of_release {
            if restarts > mark.at { said.push(format!("{unit} crashed {} time(s) on {}, not the watched release", restarts - mark.at, r.release.as_deref().unwrap_or("an unread release"))); }
            continue;
        }
        if !mark.on_release {
            let carried = if r.release.as_deref() == Some("live") { mark.at + 1 } else { 0 };
            *mark = UnitRestarts { at: carried, on_release: true, failed_before: mark.at > 0 };
        }
        mark.at = mark.at.min(restarts);
        let crashed = restarts - mark.at;
        let line = format!("{unit} {crashed} time(s) (NRestarts {} -> {restarts})", mark.at);
        if mark.failed_before {
            if restarts > 0 { said.push(format!("{line}: it had failed on the release before too, so this release is not blamed")); }
        } else if crashed >= u64::from(s.unit_crashes) { breaches.push(line); } else if restarts > 0 { said.push(format!("crashed on the watched release: {line}, breaches at {}", s.unit_crashes)); }
    }
    let breach = (!breaches.is_empty()).then(|| format!("a unit the release started crashed (release.follow.unit_crashes {}): {}", s.unit_crashes, breaches.join("; ")));
    (breach, (!said.is_empty()).then(|| said.join("; ")))
}

/// A window that would close as passed stays open while the per-unit cores bar still owes a verdict.
pub fn keep_open(verdict: Verdict, w: &Watch, read: Option<&BTreeMap<String, Option<UnitReading>>>, now: u64, s: &WatchSettings) -> Verdict {
    let Verdict::Passed(line) = verdict else { return verdict };
    if s.unit_cores_max <= 0.0 { return Verdict::Passed(line); }
    let short = |unit: &str| w.unit_points.get(unit).and_then(|p| span_cores(p)).is_none_or(|(_, span)| span < s.unit_sustain_s);
    let over = w.unit_points.iter().any(|(unit, points)| short(unit)
        && floor_of(&w.unit_floor, w.unit_floor_known, unit).zip(span_cores(points)).is_some_and(|(floor, (got, _))| got - floor > s.unit_cores_max));
    if over { return Verdict::Open(format!("{line}; held open for a unit over its cores limit on a short span")); }
    let owed: Vec<&str> = w.units.iter().map(String::as_str).filter(|unit| short(unit)
        && floor_of(&w.unit_floor, w.unit_floor_known, unit).is_some()
        && read.and_then(|r| r.get(*unit)).and_then(Option::as_ref).is_some_and(|r| now.saturating_sub(r.up_s) >= w.armed_at)).collect();
    if owed.is_empty() { return Verdict::Passed(line); }
    let past = s.unit_warm_s + s.unit_sustain_s + crate::release_follower::TICK_S;
    if now < w.armed_at.saturating_add(s.window_s).saturating_add(past) {
        return Verdict::Open(format!("{line}; held open for {}: no whole {} s cores span yet (at most {past} s past the window)", owed.join(", "), s.unit_sustain_s));
    }
    Verdict::Passed(format!("{line}; never judged (RED: no whole {} s cores span {past} s past the window): {}", s.unit_sustain_s, owed.join(", ")))
}

/// A unit's pre-flip cores: its rate, 0 for one a read arm did not name (new in this release), None when UNKNOWN.
fn floor_of(floors: &BTreeMap<String, Option<f64>>, known: bool, unit: &str) -> Option<f64> {
    floors.get(unit).copied().unwrap_or(known.then_some(0.0))
}

/// A unit's cores over its samples and their span (s); None with fewer than two.
fn span_cores(points: &[Point]) -> Option<(f64, u64)> {
    let (first, last) = (points.first()?, points.last()?);
    let span = last.up_s.checked_sub(first.up_s).filter(|s| *s > 0)?;
    Some((last.cpu_ns.saturating_sub(first.cpu_ns) as f64 / 1e9 / span as f64, span))
}

/// The front's `ops.stats` answer over its socket (the front's frame: a 4-byte big-endian length, then one JSON value;
/// a `hello` first). -> the answer's `data`.
pub fn dial_stats(sock: &Path, timeout_s: u64) -> Result<serde_json::Value, String> {
    use std::io::{Read, Write};
    let mut s = std::os::unix::net::UnixStream::connect(sock).map_err(|e| format!("dial {}: {e}", sock.display()))?;
    let bound = Some(std::time::Duration::from_secs(timeout_s.max(1)));
    s.set_read_timeout(bound).and_then(|()| s.set_write_timeout(bound)).map_err(|e| e.to_string())?;
    let mut call = |doc: serde_json::Value| -> Result<serde_json::Value, String> {
        let body = serde_json::to_vec(&doc).map_err(|e| e.to_string())?;
        s.write_all(&(body.len() as u32).to_be_bytes()).and_then(|()| s.write_all(&body)).map_err(|e| format!("write: {e}"))?;
        let mut head = [0u8; 4];
        s.read_exact(&mut head).map_err(|e| format!("read: {e}"))?;
        let n = u32::from_be_bytes(head) as usize;
        if n > 16 << 20 { return Err(format!("a {n}-byte frame")); }
        let mut buf = vec![0u8; n];
        s.read_exact(&mut buf).map_err(|e| format!("read: {e}"))?;
        serde_json::from_slice(&buf).map_err(|e| format!("frame: {e}"))
    };
    let hello = call(serde_json::json!({"op": "hello", "proto": 1, "client": "current-follow-watch"}))?;
    if hello.get("ok") != Some(&serde_json::Value::Bool(true)) { return Err(format!("hello refused: {hello}")); }
    let answer = call(serde_json::json!({"op": "ops.stats"}))?;
    match answer.get("data") {
        Some(d) if answer.get("ok") == Some(&serde_json::Value::Bool(true)) => Ok(d.clone()),
        _ => Err(format!("ops.stats refused: {answer}")),
    }
}

/// The front's own answers from its `ops.stats` data, when the answer is the process systemd names: hooks answered whole,
/// handed to another front, and left unanswered. Unanswered is the front's own refusal to answer (`ops.hook`'s
/// `hook_unavailable` refusals) plus a hook call its caller left before the answer: the client-side misses a native front
/// never sees stay unspoken for, which is why `front_answers` carries no `unanswered`.
pub fn answers_fields(data: &serde_json::Value, pid: u32) -> Option<Answers> {
    if data.get("pid")?.as_u64()? != u64::from(pid) { return None; }
    let answers = data.get("front_answers")?;
    let answered = answers.get("answered")?.as_u64()?;
    let handed_back = answers.get("handed_back")?.as_u64()?;
    let hook = data.get("ops")?.get("hook");
    let unanswered = hook.and_then(|h| h.get("refusals")).and_then(|r| r.get("hook_unavailable")).and_then(serde_json::Value::as_u64).unwrap_or(0)
        + hook.and_then(|h| h.get("abandoned")).and_then(serde_json::Value::as_u64).unwrap_or(0);
    Some(Answers { answered, handed_back, unanswered })
}

/// -> (breach reason, note): the reason reverts the release; the note says a pending streak or an unread sample.
pub fn judge_answers(w: &mut Watch, r: &Sample, s: &WatchSettings) -> (Option<String>, Option<String>) {
    if s.answer_samples == 0 { return (None, None); }
    let Some(now_answers) = r.answers else { return (None, Some("front answers unread in this tick's ops.stats".to_owned())); };
    let Some(up) = r.up_s else { return (None, None); };
    let mark = match w.answer_mark {
        Some(m) if w.answer_mark_pid == r.pid && w.answer_mark_up.is_some_and(|mu| up >= mu) => m,
        _ => { w.answer_mark = Some(now_answers); w.answer_mark_up = Some(up); w.answer_mark_pid = r.pid; w.answer_streak = 0; return (None, None); }
    };
    let span = up.saturating_sub(w.answer_mark_up.unwrap_or(up));
    let answered = now_answers.answered.saturating_sub(mark.answered);
    let back = now_answers.handed_back.saturating_sub(mark.handed_back);
    if span < s.answer_sample_s || answered + back < s.answer_min_calls {
        return (None, None);
    }
    let calls = answered + back;
    let share = back as f64 / calls as f64;
    let unanswered = now_answers.unanswered.saturating_sub(mark.unanswered);
    let per_min = unanswered as f64 * 60.0 / span as f64;
    let base = w.baseline.clone().unwrap_or_default();
    let handback_limit = base.handback_share.map(|b| (s.answer_x * b).max(b + s.answer_points / 100.0));
    let rate_limit = (s.answer_unanswered_per_min > 0.0)
        .then(|| s.answer_unanswered_per_min.max(s.answer_x * base.unanswered_per_min.unwrap_or(0.0)));
    let mut broke = Vec::new();
    if handback_limit.is_some_and(|lim| share > lim) { broke.push("handback"); }
    if rate_limit.is_some_and(|lim| per_min > lim) { broke.push("unanswered"); }
    // The mark always moves forward, so the next sample is a fresh interval of calls.
    w.answer_mark = Some(now_answers);
    w.answer_mark_up = Some(up);
    w.answer_mark_pid = r.pid;
    let said = format!("handback {:.1}% of {calls} hooks in {span} s (pre-flip {}, limit {}), unanswered {unanswered} ({per_min:.1}/min; limit {})",
        100.0 * share,
        base.handback_share.map_or("unread".to_owned(), |b| format!("{:.1}%", 100.0 * b)),
        handback_limit.map_or("none".to_owned(), |l| format!("{:.1}%", 100.0 * l)),
        rate_limit.map_or("none".to_owned(), |l| format!("{l:.1}/min")));
    if broke.is_empty() { w.answer_streak = 0; return (None, None); }
    w.answer_streak += 1;
    if w.answer_streak < s.answer_samples {
        return (None, Some(format!("front answers broke on {} of {} consecutive samples needed ({}): {said}", w.answer_streak, s.answer_samples, broke.join("+"))));
    }
    (Some(format!("front answers broke on {} consecutive samples ({}): {said}", w.answer_streak, broke.join("+"))), None)
}

/// The host's load5 over its online CPUs, from the text of /proc/loadavg and /proc/stat (one `cpuN` line each). The
/// follower's own unit has a CPU quota, so the parallelism this process may use is not the host's.
pub fn load_ratio(loadavg: &str, stat: &str) -> Option<f64> {
    let load5: f64 = loadavg.split_ascii_whitespace().nth(1)?.parse().ok()?;
    let cpus = stat.lines().filter(|l| l.strip_prefix("cpu").is_some_and(|r| r.starts_with(|c: char| c.is_ascii_digit()))).count();
    (cpus > 0 && load5.is_finite()).then(|| load5 / cpus as f64)
}

/// The front's latency and refusals from its `ops.stats` data, when the answer is the process systemd names.
pub fn health_fields(data: &serde_json::Value, pid: u32) -> Option<HealthCounts> {
    if data.get("pid")?.as_u64()? != u64::from(pid) { return None; }
    let count = |row: &serde_json::Value, key: &str| row.get(key).and_then(serde_json::Value::as_u64);
    let ops = data.get("ops")?.as_object()?.iter().filter_map(|(op, row)| {
        let refused = count(row, "refused")?;
        Some((op.clone(), [count(row, "calls")?.checked_sub(refused)?, refused]))
    }).collect();
    let refused_by = data.get("ops")?.as_object()?.iter().filter_map(|(op, row)| {
        let by = row.get("refused_by")?.as_object()?.iter().filter_map(|(who, n)| Some((who.clone(), n.as_u64()?))).collect();
        Some((op.clone(), by))
    }).collect();
    let wall = data.get("front_answers").and_then(|a| a.get("wall_us_bits")).and_then(serde_json::Value::as_array);
    Some(HealthCounts { ops, refused_by, hook_wall: wall.and_then(|w| w.iter().map(serde_json::Value::as_u64).collect()).unwrap_or_default() })
}

/// The release canary's latency and error bars on the live front. Its window judge (`canary.rs evaluate_canary_window`)
/// was carried into this build and never fed: the reading it waited for, `release-health.json`, has no writer. The
/// reading is made here, from what the front counted between two ticks past its own start-up.
///
/// The hooks' p95 and each op's refused share are judged apart: hooks are most of the calls, so a share over all of them
/// passes a release that refuses every `cli.run`. A breach needs `samples` disjoint samples of the same one over its limit
/// in a row. The limit is the setting or `answer_x` times the pre-flip reading, whichever is larger, as the answers' is:
/// neither a front that was slow already nor a step across one bucket's edge is this release's. With no pre-flip reading
/// there is no limit, and a sample taken with the hub's load5 a core (`load`) at `load_max` or unread is held. Only the
/// ops every seat needs (`revert_ops`) put the release back; another op's breach is kept in `HealthWatch::named`.
///
/// -> (breach reason, note): the reason reverts the release; the note says what the newest samples read.
pub fn judge_health(w: &mut Watch, r: &Sample, load: Option<f64>, now: u64, s: &WatchSettings) -> (Option<String>, Option<String>) {
    let bars = &s.health;
    if bars.samples == 0 || (bars.p95_ms <= 0.0 && bars.error_rate <= 0.0) { return (None, None); }
    let (Some(counts), Some(up_s)) = (r.health.as_ref(), r.up_s) else { return (None, Some("front latency and refusals unread in this tick's ops.stats".to_owned())) };
    let h = &mut w.health;
    if h.pid != r.pid || up_s < h.up_s {
        *h = HealthWatch { pid: r.pid, latency_judged: h.latency_judged, errors_judged: h.errors_judged, named: std::mem::take(&mut h.named), ..HealthWatch::default() };
    }
    h.up_s = up_s;
    if up_s < bars.settle_s { return (None, None); }
    let base = w.baseline.clone().unwrap_or_default();
    let limit = |bar: f64, before: Option<f64>| before.map(|b| bar.max(b).max(s.answer_x * b));
    let incarnation = r.pid.to_string();
    // The settle was the uptime's to answer above, so the window judge is asked for none.
    let judge = |track: &mut HealthTrack, since: u64, p95: f64, share: f64, cfg: CanarySettings| {
        let cfg = CanarySettings { settle_window_secs: 0, required_consecutive_samples: bars.samples as usize, confound_host_load_threshold: bars.load_max, ..cfg };
        track.samples.push(ReleaseHealth {
            producer_sha: w.sha.clone(), incarnation: incarnation.clone(), observed_at: now, sample_window_start: since, sample_window_end: now,
            p95_latency_ms: p95, error_rate: share,
            cpu_pct: 0.0, // The front's cores are `cores()`'s to judge.
            host_load_ratio: load.unwrap_or(0.0), external_confound: load.is_none().then(|| "hub load unread".to_owned()),
            extra: BTreeMap::new(),
        });
        let over = track.samples.len().saturating_sub(cfg.required_consecutive_samples);
        track.samples.drain(..over);
        evaluate_canary_window(&track.samples, &w.sha, &incarnation, w.armed_at, now, &cfg)
    };
    let (mut broke, mut loud, mut notes, mut held, mut judged) = (Vec::new(), Vec::new(), Vec::new(), None, 0usize);
    // `only_named` is an op whose breach does not revert. -> whether the sample was over its limit, None when it was not judged at all.
    let mut settle = |decision: CanaryDecision, said: &str, only_named: Option<&String>| match decision {
        CanaryDecision::TriggerRollback { reasons } => {
            match only_named {
                Some(op) => loud.push((op.clone(), said.to_owned())),
                None => broke.push(format!("{said} ({})", reasons.join(", "))),
            }
            Some(only_named.is_none())
        }
        CanaryDecision::Observing { consecutive_degraded } => {
            notes.push(format!("over its limit on {consecutive_degraded} of {} consecutive samples needed: {said}", bars.samples));
            Some(only_named.is_none())
        }
        CanaryDecision::Healthy => Some(false),
        CanaryDecision::ConfoundHold { reason } | CanaryDecision::Unknown { reason } => { held = Some(reason); None }
    };
    let mut latency = None;
    if bars.p95_ms > 0.0 && !counts.hook_wall.is_empty() {
        if let Some((got, since)) = h.latency.sample(&counts.hook_wall, now, s) {
            let (p95, most) = (p95_ms(&got).unwrap_or(0.0), limit(bars.p95_ms, base.p95_ms));
            let (p99, most99) = (least_ms(&got, P99).unwrap_or(0.0), limit(P99_MS, base.p99_ms));
            let said = format!("hook p95 at least {p95:.0} ms, p99 {p99:.0} ms, over {} hooks in {} s (pre-flip {}, limit {})", got.iter().sum::<u64>(), now - since,
                base.p95_ms.map_or("unread".to_owned(), |b| format!("{b:.0} ms")), most.map_or("none".to_owned(), |l| format!("{l:.0} ms")));
            if let Some(most) = most {
                let cfg = CanarySettings { max_p95_latency_ms: most, max_error_rate: f64::INFINITY, ..CanarySettings::default() };
                if let Some(over) = settle(judge(&mut h.latency, since, p95, 0.0, cfg), &said, None) { (h.latency_judged, h.latency.over) = (true, over); }
            }
            if let Some(most) = most99 {
                let said = format!("the slowest hook in a hundred took at least {p99:.0} ms, limit {most:.0} ms");
                let cfg = CanarySettings { max_p95_latency_ms: most, max_error_rate: f64::INFINITY, ..CanarySettings::default() };
                if let Some(over) = settle(judge(&mut h.slowest, since, p99, 0.0, cfg), &said, None) { h.slowest.over = over; }
            }
            latency = Some(said);
        }
    }
    if bars.error_rate > 0.0 {
        for (op, calls) in &counts.ops {
            let before = [&base.ops, &base.ops_life].into_iter().filter_map(|m| refused_share(m.get(op)?, s.answer_min_calls)).reduce(f64::max);
            // A share cannot pass a limit of 1: an op the pre-flip front refused half the time has nothing to break.
            let Some(most) = limit(bars.error_rate, before).filter(|l| *l < 1.0) else { continue };
            let track = h.ops.entry(op.clone()).or_default();
            let sampled = track.sample(calls, now, s);
            let by = counts.refused_by.get(op).cloned().unwrap_or_default();
            // The callers' mark moves with the sample's, so both count the same calls.
            let before_by = if track.at == now { std::mem::replace(&mut track.refused_by, by.clone()) } else { BTreeMap::new() };
            let Some((got, since)) = sampled else { continue };
            let only_named = (!bars.revert_ops.contains(op)).then_some(op);
            let share = refused_share(&got, 0).unwrap_or(0.0);
            let mut said = format!("{op} refused {} of {} calls in {} s (share {share:.3}, pre-flip {:.3}, limit {most:.3})", got[1], got.iter().sum::<u64>(), now - since, before.unwrap_or(0.0));
            if only_named.is_some() {
                let loudest = by.iter().map(|(who, n)| (n.saturating_sub(before_by.get(who).copied().unwrap_or(0)), who)).max().filter(|(n, _)| *n > 0);
                said.push_str(&loudest.map_or("; loudest caller unread".to_owned(), |(n, who)| format!("; loudest caller {who}, {n} of them")));
            }
            let cfg = CanarySettings { max_p95_latency_ms: f64::INFINITY, max_error_rate: most, ..CanarySettings::default() };
            if let Some(over) = settle(judge(track, since, 0.0, share, cfg), &said, only_named) { judged += 1; track.over = over; }
        }
    }
    h.errors_judged |= judged > 0;
    for (op, said) in loud {
        notes.push(format!("over its limit, not a revert (release.follow.health_revert_ops): {said}"));
        h.named.entry(op).or_insert(NamedOp { said, paged: false });
    }
    if !broke.is_empty() {
        return (Some(format!("the front broke its latency or error bar on {} consecutive samples: {}", bars.samples, broke.join("; "))), None);
    }
    if let Some(reason) = held { notes.push(format!("latency and error bars held ({reason})")); }
    notes.extend(latency);
    if judged > 0 { notes.push(format!("refusals judged on {judged} op(s)")); }
    (None, (!notes.is_empty()).then(|| notes.join("; ")))
}

/// Whether a watch that ends with no breach is a green window: with a latency or error bar on, one of them must have been
/// judged. A bar judged on nothing is no evidence, and what is not evidence is not green.
pub fn health_judged(w: &Watch, s: &WatchSettings) -> bool {
    let bars = &s.health;
    bars.samples == 0 || (bars.p95_ms <= 0.0 && bars.error_rate <= 0.0) || w.health.latency_judged || w.health.errors_judged
}

/// What a watch that ends with no breach never judged: a window whose every sample was held, or that had no pre-flip
/// reading, passes no release's latency or errors, and its closing line says so.
pub fn health_never_judged(w: &Watch, s: &WatchSettings) -> Option<String> {
    let bars = &s.health;
    if bars.samples == 0 { return None; }
    let never: Vec<&str> = [("latency", bars.p95_ms > 0.0 && !w.health.latency_judged), ("errors", bars.error_rate > 0.0 && !w.health.errors_judged)]
        .into_iter().filter_map(|(what, unjudged)| unjudged.then_some(what)).collect();
    (!never.is_empty()).then(|| format!("{} never judged (RED: no sample past the front's {} s start-up had an unloaded hub and a pre-flip reading)", never.join(" and "), bars.settle_s))
}

/// Why this watch runs whole before the next ordinary version: none did in the last `whole_every_s`. The export makes public
/// only a release that served one whole window, and a main busy enough to replace each one early would leave it none.
///
/// The hold ends with the watch's own end, not with the clock: `judge` reads the clock once at the tick's start, a moment
/// before `window_s` is over, so a watch that would pass this tick still stands `open` here. It keeps holding for one more
/// tick ([`TICK_S`](crate::release_follower::TICK_S)) so the next tick records its `passed` and only then flips; a watch a
/// `keep_open` stretches past the bound is never held for ever.
pub fn whole_due(ends: &[WatchEnd], w: &Watch, s: &WatchSettings, now: u64) -> Option<String> {
    let recent = |e: &WatchEnd| e.outcome == WatchOutcome::Passed && now.saturating_sub(e.ended_at) < s.whole_every_s;
    let open = now.saturating_sub(w.armed_at) < s.window_s.saturating_add(crate::release_follower::TICK_S);
    (s.whole_every_s > 0 && open && !ends.iter().any(recent))
        .then(|| format!("it runs whole, none did in the last release.follow.watch_whole_every_s {}", s.whole_every_s))
}

impl Watch {
    /// When the front changed version.
    pub fn flip(&self) -> u64 {
        if self.flipped_at == 0 { self.armed_at } else { self.flipped_at.min(self.armed_at) }
    }
}

/// Why the next ordinary version may not take this one's place yet. None once `least_s` have passed since the flip, a sample of
/// each bar that is on was judged, and nothing is over its limit on a span still too short to breach: this version stood.
pub fn holds(w: &Watch, s: &WatchSettings, least_s: u64, now: u64) -> Option<String> {
    let after = now.saturating_sub(w.flip());
    if after < least_s { return Some(format!("{after} s after its flip, under min_interval_s {least_s}")); }
    let bars = &s.health;
    if bars.samples == 0 || (bars.p95_ms <= 0.0 && bars.error_rate <= 0.0) { return Some("no latency or error bar is on".to_owned()); }
    if let Some(never) = health_never_judged(w, s) { return Some(never); }
    if w.unanswered > 0 { return Some("its ops.stats is unanswered".to_owned()); }
    if w.board_since.is_some() { return Some("its look loop stood at the last reading".to_owned()); }
    if w.answer_streak > 0 { return Some("its last sample of hook answers broke the limit".to_owned()); }
    if w.health.latency.over || w.health.slowest.over || w.health.ops.values().any(|t| t.over) { return Some("its last latency or error sample was over the limit".to_owned()); }
    w.over.clone()
}

/// The front's uptime and call count from its `ops.stats` data, when the answer is the process systemd names.
pub fn stats_fields(data: &serde_json::Value, pid: u32) -> Option<(u64, Option<u64>)> {
    if data.get("pid")?.as_u64()? != u64::from(pid) { return None; }
    Some((data.get("uptime_s")?.as_u64()?, data.get("totals").and_then(|t| t.get("calls")).and_then(serde_json::Value::as_u64)))
}

/// The front's calls by kind since its start ([`Kinds`]), from the same data. The front counts a hook's call under `hook` and
/// its CPU under `hook.policy`: they are one kind. `cli.run` is every command, so each command is its own kind.
pub fn kinds_fields(data: &serde_json::Value, pid: u32, cpu_ns: Option<u64>) -> Option<Kinds> {
    let (up_s, _) = stats_fields(data, pid)?;
    let mut out = Kinds::new();
    for (op, row) in data.get("ops")?.as_object()? {
        let count = |key: &str| row.get(key).and_then(serde_json::Value::as_u64).unwrap_or(0);
        // A command's row (`cli.run:<verb>`) holds its bodies' CPU and counts no calls: its calls are the bodies it ran.
        // The route's own row keeps every call but only the CPU of the words no verb holds, so it is counted the same way.
        let command = op.strip_prefix("cli.run").and_then(|rest| if rest.is_empty() { Some("other") } else { rest.strip_prefix(':') });
        if let Some(command) = command {
            let ran = |key: &str| row.get("body_io").and_then(|io| io.get(key)).and_then(serde_json::Value::as_u64).unwrap_or(0);
            out.insert(format!("cli.run [{command}]"), [ran("measured") + ran("unavailable"), count("body_cpu_us")]);
            continue;
        }
        let part = op.strip_suffix(".policy");
        let kind = out.entry(part.unwrap_or(op).to_owned()).or_default();
        if part.is_none() { kind[0] += count("calls"); }
        kind[1] += count("body_cpu_us");
    }
    let calls_us = data.get("totals").and_then(|t| t.get("body_cpu_us")).and_then(serde_json::Value::as_u64);
    let (unit_us, own_us) = (cpu_ns.map(|ns| ns / 1_000), data.get("cpu_us").and_then(serde_json::Value::as_u64));
    let mut beside = |kind: String, us: Option<u64>| if let Some(us) = us { out.insert(kind, [up_s, us]); };
    beside(BESIDE.to_owned(), own_us.or(unit_us).zip(calls_us).and_then(|(own, calls)| own.checked_sub(calls)));
    beside(COMMANDS.to_owned(), unit_us.zip(own_us).and_then(|(unit, own)| unit.checked_sub(own)));
    for (name, row) in data.get("duty_io").and_then(serde_json::Value::as_object).into_iter().flatten() {
        beside(format!("{BESIDE} [{name}]"), row.get("cpu_us").and_then(serde_json::Value::as_u64));
    }
    Some(out)
}

/// The service unit whose cgroup holds this process, from /proc/self/cgroup's text, as the fleet client reads it (unitkey.go
/// unitOf): the leaf of the unified line when it names a .service. A shell or a seat's scope reads None.
pub fn unit_of(cgroup: &str) -> Option<String> {
    cgroup.trim().lines().find_map(|line| {
        let mut parts = line.splitn(3, ':');
        let (Some("0"), Some(_), Some(path)) = (parts.next(), parts.next(), parts.next()) else { return None };
        let leaf = path.rsplit('/').next().unwrap_or_default();
        (leaf.ends_with(".service") && leaf != ".service").then(|| leaf.to_owned())
    })
}

/// The service unit this process runs in, or None (run by hand, or the cgroup unread).
pub fn self_unit() -> Option<String> {
    let bytes = fleetd_infra::fs::read_regular(Path::new("/proc/self/cgroup")).ok()?;
    unit_of(&String::from_utf8_lossy(&bytes))
}

/// Whether the unit map enrols `unit` with a key the client would take (unitkey.go unitKey: a named identity, an absolute
/// key path, a regular file). Err says why not.
pub fn unit_enrolment(map: &Path, unit: &str) -> Result<(), String> {
    let bytes = fleetd_infra::fs::read_regular(map).map_err(|e| format!("{} does not read ({e})", map.display()))?;
    let doc: serde_json::Value = serde_json::from_slice(&bytes).map_err(|e| format!("{} is not JSON ({e})", map.display()))?;
    let entry = doc.get("units").and_then(|u| u.get(unit)).ok_or_else(|| format!("{} enrols no {unit}", map.display()))?;
    if entry.get("name").and_then(serde_json::Value::as_str).is_none_or(str::is_empty) {
        return Err(format!("its entry in {} names no identity", map.display()));
    }
    let key = entry.get("key").and_then(serde_json::Value::as_str).map(PathBuf::from).filter(|k| k.is_absolute())
        .ok_or_else(|| format!("its entry in {} names no absolute key file", map.display()))?;
    if !std::fs::metadata(&key).is_ok_and(|m| m.is_file()) {
        return Err(format!("its key file {} is not a file", key.display()));
    }
    Ok(())
}

/// What a refused notice adds to the tick's line: the unit the post ran as and, when the map enrols no key for it, the
/// enrol command an operator runs. A tick in no service unit (run by hand) names the unit its timer runs, the one the
/// follower writes, said as its timer's unit so it is never read as the caller's. An enrolled unit is named
/// too, and only that: the map cannot prove the key loads or the client's identity matches, so the refusal stands as said.
pub fn refusal_note(s: &WatchSettings, channel: &str) -> String {
    let timer_unit = format!("{}.service", crate::release_follower::unit_base(channel));
    let (unit, lead) = match s.own_unit.as_deref() {
        Some(unit) => (unit, String::new()),
        None => (timer_unit.as_str(), "; this tick runs in no service unit, so no unit key signs its notice; its timer's unit".to_owned()),
    };
    let enrolled = match s.unit_map.as_deref() {
        Some(map) => unit_enrolment(map, unit),
        None => Err("no unit map is bound".to_owned()),
    };
    match enrolled {
        Ok(()) => format!("{lead}{}{unit} is enrolled", if lead.is_empty() { "; " } else { " " }),
        Err(why) => format!("{lead}{}{unit} has no enrolled key ({why}); enrol it: fleet unit enrol {unit} --apply", if lead.is_empty() { "; " } else { " " }),
    }
}

pub fn notice_argv(s: &WatchSettings, sha: &str, text: &str) -> Vec<String> {
    ["fleet", "chat", "post", "--idempotency-key", &format!("current-follow-watch-{sha}"), "--room", &s.notice_room, "--", text]
        .map(str::to_owned).to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    const SHA: &str = "6b67b5d6cf118906187dc3fae1b1be839cf5fa05";
    const PREV: &str = "d5752c5c2b659da335b4b5f6057157f20511d42e";

    fn on() -> WatchSettings {
        WatchSettings { window_s: 1200, whole_every_s: 0, revert: true, cores_max: 0.8, sustain_s: 300, warm_s: 420, cost: CostBars { ceiling: 4.0, x: 1.5, min_calls: 100, min_cores: 0.05 }, baseline_s: 60, unanswered_ticks: 2, look_board: Some(PathBuf::from("/board")), board_age_s: 180, board_page_s: 300, callers: None, unit_cores_max: 0.8, unit_sustain_s: 300, unit_warm_s: 420, unit_crashes: 1, answer_samples: 3, answer_sample_s: 60, answer_min_calls: 100, answer_x: 2.0, answer_points: 5.0, answer_unanswered_per_min: 3.0, health: HealthBars::default(), notice_room: "release".to_owned(), own_unit: None, unit_map: None }
    }

    #[test]
    fn unit_of_reads_the_service_leaf_as_the_client_does() {
        let svc = "0::/user.slice/user-1000.slice/user@1000.service/fleet.slice/fleet-x-follow.service\n";
        assert_eq!(unit_of(svc).as_deref(), Some("fleet-x-follow.service"));
        assert_eq!(unit_of("0::/user.slice/user-1000.slice/user@1000.service/app.slice/seat-1.scope\n"), None, "a seat's scope");
        assert_eq!(unit_of("0::/user.slice/user-1000.slice/user@1000.service/init.scope\n"), None, "the user manager is no unit");
        assert_eq!(unit_of("1:name=systemd:/x.service\n"), None, "only the unified line");
    }

    fn armed(baseline: Option<Baseline>) -> Watch {
        Watch { sha: SHA.to_owned(), previous: PREV.to_owned(), armed_at: 10_000, flipped_at: 0, pid: 7, restarts: 0, baseline, points: vec![], unanswered: 0, units: vec![], unit_floor: BTreeMap::new(), unit_floor_known: true, unit_restarts: Default::default(), unit_points: BTreeMap::new(), answer_mark: None, answer_mark_up: None, answer_mark_pid: 0, answer_streak: 0, health: HealthWatch::default(), over: None, board_since: None }
    }

    /// The front at uptime `up` having burned `cores` since 0 and answered `rate` calls/s.
    fn at(up: u64, cores: f64, rate: f64) -> Result<Sample, NoSample> {
        Ok(Sample { pid: 7, restarts: 0, cpu_ns: Some((up as f64 * cores * 1e9) as u64), up_s: Some(up), calls: Some((up as f64 * rate) as u64), ..Sample::default() })
    }

    fn base(cores: f64, rate: f64) -> Option<Baseline> { Some(Baseline { cores: Some(cores), calls_per_s: Some(rate), span_s: 300, ..Baseline::default() }) }

    /// The front at uptime `up` whose waits cost `wait` core seconds each, one a second beside ten hooks.
    fn kinds(up: u64, wait: f64) -> Sample {
        let data = serde_json::json!({"pid": 7, "uptime_s": up, "totals": {"calls": up * 11, "body_cpu_us": up * 60_000 + (up as f64 * wait * 1e6) as u64}, "ops": {
            "hook": {"calls": up * 10}, "hook.policy": {"calls": 0, "body_cpu_us": up * 60_000}, "chat.wait": {"calls": up, "body_cpu_us": (up as f64 * wait * 1e6) as u64}}});
        let cpu_ns = Some((up as f64 * (0.3 + wait) * 1e9) as u64);
        Sample { pid: 7, cpu_ns, up_s: Some(up), calls: Some(up * 11), kinds: kinds_fields(&data, 7, cpu_ns).expect("kinds"), ..Sample::default() }
    }

    /// danger: revert: a front that does none of its work stays live, or a sound one is taken back.
    #[test]
    fn a_front_whose_look_loop_stands_goes_back_and_a_sound_starting_or_unread_one_does_not() {
        let s = on();
        // The front started at 9_600 and writes its board at `wrote`; the reading is taken at `now`.
        let read = |w: &mut Watch, now: u64, wrote: Option<u64>| {
            let mut r = at(now - 9_600, 0.4, 11.0).expect("a reading");
            r.board_at = wrote;
            judge(w, Ok(r), now, &s)
        };
        // The front of that morning, 209 s old at its last write, read at the ticks its watch had: it goes back at the second one.
        let mut w = armed(base(0.4, 11.0));
        assert!(matches!(read(&mut w, 10_010, Some(9_809)), Verdict::Open(_)) && w.board_since.is_none(), "201 s old, inside its start-up");
        assert!(matches!(read(&mut w, 10_040, Some(9_809)), Verdict::Open(l) if l.contains("asked once more")));
        assert!(holds(&w, &WatchSettings { health: HealthBars::off(), ..s.clone() }, 0, 10_040).is_some());
        assert!(matches!(read(&mut w, 10_050, Some(9_809)), Verdict::Open(_)), "ten seconds later is the same look");
        assert!(matches!(read(&mut w, 10_101, Some(9_809)), Verdict::Breach(l) if l.contains("look loop stands") && l.contains("292 s old")));
        // A sound front, at the longest pause a sound one was seen to make; two old boards with a fresh one between are no row.
        let mut w = armed(base(0.4, 11.0));
        for (now, wrote) in [(10_100, 10_070), (10_400, 10_220), (10_500, 10_300), (10_600, 10_590), (10_900, 10_700)] {
            assert!(matches!(read(&mut w, now, Some(wrote)), Verdict::Open(_)), "{now}");
        }
        // Unread between two old ones: UNKNOWN is no evidence, and the count starts again.
        assert!(matches!(read(&mut w, 10_960, None), Verdict::Open(l) if l.contains("UNKNOWN")));
        assert!(matches!(read(&mut w, 11_020, Some(10_700)), Verdict::Open(_)));
        // One old board as the window ends is asked again before it closes.
        let mut w = armed(base(0.4, 11.0));
        assert!(matches!(read(&mut w, 11_250, Some(11_000)), Verdict::Open(_)));
        assert!(matches!(read(&mut w, 11_311, Some(11_300)), Verdict::Passed(_)));
        // The trial, 300 s after the start: written once is enough, never is not, unread says nothing.
        let trial = |wrote| board_never_written(&Sample { up_s: Some(300), board_at: wrote, ..Sample::default() }, 9_900, &s);
        assert!(trial(Some(9_770)).is_none() && trial(None).is_none() && trial(Some(9_590)).is_some());
    }

    /// The class: six of 156 releases went back, every one for CPU cost. A dearer kind of call is named once, against the
    /// version before, also when the version is replaced before its window ends; it takes nothing back. Four whole cores do.
    #[test]
    fn a_dearer_kind_of_call_is_named_and_takes_nothing_back_but_the_front_over_its_ceiling_goes_back() {
        let s = on();
        for replaced_early in [false, true] {
            let (mut c, mut w) = (CostByKind::default(), armed(base(0.4, 11.0)));
            for up in [430, 900] { assert_eq!(c.read(PREV, &kinds(up, 0.10), &s), None); }
            assert_eq!(c.read(SHA, &kinds(430, 0.25), &s), None);
            assert_eq!(c.before.kinds["hook"], [4_700, 28_200_000], "a hook's calls and its policy CPU are one kind");
            let last = if replaced_early { 610 } else { 900 };
            let at_end = c.read(SHA, &kinds(last, 0.25), &s);
            let at_next = c.read("the next one", &kinds(300, 0.25), &s);
            let (named, other) = if replaced_early { (at_next, at_end) } else { (at_end, at_next) };
            let named = named.expect("the wait grew");
            assert_eq!((named.sha.as_str(), named.before.as_str(), other), (SHA, PREV, None));
            assert!(named.grew.starts_with("chat.wait 0.1000 -> 0.2500 core seconds a call (0.15 cores more)") && !named.grew.contains("hook"), "{}", named.grew);
            for up in [430, 900, 1_200] { assert!(!matches!(judge(&mut w, Ok(kinds(up, 0.25)), 10_000 + up, &s), Verdict::Breach(_))); }
        }
        let mut w = armed(base(0.4, 11.0));
        for (up, over) in [(430, false), (600, true)] { let _ = judge(&mut w, at(up, 4.5, 11.0), 10_000 + up, &s); assert_eq!(w.over.is_some(), over); }
        assert!(matches!(judge(&mut w, at(900, 4.5, 11.0), 10_900, &s), Verdict::Breach(why) if why.contains("watch_cores_ceiling")));
    }

    /// A short reading is no measure and leaves the last whole one standing; a whole one is named with both spans.
    #[test]
    fn the_work_beside_the_calls_is_compared_only_between_whole_readings() {
        let s = WatchSettings { cores_max: 0.8, ..on() };
        let beside = |up: u64, cores: f64| Sample { pid: 7, up_s: Some(up), kinds: [(BESIDE.to_owned(), [up, (up as f64 * cores * 1e6) as u64])].into(), ..Sample::default() };
        let mut c = CostByKind::default();
        for up in [430, 430 + s.sustain_s / 2] { assert_eq!(c.read(PREV, &beside(up, 1.0), &s), None); }
        for up in [430, 490] { assert_eq!(c.read("short", &beside(up, 3.0), &s), None); }
        assert_eq!(c.read(SHA, &beside(430, 2.0), &s), None, "a short reading names nothing");
        let _ = c.read(SHA, &beside(430 + s.sustain_s / 2, 2.0), &s);
        let named = c.read("the next one", &beside(300, 1.0), &s).expect("a whole reading twice as dear");
        assert_eq!((named.before.as_str(), named.sha.as_str()), (PREV, SHA));
        assert!(named.grew.contains("1.00 cores more, read over"), "{}", named.grew);
    }

    /// The class: the same line named a release for the hooks of another project's pushes. What the front's own threads
    /// burn, and which, stands apart from the commands it ran.
    #[test]
    fn the_commands_the_front_ran_are_not_its_own_work() {
        let data = serde_json::json!({"pid": 7, "uptime_s": 100, "cpu_us": 50_000_000, "totals": {"calls": 0, "body_cpu_us": 10_000_000}, "ops": {}, "duty_io": {"a-walk": {"runs": 3, "rchar": 0, "cpu_us": 20_000_000}}});
        let kinds = kinds_fields(&data, 7, Some(90_000_000_000)).expect("kinds");
        assert_eq!(kinds, [(BESIDE.to_owned(), [100, 40_000_000]), (format!("{BESIDE} [a-walk]"), [100, 20_000_000]), (COMMANDS.to_owned(), [100, 40_000_000])].into());
    }

    /// The class: "cli.run 0.0300 -> 0.6208 core seconds a call" named a release for which commands ran. Each command
    /// is compared with itself: a shift in the mix names nothing, a command that grew is named.
    #[test]
    fn a_shift_in_which_commands_ran_names_nothing_and_a_dearer_command_is_named() {
        let s = on();
        // At uptime `up`: `cheap` calls a second of one command at 0.01 core s, one a second of another at `dear`.
        let mix = |up: u64, cheap: u64, dear: f64| {
            let (a, b) = (up * cheap * 10_000, (up as f64 * dear * 1e6) as u64);
            // The front's shape: the route's row keeps the calls, each command's row its bodies and their CPU.
            let ran = |n: u64, us: u64| serde_json::json!({"calls": 0, "body_io": {"measured": n, "unavailable": 0}, "body_cpu_us": us});
            let data = serde_json::json!({"pid": 7, "uptime_s": up, "totals": {"calls": up * (cheap + 1), "body_cpu_us": a + b}, "ops": {
                "cli.run": {"calls": up * (cheap + 1), "body_io": {"measured": 0, "unavailable": 0}, "body_cpu_us": 0},
                "cli.run:autoswitch": ran(up * cheap, a), "cli.run:q stack": ran(up, b)}});
            Sample { pid: 7, up_s: Some(up), kinds: kinds_fields(&data, 7, None).expect("kinds"), ..Sample::default() }
        };
        for (cheap, dear, want) in [(0, 0.5, None), (20, 0.9, Some("cli.run [q stack] 0.5000 -> 0.9000"))] {
            let mut c = CostByKind::default();
            for up in [430, 900] { assert_eq!(c.read(PREV, &mix(up, 20, 0.5), &s), None); }
            assert_eq!(c.read(SHA, &mix(430, cheap, dear), &s), None);
            let named = c.read(SHA, &mix(900, cheap, dear), &s).map(|d| d.grew);
            assert_eq!(named.as_deref().map(|g| g.starts_with(want.unwrap_or("nothing"))), want.map(|_| true), "{named:?}");
        }
    }

    #[test]
    fn a_slow_task_list_is_named_by_the_calls_a_watch_holds_and_a_handful_of_calls_is_not() {
        let s = WatchSettings { sustain_s: 600, cost: CostBars { min_calls: CostBars::MIN_CALLS, ..on().cost }, ..on() };
        let listed = |up: u64, calls: u64, us_each: u64| Sample { pid: 7, up_s: Some(up), kinds: [("task.list".to_owned(), [calls, calls * us_each])].into(), ..Sample::default() };
        for (calls, names) in [(34, true), (5, false)] {
            let mut c = CostByKind::default();
            assert_eq!(c.read(PREV, &listed(430, 0, 100_000), &s), None);
            assert_eq!(c.read(PREV, &listed(1030, calls, 100_000), &s), None);
            assert_eq!(c.read(SHA, &listed(430, 0, 1_311_000), &s), None);
            let named = c.read(SHA, &listed(1030, calls, 1_311_000), &s);
            assert_eq!(named.map(|d| (d.sha, d.grew)), names.then(|| (SHA.to_owned(), "task.list 0.1000 -> 1.3110 core seconds a call (0.07 cores more)".to_owned())), "{calls} calls");
        }
    }

    #[test]
    fn a_call_made_a_few_times_a_minute_is_judged_when_both_sides_hold_the_floor() {
        let s = WatchSettings { sustain_s: 300, cost: CostBars { min_calls: CostBars::MIN_CALLS, ..on().cost }, ..on() };
        let listed = |up: u64, calls: u64, us_each: u64| Sample { pid: 7, up_s: Some(up), kinds: [("task.list".to_owned(), [calls, calls * us_each])].into(), ..Sample::default() };
        let mut c = CostByKind::default();
        // The version before PREV: 30 calls at half a core second each.
        assert_eq!(c.read("the one before", &listed(430, 0, 500_000), &s), None);
        assert_eq!(c.read("the one before", &listed(1_035, 30, 500_000), &s), None);
        // PREV, 473 s: 14 calls, too thin to be judged on its own.
        assert_eq!(c.read(PREV, &listed(1_035, 0, 500_000), &s), None);
        assert_eq!(c.read(PREV, &listed(1_508, 14, 500_000), &s), None);
        // The version now running, at its `sustain_s` of 300 s: 10 calls, under the floor on both sides.
        assert_eq!(c.read(SHA, &listed(420, 0, 3_000_000), &s), None);
        assert_eq!(c.read(SHA, &listed(720, 10, 3_000_000), &s), None);
        // 615 s in it holds 20 calls at three seconds each, six times what the call cost before: both sides hold 20 now
        // (PREV's 14 with the 30 of the one before it), so the kind is judged then, and named once.
        let named = c.read(SHA, &listed(1_035, 20, 3_000_000), &s).expect("judged at 615 s, past the one comparison");
        assert_eq!((named.sha.as_str(), named.before.as_str()), (SHA, PREV));
        assert_eq!(named.grew, "task.list 0.5000 -> 3.0000 core seconds a call (0.08 cores more)");
        // One line a kind a version: the tick past it says nothing more.
        assert_eq!(c.read(SHA, &listed(1_065, 21, 3_000_000), &s), None);
    }

    #[test]
    fn a_thin_kind_with_zero_calls_in_a_whole_version_keeps_the_prior_count() {
        let s = WatchSettings { sustain_s: 300, cost: CostBars { min_calls: CostBars::MIN_CALLS, ..on().cost }, ..on() };
        let at = |up: u64, pairs: &[(&str, u64, u64)]| Sample { pid: 7, up_s: Some(up), kinds: pairs.iter().map(|(k, n, us)| ((*k).to_owned(), [*n, n * us])).collect(), ..Sample::default() };
        // A: 15 calls (< 20), B: whole with 0 calls of task.list, PREV: whole with 5 (15+5=20), SHA: 20 dearer calls.
        let mut c = CostByKind::default();
        for (v, p) in [("ver-a", &[("task.list", 15, 500_000), ("hook", 500, 1_000)][..]), ("ver-b", &[("hook", 500, 1_000)][..]), (PREV, &[("task.list", 5, 500_000), ("hook", 500, 1_000)][..])] {
            let z: Vec<_> = p.iter().map(|(k, _, us)| (*k, 0, *us)).collect();
            assert_eq!((c.read(v, &at(430, &z), &s), c.read(v, &at(730, p), &s)), (None, None));
        }
        assert_eq!(c.read(SHA, &at(430, &[("task.list", 0, 3_000_000), ("hook", 0, 1_000)]), &s), None);
        let d = c.read(SHA, &at(730, &[("task.list", 20, 3_000_000), ("hook", 500, 1_000)]), &s).expect("ver-a's 15 calls survived zero-call ver-b and pooled with PREV's 5");
        assert!(d.sha == SHA && d.before == PREV && d.grew.contains("task.list 0.5000 -> 3.0000"), "{d:?}");
        // Direct 2-hop: A has 20 calls, PREV runs whole with 0 calls, SHA runs 20 dearer calls.
        let mut c2 = CostByKind::default();
        assert_eq!((c2.read("ver-a", &at(430, &[("task.list", 0, 500_000), ("hook", 0, 1_000)]), &s), c2.read("ver-a", &at(730, &[("task.list", 20, 500_000), ("hook", 500, 1_000)]), &s)), (None, None));
        assert_eq!((c2.read(PREV, &at(430, &[("hook", 0, 1_000)]), &s), c2.read(PREV, &at(730, &[("hook", 500, 1_000)]), &s)), (None, None));
        assert_eq!(c2.read(SHA, &at(430, &[("task.list", 0, 3_000_000), ("hook", 0, 1_000)]), &s), None);
        let d2 = c2.read(SHA, &at(730, &[("task.list", 20, 3_000_000), ("hook", 500, 1_000)]), &s).expect("ver-a's 20 calls survived zero-call PREV");
        assert!(d2.sha == SHA && d2.before == PREV && d2.grew.contains("task.list 0.5000 -> 3.0000"), "{d2:?}");
    }

    #[test]
    fn a_rollback_after_gather_keeps_pure_single_version_counts_for_dearest_and_compare() {
        let s = WatchSettings { sustain_s: 300, cost: CostBars { min_calls: CostBars::MIN_CALLS, ..on().cost }, ..on() };
        let listed = |up: u64, calls: u64, us: u64| Sample { pid: 7, up_s: Some(up), kinds: [("task.list".to_owned(), [calls, calls * us])].into(), ..Sample::default() };
        let mut c = CostByKind::default();
        for (v, n, us) in [("ver-a", 100, 100_000), (PREV, 14, 2_000_000), (SHA, 20, 300_000)] {
            assert_eq!((c.read(v, &listed(430, 0, us), &s), c.read(v, &listed(730, n, us), &s)), (None, None));
        }
        assert_eq!(c.read(PREV, &listed(430, 0, 2_000_000), &s), None);
        assert_eq!(c.now.kinds["task.list"], [14, 28_000_000], "rollback must keep PREV's own counts");
        assert_eq!(c.dearest(PREV).as_deref(), Some("task.list 0.09"), "dearest must not include ver-a's gathered CPU");
        let d = c.read(PREV, &listed(460, 6, 2_000_000), &s).expect("PREV's 2.0 s/call vs SHA's 0.3 s/call must not be diluted by ver-a");
        assert!(d.sha == PREV && d.before == SHA && d.grew.contains("task.list 0.3000 -> 2.0000 core seconds a call"), "{d:?}");
    }

    /// A `follow-state.json` written before the set of judged kinds was read still reads (it carries the one `compared`
    /// flag), and the kinds of that version stand as named: the follower refuses its whole record at one that does not
    /// read, and a kind is named once a version.
    #[test]
    fn a_record_with_the_one_compared_flag_still_reads_and_is_not_named_again() {
        let s = WatchSettings { sustain_s: 300, cost: CostBars { min_calls: CostBars::MIN_CALLS, ..on().cost }, ..on() };
        // The record as the release before this one wrote it: both sides hold 20 calls, the kind is three times dearer, and
        // its one comparison was made (the flag), with no set of judged kinds in it.
        let older = serde_json::json!({"before": {"sha": PREV, "span_s": 615, "kinds": {"task.list": [20, 10_000_000]}},
            "now": {"sha": SHA, "span_s": 615, "kinds": {"task.list": [20, 60_000_000]}, "compared": true}});
        let mut c: CostByKind = serde_json::from_value(older).expect("an old record reads");
        assert_eq!(c.now.kinds["task.list"], [20, 60_000_000], "its counts are read");
        // The kind is dearer, and stands as named by the flag: the tick past it says nothing more.
        let read = |c: &mut CostByKind| c.read(SHA, &Sample { pid: 7, up_s: Some(1_095), kinds: [("task.list".to_owned(), [22, 66_000_000])].into(), ..Sample::default() }, &s);
        assert_eq!(read(&mut c), None, "named once a version, by the flag it was made by");
    }

    /// The next version waits for a judged, clean sample of latency and of errors, not only for the clock.
    #[test]
    fn the_next_version_waits_until_a_sample_was_judged_and_is_clean() {
        let s = on();
        let read = |up: u64, refused: u64| Sample { pid: 7, up_s: Some(up), health: Some(HealthCounts { ops: [("hook".to_owned(), [up * 10 - refused, refused])].into(),
            hook_wall: vec![0, 0, 0, up * 10], ..HealthCounts::default() }), ..Sample::default() };
        let ready = Baseline { p95_ms: Some(1.0), ops: [("hook".to_owned(), [5_000, 0])].into(), ..Baseline::default() };
        for (refused, stands) in [(0, true), (900, false)] {
            let mut w = armed(Some(ready.clone()));
            assert!(holds(&w, &s, 600, 10_599).is_some_and(|why| why.contains("min_interval_s 600")));
            let _ = judge_health(&mut w, &read(421, 0), Some(0.1), 10_421, &s);
            assert!(holds(&w, &s, 600, 10_600).is_some_and(|why| why.contains("never judged")), "a first reading is no sample");
            let _ = judge_health(&mut w, &read(600, refused), Some(0.1), 10_600, &s);
            assert_eq!(holds(&w, &s, 600, 10_600).is_none(), stands, "{refused} refused: {:?}", holds(&w, &s, 600, 10_600));
        }
    }

    #[test]
    fn a_steady_front_passes_when_the_window_runs_out_and_a_busy_one_before_it_stays_open() {
        let s = on();
        let mut w = armed(base(0.2, 4.0));
        let _ = judge(&mut w, at(600, 0.3, 4.0), 10_600, &s);
        assert!(matches!(judge(&mut w, at(900, 0.3, 4.0), 10_900, &s), Verdict::Open(_)));
        assert!(matches!(judge(&mut w, at(1200, 0.3, 4.0), 11_200, &s), Verdict::Passed(l) if l.contains("watch_s 1200")));
    }

    #[test]
    fn a_crash_breaches_a_dark_front_breaches_on_its_second_tick_and_unread_systemd_never_does() {
        let s = on();
        let mut w = armed(None);
        assert!(matches!(judge(&mut w, Ok(Sample { pid: 9, restarts: 1, ..Sample::default() }), 10_100, &s), Verdict::Breach(l) if l.contains("NRestarts 0 -> 1")));
        let mut w = armed(None);
        let dark = || Ok(Sample { pid: 7, cpu_ns: Some(1), ..Sample::default() });
        assert!(matches!(judge(&mut w, dark(), 10_100, &s), Verdict::Open(_)));
        assert!(matches!(judge(&mut w, dark(), 10_400, &s), Verdict::Breach(l) if l.contains("2 watch ticks")));
        let mut w = armed(None);
        assert!(matches!(judge(&mut w, Err("MainPID unread".into()), 10_100, &s), Verdict::Open(l) if l.contains("UNKNOWN")));
        assert!(matches!(judge(&mut w, Err("MainPID unread".into()), 20_000, &s), Verdict::Passed(_)));
    }

    #[test]
    fn only_consecutive_unanswered_ticks_on_one_process_breach() {
        let s = on();
        let dark = |pid| Ok(Sample { pid, ..Sample::default() });
        let mut w = armed(None);
        assert!(matches!(judge(&mut w, dark(7), 10_100, &s), Verdict::Open(_)));
        assert!(matches!(judge(&mut w, Err("MainPID unread".into()), 10_400, &s), Verdict::Open(_)));
        assert!(matches!(judge(&mut w, dark(7), 10_700, &s), Verdict::Open(_)), "UNKNOWN interrupts the streak");
        assert!(matches!(judge(&mut w, dark(8), 11_000, &s), Verdict::Open(_)), "a new PID starts its own streak");
        assert!(matches!(judge(&mut w, dark(8), 11_100, &s), Verdict::Breach(_)));
    }

    #[test]
    fn a_reload_restarts_the_samples_and_baseline_reads_one_process_only() {
        let s = on();
        let mut w = armed(base(0.2, 4.0));
        let _ = judge(&mut w, at(600, 1.5, 4.0), 10_600, &s);
        let moved = Ok(Sample { pid: 8, ..at(700, 1.5, 4.0).expect("sample") });
        assert!(matches!(judge(&mut w, moved, 10_900, &s), Verdict::Open(l) if l.contains("main pid 7 -> 8")));
        let (a, b) = (at(100, 0.5, 2.0).expect("a"), at(160, 0.5, 2.0).expect("b"));
        let got = baseline(&a, &b).expect("rates");
        assert!((got.cores.expect("cores") - 0.5).abs() < 0.01 && (got.calls_per_s.expect("rate") - 2.0).abs() < 0.05, "{got:?}");
        assert_eq!(baseline(&a, &Sample { pid: 8, ..b }), None);
    }

    #[test]
    fn stats_fields_read_only_the_process_systemd_names() {
        let data = serde_json::json!({"pid": 952574, "uptime_s": 437, "totals": {"calls": 2310}});
        assert_eq!(stats_fields(&data, 952574), Some((437, Some(2310))));
        assert_eq!(stats_fields(&data, 1), None);
    }

    fn unit_watch(units: &[&str], floors: &[(&str, f64)]) -> Watch {
        Watch { units: units.iter().map(|u| (*u).to_owned()).collect(), unit_floor: floors.iter().map(|(u, c)| ((*u).to_owned(), Some(*c))).collect(), unit_floor_known: true, 
            ..armed(None) }
    }
    fn ur(cpu_s: f64, up_s: u64) -> UnitReading { UnitReading { cpu_s, up_s, ..UnitReading::default() } }
    fn units(pairs: &[(&str, f64, u64)]) -> BTreeMap<String, Option<UnitReading>> {
        pairs.iter().map(|(u, c, up)| ((*u).to_owned(), Some(ur(*c, *up)))).collect()
    }

    #[test]
    fn a_release_unit_that_burns_past_the_limit_for_the_sustain_span_breaches() {
        let s = WatchSettings { unit_cores_max: 0.8, unit_sustain_s: 300, unit_warm_s: 420, ..on() };
        let mut w = unit_watch(&["fleet-pub.service", "fleet-old.service"], &[("fleet-old.service", 2.0)]);
        // warm-up: up 300 s is inside unit_warm_s 420 s, so nothing is sampled yet.
        let (b, l) = judge_units(&mut w, Some(&units(&[("fleet-pub.service", 360.0, 300), ("fleet-old.service", 10000.0, 5000)])), 10_300, &s);
        assert!(b.is_none() && l.as_deref().is_some_and(|l| l.starts_with("start-up:") && l.contains("sampled 0 unit(s)")), "inside the start-up nothing is sampled: {b:?} {l:?}");
        // first post-warm sample, then a span of 300 s burning 1.0 core/s over the 0.1 floor (0.9 > 0.8): breach.
        let (b, _) = judge_units(&mut w, Some(&units(&[("fleet-pub.service", 720.0, 600), ("fleet-old.service", 10600.0, 5300)])), 10_600, &s);
        assert!(b.is_none(), "one sample cannot span: {b:?}");
        let (b, l) = judge_units(&mut w, Some(&units(&[("fleet-pub.service", 1080.0, 900), ("fleet-old.service", 11200.0, 5600)])), 10_900, &s);
        let why = b.expect("a sustained burn over the limit breaches");
        assert!(why.contains("fleet-pub.service") && why.contains("1.20 cores over 300 s") && why.contains("none: new"), "{why} {l:?}");
        assert!(!why.contains("fleet-old.service"), "a unit up since before the arm is not the release's: {why}");
    }

    /// A burn at a shorter span keeps the watch open; a unit that restarted starts its samples again; an unread units
    /// read or a burning unit inside its warm-up never reverts a release.
    #[test]
    fn a_short_span_pending_and_unread_units_never_revert_a_release() {
        let s = WatchSettings { unit_cores_max: 0.8, unit_sustain_s: 300, unit_warm_s: 420, ..on() };
        let mut w = unit_watch(&["fleet-pub.service"], &[("fleet-pub.service", 0.2)]);
        let _ = judge_units(&mut w, Some(&units(&[("fleet-pub.service", 720.0, 600)])), 10_600, &s);
        let (b, l) = judge_units(&mut w, Some(&units(&[("fleet-pub.service", 900.0, 750)])), 10_750, &s);
        assert!(b.is_none() && l.as_deref().is_some_and(|l| l.contains("not yet for 300 s")), "{b:?} {l:?}");
        // A restart (uptime below the newest sample) clears the samples: the breach reads from the new process's start.
        let (b, l) = judge_units(&mut w, Some(&units(&[("fleet-pub.service", 600.0, 500)])), 10_800, &s);
        assert!(b.is_none() && l.as_deref().is_some_and(|l| l.contains("first sample")), "{b:?} {l:?}");
        assert!(w.unit_points["fleet-pub.service"].len() <= 2);
        // Unread: UNKNOWN, no breach.
        let mut w = unit_watch(&["fleet-pub.service"], &[]);
        let (b, l) = judge_units(&mut w, None, 10_300, &s);
        assert!(b.is_none() && l.as_deref().is_some_and(|l| l.contains("UNKNOWN")), "{b:?} {l:?}");
        // A failed arm read leaves every floor UNKNOWN: the unit is named, and nothing reverts.
        let mut w = unit_watch(&["fleet-pub.service"], &[]);
        w.unit_floor_known = false;
        let _ = judge_units(&mut w, Some(&units(&[("fleet-pub.service", 720.0, 600)])), 10_600, &s);
        let (b, l) = judge_units(&mut w, Some(&units(&[("fleet-pub.service", 1080.0, 900)])), 10_900, &s);
        assert!(b.is_none() && l.as_deref().is_some_and(|l| l.contains("pre-flip cores UNKNOWN for fleet-pub.service") && l.contains("sampled 1 unit(s)")), "{b:?} {l:?}");
        // unit_cores_max 0 judges no release units.
        let off = WatchSettings { unit_cores_max: 0.0, ..s.clone() };
        let mut w = unit_watch(&["fleet-pub.service"], &[]);
        let _ = judge_units(&mut w, Some(&units(&[("fleet-pub.service", 720.0, 600)])), 10_600, &off);
        let (b, _) = judge_units(&mut w, Some(&units(&[("fleet-pub.service", 1080.0, 900)])), 10_900, &off);
        assert!(b.is_none());
    }

    /// The release's units are read from the unit directory the follower owns: a service whose ExecStart or
    /// WorkingDirectory names a release or the estate's live link; a timer or a foreign unit is not one.
    #[test]
    fn release_units_are_the_services_naming_a_release_or_live() {
        let t = std::env::temp_dir().join(format!("release-follow-watch-units-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&t);
        let estate = t.join("estate/runtime");
        let units = t.join("units");
        std::fs::create_dir_all(units.join("fleet-fleetd-current.service.d")).unwrap();
        let put = |name: &str, body: &str| std::fs::write(units.join(name), body).unwrap();
        put("fleet-fabd.service", &format!("[Service]\nWorkingDirectory={}\nExecStart={}/bin/fleetd tick fabd_node\n", estate.join("releases").join(SHA).display(), estate.join("releases").join(SHA).display()));
        put("fleet-fab2.service", &format!("[Service]\nExecStart={}/bin/fleetd tick\n", estate.join("live").display()));
        put("fleet-foreign.service", "[Service]\nExecStart=/usr/bin/true\n");
        put("fleet-pub.timer", &format!("[Timer]\nExecStart={}/bin/fleetd\n", estate.join("live").display()));
        std::fs::write(units.join("fleet-fleetd-current.service.d/30-front.conf"), format!("ExecStart={}/live/bin/fleetd\n", estate.display())).unwrap();
        let got = release_unit_names(&units, &estate);
        assert_eq!(got, vec!["fleet-fab2.service".to_owned(), "fleet-fabd.service".to_owned()], "{got:?}");
        let _ = std::fs::remove_dir_all(&t);
    }

    fn answers(answered: u64, handed_back: u64, unanswered: u64) -> Option<Answers> { Some(Answers { answered, handed_back, unanswered }) }
    fn fr(up: u64, a: Option<Answers>) -> Sample {
        Sample { pid: 7, restarts: 0, cpu_ns: Some(up * 1_000_000), up_s: Some(up), calls: Some(up * 4), answers: a, ..Sample::default() }
    }
    fn answer_watch(base: Option<Baseline>) -> Watch { Watch { baseline: base, ..armed(None) } }
    fn answer_base(share: f64, rate: f64) -> Option<Baseline> {
        Some(Baseline { handback_share: Some(share), unanswered_per_min: Some(rate), ..Baseline::default() })
    }

    #[test]
    fn a_handback_or_unanswered_rate_breach_needs_three_samples_in_a_row() {
        let s = WatchSettings { answer_samples: 3, answer_sample_s: 60, answer_min_calls: 100, answer_x: 2.0, answer_points: 5.0,
            answer_unanswered_per_min: 3.0, ..on() };
        let mut w = answer_watch(answer_base(0.01, 0.5));
        // Mark: 0 answered, 0 handed back, 0 unanswered at up 500.
        let (b, l) = judge_answers(&mut w, &fr(500, answers(0, 0, 0)), &s);
        assert!(b.is_none() && l.is_none(), "{b:?} {l:?}");
        // Sample 1 at up 560: 100 answered, 10 handed back (share 9.1% > limit max(2%, 1%+5%=6%)): streak 1, pending.
        let (b, l) = judge_answers(&mut w, &fr(560, answers(100, 10, 0)), &s);
        assert!(b.is_none() && l.as_deref().is_some_and(|l| l.contains("1 of 3 consecutive samples needed (handback)")), "{b:?} {l:?}");
        // Sample 2 at up 620: 100 answered, 10 handed back again: streak 2.
        let (b, l) = judge_answers(&mut w, &fr(620, answers(200, 20, 0)), &s);
        assert!(b.is_none() && l.as_deref().is_some_and(|l| l.contains("2 of 3")), "{b:?} {l:?}");
        // A clean sample at up 680 (100 answered, 1 handed back: 1% <= 6%) restarts the count.
        let (b, l) = judge_answers(&mut w, &fr(680, answers(300, 21, 0)), &s);
        assert!(b.is_none() && l.is_none(), "{b:?} {l:?}");
        assert_eq!(w.answer_streak, 0);
        // Three breaching samples in a row: the third breaches.
        let _ = judge_answers(&mut w, &fr(740, answers(400, 31, 0)), &s);
        let _ = judge_answers(&mut w, &fr(800, answers(500, 41, 0)), &s);
        let (b, _) = judge_answers(&mut w, &fr(860, answers(600, 51, 0)), &s);
        let why = b.expect("three consecutive handback breaches revert");
        assert!(why.contains("3 consecutive samples (handback)") && why.contains("handback 9.1% of 110 hooks in 60 s"), "{why}");
    }

    /// The unanswered rate breaches past max(3/min, 2x the pre-flip 0.5/min) = 3/min: 4 unanswered in 60 s is 4.0/min,
    /// and one oversized command's single miss (1 unanswered in a busy 60 s interval) reads 0.5/min and never breaches.
    #[test]
    fn an_unanswered_rate_breaches_past_its_floor_and_one_miss_never_does() {
        let s = WatchSettings { answer_samples: 3, answer_sample_s: 60, answer_min_calls: 100, answer_x: 2.0, answer_points: 5.0,
            answer_unanswered_per_min: 3.0, ..on() };
        let mut w = answer_watch(answer_base(0.01, 0.5));
        let _ = judge_answers(&mut w, &fr(500, answers(0, 0, 0)), &s);
        // One unanswered call in a 60 s interval holding 500 answered: 1.0/min <= 3.0/min, a clean sample.
        let (b, l) = judge_answers(&mut w, &fr(560, answers(500, 0, 1)), &s);
        assert!(b.is_none() && l.is_none(), "a single miss never breaches: {b:?} {l:?}");
        assert_eq!(w.answer_streak, 0);
        // 4 unanswered in the next 60 s: 4.0/min > 3.0/min, streak 1.
        let (b, l) = judge_answers(&mut w, &fr(620, answers(1000, 0, 5)), &s);
        assert!(b.is_none() && l.as_deref().is_some_and(|l| l.contains("unanswered")), "{b:?} {l:?}");
        // A rate that is set to 0 judges no rate at all.
        let off = WatchSettings { answer_unanswered_per_min: 0.0, ..s.clone() };
        let mut w2 = answer_watch(answer_base(0.01, 0.5));
        let _ = judge_answers(&mut w2, &fr(500, answers(0, 0, 0)), &off);
        let (b, l) = judge_answers(&mut w2, &fr(560, answers(500, 0, 50)), &off);
        assert!(b.is_none() && l.is_none(), "{b:?} {l:?}");
    }

    /// `full` written without any one of its fields still reads: a release that adds a field meets records without it.
    fn reads_without_any_one_field<T: Serialize + serde::de::DeserializeOwned>(full: &T) {
        let doc = serde_json::to_value(full).unwrap();
        let keys: Vec<String> = doc.as_object().unwrap().keys().cloned().collect();
        assert!(!keys.is_empty());
        for key in keys {
            let mut older = doc.clone();
            older.as_object_mut().unwrap().remove(&key);
            if let Err(e) = serde_json::from_value::<T>(older) { panic!("{} without {key}: {e}", std::any::type_name::<T>()); }
        }
    }

    /// The follower refuses its whole record at one that does not read, so a field the next release adds here would stop
    /// every follower upgraded in the middle of a watch.
    #[test]
    fn a_health_record_from_before_a_field_still_reads() {
        reads_without_any_one_field(&CostByKind::default());
        reads_without_any_one_field(&VersionCost::default());
        reads_without_any_one_field(&HealthCounts::default());
        reads_without_any_one_field(&HealthTrack::default());
        reads_without_any_one_field(&NamedOp::default());
        reads_without_any_one_field(&HealthWatch::default());
        reads_without_any_one_field(&crate::release_follower::OwedPage { why: Some("no lead".into()), ..Default::default() });
    }

    #[test]
    fn the_load_ratio_is_load5_over_every_online_cpu() {
        let stat = "cpu  9 9 9\ncpu0 1 1 1\ncpu1 1 1 1\ncpu7 1 1 1\ncpu8 1 1 1\nintr 5\n";
        assert_eq!(load_ratio("9.00 5.00 1.00 3/900 77\n", stat), Some(1.25));
        assert_eq!(load_ratio("9.00 5.00 1.00 3/900 77\n", "intr 5\n"), None);
        assert_eq!(load_ratio("", stat), None);
    }

    /// A process that restarted (a new pid, or an uptime that went back) re-marks and reads nothing; an unread answers
    /// field is UNKNOWN, never a breach; answers judge at any hub load (no load input is read).
    #[test]
    fn a_restart_remarking_or_unread_answers_never_breach() {
        let s = WatchSettings { answer_samples: 3, answer_sample_s: 60, answer_min_calls: 100, answer_x: 2.0, answer_points: 5.0,
            answer_unanswered_per_min: 3.0, ..on() };
        let mut w = answer_watch(answer_base(0.01, 0.5));
        let _ = judge_answers(&mut w, &fr(500, answers(0, 0, 0)), &s);
        let (b, l) = judge_answers(&mut w, &fr(560, answers(500, 100, 0)), &s);
        assert!(b.is_none() && l.is_some(), "one breaching sample pending: {b:?} {l:?}");
        // The front restarted: up went back to 5 and pid changed. The mark is taken from this reading; nothing is judged.
        let mut moved = fr(5, answers(10, 2, 0)); moved.pid = 8;
        let (b, l) = judge_answers(&mut w, &moved, &s);
        assert!(b.is_none() && l.is_none(), "{b:?} {l:?}");
        assert_eq!(w.answer_streak, 0);
        // Same pid but an unread answers field: UNKNOWN, never a breach.
        let (b, l) = judge_answers(&mut w, &Sample { answers: None, ..fr(100, None) }, &s);
        assert!(b.is_none() && l.as_deref().is_some_and(|l| l.contains("UNKNOWN") || l.contains("unread")), "{b:?} {l:?}");
    }
}
