//! Duty 4's resident watches on duty 5's clock: main's moves in the measured checkout, and what stands still in the landing.
//!
//!   `stand`                  the watch over every landing system of this machine, from its log (stand.rs).
//!   deferred `land`          resolves the measured checkout on the clock's first turn (a git call), never at compose, then
//!                            mounts what reads it; a checkout that does not resolve is tried again, its why said.
//!   source `trunk`           the trunk reflog (`<git common dir>/logs/refs/remotes/origin/main`): each move of main with its
//!                            commits, for the readers of `Land`.
//!   tick `trunk-fetch`       every 600 s: brings the trunk ref up to date, so the reflog moves.
//!   pass `landmeter`         every 120 s: what main's new commits close or name on the task rows, the rows of
//!                            dead seats, and the bands of `fleet land meter` (land/lander/meter.rs).
//!   `past`                   in `stand`: a push past a landing engine, told in its project's room (past.rs).
//!   `requests`               in `stand`: red checks of the customer on a request that a person merges, told to its author (requests.rs).

mod lane_reds;
pub mod lands;
mod lints;
mod past;
pub(crate) mod requests;
pub mod stand;

use fleetd_bones::clock::{hold, Body, Ctx, Input, Mount, Outcome};
use fleetd_bones::kernel::secs;
use fleetd_bones::land_passes::{lands_apply, LandEvent, LandsState};
use fleetd_bones::{Bones, Mounter};
use fleetd_infra::refcheck::valid_full_ref;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const DEFERRED_LAND: &str = "timer:kernel:deferred:land";
pub const SOURCE: &str = "timer:kernel:source:trunk";
pub const FETCH: &str = "timer:kernel:tick:trunk-fetch";
const METER: &str = "timer:pass:landmeter";
const ZERO: &str = "0000000000000000000000000000000000000000";
const DAY: f64 = 86_400.0;

/// The land meter's pass interval in seconds: how often the kernel folds main's moves into the land view. The one place
/// this number stands; duty.rs's landproj reader prints it, and this watch's landmeter pass runs on it.
pub(crate) const METER_EVERY_S: i64 = 120;

/// A keyed machine DM: (seat, text, key) (the front binds duty 9's, as `fleetd_bones::bnw::Tell`).
pub type Tell = fleetd_bones::bnw::Tell;
/// The owner push (duty 14's Notifier): (text) -> whether a channel took it.
pub type Push = Arc<dyn Fn(&str) -> bool + Send + Sync>;
/// `git fetch` of the trunk ref in the measured checkout: (repo, ref, timeout s).
pub type Fetch = Arc<dyn Fn(&Path, &str, u64) -> Result<(), String> + Send + Sync>;

/// The land meter's pass at a checkout and an instant (`LandDuty::meter_pass`): None, or why it did not keep or publish.
pub type MeterPass = Arc<dyn Fn(&Path, f64) -> Option<String> + Send + Sync>;

/// The doors these watches act through, bound by the front.
#[derive(Clone)]
pub struct Binds {
    pub tell: Tell,
    pub push: Push,
    /// Signs what goes to a standing land process. None: nothing here signs, and nobody looks whether it could.
    pub seal: Option<Arc<crate::land::stand::Seal>>,
    pub fetch: Fetch,
    /// None mounts no `pass:landmeter`.
    pub meter: Option<MeterPass>,
    pub fleet_home: PathBuf,
    pub fab_home: PathBuf,
    /// The release tree this process runs from; its manifest names the measured checkout when no setting does.
    pub release_root: Option<PathBuf>,
}

/// The `fab` an ask runs: the estate's settings name it (`forge.fab_cli`, the key `fleet utilization` reads), else the client on the PATH.
pub fn fab_cli_name(global: &Path) -> String {
    // fail-open-allow: a home with no settings reads the client on the PATH, as every call here read it before.
    std::fs::read(global.join("settings.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .and_then(|doc| doc.get("forge.fab_cli").and_then(serde_json::Value::as_str).map(str::to_owned))
        .unwrap_or_else(|| "fab".to_owned())
}

/// One `fab` call from a checkout: (the `fab` [fab_cli_name], checkout, words) -> its stdout when it exited 0, else None.
/// The watch's and the front's one bounded call into fabd (a job's log, a job list).
pub fn fab_cli(name: &str, repo: &Path, words: &[&str]) -> Option<String> {
    let mut cmd = std::process::Command::new(name);
    cmd.args(words).current_dir(repo);
    let bound = std::time::Duration::from_secs(90);
    let got = fleetd_infra::child::capped(&mut cmd, None, bound, 64 << 20).ok()?;
    (got.finished() && got.code() == Some(0)).then(|| String::from_utf8_lossy(&got.out).into_owned())
}

/// The settings these watches read, each with the default its catalog ships.
#[derive(Clone)]
pub struct Conf {
    pub retain_s: f64,
    pub read_timeout_s: u64,
    pub measured: Option<String>,
    pub trunk_ref: String,
    pub git_timeout_s: u64,
    /// `bones.keeper_lag.enabled`: whether this machine fetches the trunk (off on a node).
    pub fetches: bool,
    pub fetch_every_s: f64,
    /// land.left_after_s: so long may a refused change lie before somebody but its author hears of it.
    pub left_after_s: f64,
    /// `land.not_tested_landings`: non-undo landings past the last ended whole round before main reads NOT TESTED, once the oldest is over 30 min old.
    pub not_tested_landings: usize,
    /// `land.not_tested_after_s`: seconds after the first untested landing before main reads NOT TESTED.
    pub not_tested_after_s: f64,
    pub meter_every_s: f64,
    pub main_watch_enabled: bool,
    /// (seat, path glob) pairs, from `seat=glob` words.
    pub main_watch_seat_paths: Vec<(String, String)>,
    pub bars_half_min: f64,
    /// `main_watch.bars_nine_min`: the same, for nine of ten.
    pub bars_nine_min: f64,
    /// `main_watch.bars_no_red_pct`: the bar the share of minutes with no red test on main is measured against.
    pub bars_no_red_pct: f64,
    /// `main_watch.bars_spells`: the bar red spells over 15 minutes are measured against.
    pub bars_spells: u64,
    /// Where the next read comes from; None (`Conf::read`) keeps the values as given.
    live: Option<fleetd_bones::settings::Live>,
}

impl Conf {
    pub fn live(live: fleetd_bones::settings::Live) -> Conf {
        let settings = live.now();
        Conf { live: Some(live), ..Conf::read(&|k| settings.raw(k).cloned()) }
    }

    /// The settings now. The checkout they name is not followed: `Where` is resolved once, and every fold here is of it.
    pub fn now(&self) -> Conf {
        self.live.clone().map_or_else(|| self.clone(), Conf::live)
    }

    fn refresh(&mut self) {
        *self = self.now();
    }

    pub fn not_tested_bar(&self) -> stand::NotTestedBar {
        stand::NotTestedBar { max_landings: self.not_tested_landings, max_age_s: self.not_tested_after_s }
    }

    pub fn bars(&self) -> stand::MainBars {
        stand::MainBars { half_min: self.bars_half_min, nine_min: self.bars_nine_min, no_red_pct: self.bars_no_red_pct, spells: self.bars_spells }
    }

    pub fn read(raw: &dyn Fn(&str) -> Option<Value>) -> Conf {
        let flag = |k: &str, d: bool| raw(k).and_then(|v| v.as_bool()).unwrap_or(d);
        let named = |k: &str| raw(k).and_then(|v| v.as_str().map(str::trim).map(str::to_owned)).filter(|s| !s.is_empty());
        let words = |k: &str, d: &[&str]| -> Vec<String> {
            match raw(k) {
                Some(Value::Array(items)) => items.iter().filter_map(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned).collect(),
                Some(Value::String(s)) => s.split_whitespace().map(str::to_owned).collect(),
                _ => d.iter().map(|s| (*s).to_owned()).collect(),
            }
        };
        /// Days a closed landing obligation stays listed before pruning.
        const RETAIN_DAYS: f64 = 7.0;
        /// Bounded read timeout in seconds for landing watch queries.
        const READ_TIMEOUT_S: u64 = 60;
        /// Seconds a refused change may sit before someone besides its author is told.
        const LAND_LEFT_AFTER_S: f64 = 3600.0;
        const FETCH_EVERY_S: f64 = 600.0;
        const NOT_TESTED_LANDINGS: usize = 20;
        const NOT_TESTED_AFTER_S: f64 = 7200.0;
        const BARS_HALF_MIN: f64 = 3.0;
        const BARS_NINE_MIN: f64 = 8.0;
        const BARS_NO_RED_PCT: f64 = 90.0;
        const BARS_SPELLS: u64 = 3;
        const GIT_TIMEOUT_S: u64 = 60;
        Conf {
            retain_s: RETAIN_DAYS * DAY,
            read_timeout_s: READ_TIMEOUT_S,
            measured: named("land.meter.repo").or_else(|| named("keeper_lag.repo")),
            trunk_ref: "refs/remotes/origin/main".to_owned(),
            git_timeout_s: GIT_TIMEOUT_S,
            fetches: flag("bones.keeper_lag.enabled", true),
            fetch_every_s: FETCH_EVERY_S,
            left_after_s: LAND_LEFT_AFTER_S,
            not_tested_landings: NOT_TESTED_LANDINGS,
            not_tested_after_s: NOT_TESTED_AFTER_S,
            meter_every_s: METER_EVERY_S as f64,
            main_watch_enabled: flag("main_watch.enabled", true),
            main_watch_seat_paths: words("main_watch.seat_paths", &[]).iter()
                .filter_map(|w| w.split_once('=')).filter(|(s, g)| !s.is_empty() && !g.is_empty())
                .map(|(s, g)| (s.to_owned(), g.to_owned())).collect(),
            bars_half_min: BARS_HALF_MIN,
            bars_nine_min: BARS_NINE_MIN,
            bars_no_red_pct: BARS_NO_RED_PCT,
            bars_spells: BARS_SPELLS,
            live: None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Where {
    pub repo: PathBuf,
    pub trunk_ref: String,
    pub reflog: PathBuf,
    /// `<fab home>/<project>/.state` of this checkout.
    pub state: PathBuf,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum TrunkRead {
    #[default]
    Never,
    Read,
    Absent,
    Unreadable(String),
}

/// Main's moves as its reflog tells them, for every job and view here.
#[derive(Default)]
pub struct Land {
    /// The settings `measured` reads its git bound from at each call; None in a fold no watch mounted.
    live: Option<fleetd_bones::settings::Live>,
    pub where_: Option<Where>,
    /// Why the checkout did not resolve, or the reflog did not read; None while they read.
    pub why: Option<String>,
    pub trunk_read: TrunkRead,
    trunk_tail: Option<fleetd_bones::loops::FileTail>,
    pub current_tip: Option<String>,
    pub lands: LandsState,
}

pub type Held = Arc<Mutex<Land>>;

/// One line of the reflog: from, to, and when.
fn parse_reflog(line: &str) -> Option<(String, String, f64)> {
    let words: Vec<&str> = line.split_once('\t').map_or(line, |(head, _)| head).split_whitespace().collect();
    if words.len() < 4 || words[0].len() != 40 || words[1].len() != 40 {
        return None;
    }
    let at: i64 = words[words.len() - 2].parse().ok()?;
    Some((words[0].into(), words[1].into(), at as f64))
}

impl Land {
    /// The newest release flip the follower records, folded as `release.flipped` is. An unread follower state is named
    /// and changes nothing.
    pub fn read_release(&mut self, global: &Path) -> Result<(), fleetd_infra::reading::Unread> {
        let state = fleetd_release::release_follower::estate_root(global).join(fleetd_infra::release_flips::STATE);
        if let Some(flip) = fleetd_infra::release_flips::read(&state)?.pop() {
            if self.lands.flip.as_ref().is_none_or(|f| flip.at > f.last) {
                lands_apply(&mut self.lands, LandEvent::ReleaseFlipped { commit: flip.commit, at: flip.at, action: Some("follow".into()) });
            }
        }
        Ok(())
    }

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
            let Some((old, new, at)) = parse_reflog(&line) else {
                self.current_tip = None;
                continue;
            };
            let tip = (new != ZERO).then(|| new.clone());
            moved |= tip != self.current_tip;
            self.current_tip = tip;
            if at >= now - retain_s && old != ZERO && new != ZERO && old != new {
                moves.push((old, new, at));
            }
        }
        let pairs: Vec<(String, String)> = moves.iter().map(|(old, new, _)| (old.clone(), new.clone())).collect();
        for ((_, new, at), commits) in moves.iter().zip(lands::moves_commits(&w.repo, &pairs, timeout_s)) {
            lands_apply(&mut self.lands, LandEvent::Pushed {
                key: format!("{new}@{}", *at as i64),
                at: *at,
                observed_at: now,
                new: new.clone(),
                ref_name: Some(w.trunk_ref.clone()),
                commits,
            });
            moved = true;
        }
        moved
    }
}

/// The source job: the trunk reflog, folded into `Land`.
struct Source {
    land: Held,
    conf: Conf,
}

impl Body for Source {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        self.conf.refresh();
        let now = secs(ctx.now);
        let mut l = hold(&self.land);
        let Some(w) = l.where_.clone() else { return Outcome::Unchanged };
        if l.read_trunk(&w, now, self.conf.retain_s, self.conf.read_timeout_s) { Outcome::Changed } else { Outcome::Unchanged }
    }
}

/// The trunk fetch tick.
struct FetchTick {
    land: Held,
    conf: Conf,
    binds: Binds,
}

impl Body for FetchTick {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        self.conf.refresh();
        ctx.wake_in(crate::safe_duration_secs(self.conf.fetch_every_s));
        if !self.conf.fetches {
            return Outcome::Unchanged;
        }
        let Some(w) = hold(&self.land).where_.clone() else { return Outcome::Unchanged };
        match (self.binds.fetch)(&w.repo, &w.trunk_ref, self.conf.git_timeout_s) {
            Ok(()) => Outcome::Unchanged,
            Err(why) => Outcome::Failed(why),
        }
    }
}

/// The land meter's clock pass: the one that acts on the task rows.
struct MeterTick {
    land: Held,
    conf: Conf,
    meter: MeterPass,
}

impl Body for MeterTick {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        self.conf.refresh();
        ctx.wake_in(crate::safe_duration_secs(self.conf.meter_every_s));
        let Some(w) = hold(&self.land).where_.clone() else { return Outcome::Unchanged };
        (self.meter)(&w.repo, secs(ctx.now)).map_or(Outcome::Changed, Outcome::Failed)
    }
}

pub fn resolve(conf: &Conf, binds: &Binds) -> Result<Where, String> {
    let named = conf.measured.clone().map(PathBuf::from).or_else(|| {
        let root = binds.release_root.as_ref()?;
        let doc: Value = serde_json::from_slice(&fleetd_infra::fs::read_regular(&root.join("artifact-manifest.json")).ok()?).ok()?;
        doc.get("home_repo").and_then(Value::as_str).filter(|h| !h.is_empty()).map(PathBuf::from)
    });
    let repo = named.or_else(|| binds.release_root.clone()).ok_or("no measured checkout: land.meter.repo and keeper_lag.repo are empty and no release root names its home repo")?;
    let missing = || format!("no git checkout at {} (land.meter.repo, keeper_lag.repo)", repo.display());
    crate::land::shared::checkout_root(&repo).ok_or_else(missing)?;
    let top = crate::land::shared::project_root(&repo);
    let common = crate::land::shared::common_gitdir(&top).ok_or_else(missing)?;
    let landfast = crate::land::shared::state_dir_path(&binds.fab_home, &binds.fleet_home, &top);
    let state = landfast.parent().map(Path::to_path_buf).unwrap_or_else(|| landfast.clone());
    if !valid_full_ref(&conf.trunk_ref) {
        return Err(format!("invalid trunk ref: {:?}", conf.trunk_ref));
    }
    Ok(Where {
        reflog: common.join("logs").join(&conf.trunk_ref),
        trunk_ref: conf.trunk_ref.clone(),
        state,
        repo: top,
    })
}

/// The deferred resolve: the first run finds the checkout and mounts its jobs, then retires. One that does not resolve says
/// why and is tried again when the settings that name the checkout move.
struct Deferred {
    land: Held,
    /// Whether its jobs are mounted (at compose, when the checkout resolved there).
    mounted: bool,
    conf: Conf,
    binds: Binds,
    mounter: Mounter,
}

impl Body for Deferred {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        if self.mounted {
            ctx.retire();
            return Outcome::Unchanged;
        }
        self.conf.refresh();
        let found = hold(&self.land).where_.clone();
        let w = match found.map_or_else(|| resolve(&self.conf, &self.binds), Ok) {
            Ok(w) => w,
            Err(why) => {
                hold(&self.land).why = Some(why.clone());
                return Outcome::Failed(why);
            }
        };
        hold(&self.land).where_ = Some(w.clone());
        match mount_land(&self.mounter, &self.land, &self.conf, &self.binds, &w) {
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
    m.mount(SOURCE, Mount { inputs: vec![Input::File(w.reflog.clone())], due_in: None, at_start: true, doc: "main's moves, from the trunk reflog".into(), body: Box::new(source) })?;
    let fetch = FetchTick { land: Arc::clone(land), conf: conf.clone(), binds: binds.clone() };
    if let Some(meter) = binds.meter.clone() {
        let tick = MeterTick { land: Arc::clone(land), conf: conf.clone(), meter };
        let doc = "every 120 s: the task rows main's new commits close, the rows of dead seats, the land meter's bands".into();
        m.mount(METER, Mount { inputs: vec![Input::Job(SOURCE.into())], due_in: Some(Duration::ZERO), at_start: false, doc, body: Box::new(tick) })?;
    }
    m.mount(FETCH, Mount { inputs: Vec::new(), due_in: Some(Duration::ZERO), at_start: false, doc: "fetch the trunk ref every 600 s".into(), body: Box::new(fetch) })
}

/// Mount every duty 4 watch on `bones`: the watch over the landing systems, which reads no checkout, then what follows the
/// measured one. A checkout that resolves now has its jobs mounted now (a file read, no process); one that does not is the
/// deferred resolve's to find, when the settings that name it move. The room door is for a push past an engine.
pub fn mount(bones: &Bones, binds: Binds, stands: &stand::Held, room: Option<Arc<dyn crate::land::ports::RoomPost>>) -> Result<Held, String> {
    let conf = Conf::live(bones.live());
    stand::mount(bones, stands, &conf, &binds, room)?;
    let land: Held = Arc::new(Mutex::new(Land { live: Some(bones.live()), ..Land::default() }));
    lands::mount(bones, &land)?;
    let found = resolve(&conf, &binds);
    let mounted = match &found {
        Ok(w) => {
            hold(&land).where_ = Some(w.clone());
            mount_land(&bones.mounter(), &land, &conf, &binds, w)?;
            true
        }
        Err(why) => {
            hold(&land).why = Some(why.clone());
            false
        }
    };
    let deferred = Deferred { land: Arc::clone(&land), mounted, conf, binds, mounter: bones.mounter() };
    let inputs = vec![Input::File(bones.state_root().join("settings.json"))];
    bones.mount(DEFERRED_LAND, Mount { inputs, due_in: None, at_start: true, doc: "resolve the measured checkout, then mount main's moves and the trunk fetch".into(), body: Box::new(deferred) })?;
    Ok(land)
}

/// The measured checkout as duty 5's self-healing reads it (`fleetd_bones::Bones::bind_measured`), from this fold's
/// resolution at each call; Err while it has not resolved.
pub fn measured(land: &Held, binds: &Binds) -> fleetd_bones::land_passes::Measured {
    let (land, release_root) = (Arc::clone(land), binds.release_root.clone());
    Arc::new(move || {
        let l = hold(&land);
        let Some(w) = l.where_.clone() else { return Err(l.why.clone().unwrap_or_else(|| "the measured checkout has not resolved".into())) };
        let conf = l.live.clone().map_or_else(|| Conf::read(&|_| None), Conf::live);
        let release = release_root.as_deref().and_then(Path::file_name).and_then(|n| n.to_str()).filter(|n| n.len() == 40 && n.bytes().all(|b| b.is_ascii_hexdigit()));
        let (repo, timeout) = (w.repo.clone(), Duration::from_secs(conf.read_timeout_s));
        Ok(fleetd_bones::land_passes::Checkout {
            present_ref: release.map_or_else(|| w.trunk_ref.clone(), str::to_owned),
            repo: w.repo,
            trunk_ref: w.trunk_ref,
            git: Arc::new(move |args: &[&str]| {
                let ran = crate::land::git::run(&repo, args, timeout, &[]);
                Ok(fleetd_bones::land_passes::GitAnswer { code: ran.code, out: ran.out, err: ran.err })
            }),
        })
    })
}

/// The escalation seat (`tasks.trunk_keeper.escalation_seat`, fab), read at each use through the same
/// `Product::fab` resolver `fab settings get` answers with: the project's own override when it names one, else the
/// host's — the seat the command prints for `--project`. `project` is the project a tell is about; None reads the
/// host's alone. None names nobody; a settings file that does not read is every default, the land's rule.
pub fn escalation(fleet_home: &Path, fab_home: &Path, project: Option<&str>) -> Option<String> {
    use fleetd_store::settings::{catalog::Catalog, products::Product};
    let fab = Product::fab(fab_home, Some(&fleet_home.join("_global")), Catalog::shipped_fab_arc());
    let (v, _) = fab.lookup(crate::escalation::KEY, project)?;
    let seat = v.as_str()?.trim();
    (!seat.is_empty()).then(|| seat.to_owned())
}

fn ref_sha(repo: &Path, common: Option<&Path>, full_ref: &str, timeout: Duration) -> Option<String> {
    if let Some(dir) = common {
        if let Some(sha) = fleetd_infra::revlist_cache::resolve_ref_sha_no_spawn(dir, full_ref) {
            return Some(sha);
        }
    }
    let spec = format!("{full_ref}^{{commit}}");
    let r = crate::land::git::run(repo, &["rev-parse", "--verify", "-q", "--end-of-options", &spec], timeout, &[]);
    r.ok().then(|| r.out.trim().to_owned()).filter(|s| !s.is_empty())
}

/// Bring a `refs/remotes/<remote>/<branch>` ref up to date, with no repo upkeep.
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
    let deadline = Instant::now() + Duration::from_secs(timeout_s.max(1));
    let left = || deadline.saturating_duration_since(Instant::now());
    // A checkout that names no such remote has nothing to fetch: the pass does nothing, and says so once. A remote that
    // is named and does not answer stays a failure below.
    let named = crate::land::git::run(repo, &["remote"], left().max(Duration::from_secs(1)), &[]);
    if named.ok() && !named.out.lines().any(|line| line.trim() == remote) {
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| eprintln!("fleetd: trunk-fetch is off: {} has no remote {remote:?}", repo.display()));
        return Ok(());
    }
    let common = fleetd_infra::revlist_cache::gitdirs_no_spawn(repo).map(|(_, c)| c).or_else(|| {
        let r = crate::land::git::run(
            repo,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
            left().min(Duration::from_secs(10)).max(Duration::from_secs(1)),
            &[],
        );
        r.ok().then(|| PathBuf::from(r.out.trim())).filter(|p| !p.as_os_str().is_empty())
    });
    let _turn = match common.as_deref() {
        Some(dir) => Some(
            fleetd_infra::fs::LockGuard::exclusive_until(
                &dir.join("fleet-trunk-fetch.lock"),
                deadline,
                Duration::from_millis(100),
            )
            .map_err(|e| format!("git fetch: another fetch did not end: {e}"))?,
        ),
        None => None,
    };
    let read_timeout = Duration::from_secs(10);
    let before = ref_sha(repo, common.as_deref(), trunk_ref, read_timeout);
    let spec = format!("+refs/heads/{branch}:{trunk_ref}");
    let args = ["-c", "maintenance.auto=false", "-c", "gc.auto=0", "fetch", "--quiet", "--end-of-options", remote, &spec];
    fleetd_infra::trunk::past_other_fetches(
        || {
            let rem = left();
            if rem.is_zero() {
                return Err("git fetch: no time was left for the fetch".to_owned());
            }
            let r = crate::land::git::run(repo, &args, rem, &[]);
            if r.ok() { Ok(()) } else { Err(format!("git fetch: {}", r.said(200))) }
        },
        || {
            let after = ref_sha(repo, common.as_deref(), trunk_ref, read_timeout);
            after.is_some() && after != before
        },
        Some(deadline),
    )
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
        let repo_path = repo.to_str().unwrap();
        let bare = git_fetch(&repo, "refs/remotes/origin/main", 10);
        run_git(&["-C", repo_path, "remote", "add", "origin", "/nowhere.git"]);
        let silent = git_fetch(&repo, "refs/remotes/origin/main", 10);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(bare, Ok(()), "no origin is nothing to fetch");
        assert!(silent.is_err(), "an origin that does not answer stays a fault");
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
            seal: None,
            fetch: Arc::new(|_, _, _| Ok(())),
            meter: None,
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

    #[test]
    fn git_fetch_counts_concurrent_ref_advance_as_ok() {
        let dir = std::env::temp_dir().join(format!("fleetd-gates-watch-race-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (home, new) = fleetd_infra::trunk::beaten_clone(&dir);
        let got = git_fetch(&home, "refs/remotes/origin/main", 30);
        let now_ref = run_git(&["-C", home.to_str().unwrap(), "rev-parse", "refs/remotes/origin/main"]);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(got, Ok(()), "concurrent fetch advancing refs/remotes/origin/main must count as Ok");
        assert_eq!(now_ref, new);
    }
}
