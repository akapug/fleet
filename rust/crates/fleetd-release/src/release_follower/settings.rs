//! The channel's settings: `ReleaseFollowerSettings`, the lag page, the catalog keys and their defaults, and the estate/unit-name readers.

use super::{ESTATE_ROOT_DEFAULT, TICK_S};
use crate::release_follow_outputs::OutputsSettings;
use crate::release_follow_watch::WatchSettings;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// The channel's settings (catalog keys `release.follow.*`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReleaseFollowerSettings {
    pub enabled: bool,
    pub estate_root: PathBuf,
    pub repo: PathBuf,
    pub front_unit: String,
    /// The channel word (`release.follow.channel`).
    #[serde(default = "shipped_channel")]
    pub channel: String,
    pub unit_dir: PathBuf,
    /// Fleet global directory for the route timer writer, present only after the operator has transferred ownership.
    #[serde(default)]
    pub route_unit_global: Option<PathBuf>,
    pub scratch: PathBuf,
    pub min_behind: u64,
    pub quiet_s: u64,
    pub min_interval_s: u64,
    /// Commits the candidate runs ahead of live that flip it inside min_interval_s (`release.follow.flip_at_behind`;
    /// 0 never): pacing by backlog, not only by the clock.
    pub flip_at_behind: u64,
    /// The daily quiet window (`quiet_start` / `quiet_end`, "HH:MM" on the
    /// host's local wall clock — the zone time.localtime reads, fleetd_infra Zone::local; the hub runs
    /// America/Los_Angeles) inside which [`choose`] starts no ordinary flip: a guaranteed swap-free leg each night
    /// for memory-leak measurement. Empty or equal ends are no window (off by default); a start past the end is an
    /// overnight window (23:00-02:00). A cure (break glass) passes it, as it passes quiet_s
    /// and min_interval_s; a flip already in progress is never killed — the window gates only the decision to
    /// start one. An unparseable end reads as no window, never as midnight.
    #[serde(default)]
    pub quiet_start: String,
    #[serde(default)]
    pub quiet_end: String,
    pub canary_s: u64,
    /// The settings file of the project's landing: it names the log that says when each
    /// commit came to main.
    pub land_settings: PathBuf,
    /// How long a recorded break-glass intent stays owed to the follower (`release.follow.breakglass_ttl_s`).
    pub breakglass_ttl_s: u64,
    pub client_root: PathBuf,
    /// The hub's bin dir (`release.follow.hub_bin_dir`, ~/.local/bin) and the entries in it the follower owns
    /// (`release.follow.hub_bin_names`, fleet lab fab): each green flip points them at `live/entry-points/<name>`.
    pub hub_bin_dir: PathBuf,
    pub hub_bin_names: Vec<String>,
    /// The socket every seat's hook dials (`release.follow.hook_sock`): a release's client is certified through it
    /// before `live` moves onto that release.
    pub hook_sock: PathBuf,
    /// The front's own readiness record lives here, not beside arbitrary hook socket overrides.
    pub front_state_root: PathBuf,
    /// The post-flip watch and its revert arm (`release.follow.watch_*`, crate::release_follow_watch); off when absent.
    #[serde(default = "WatchSettings::off")]
    pub watch: WatchSettings,
    /// The least measured core speed the release build asks fab for (`release.build_min_core_speed`, fab catalog, read
    /// by [`build_min_core_speed`]); 0 asks none.
    #[serde(default = "default_build_min_core_speed")]
    pub build_min_core_speed: f64,
    /// Elastic lower bound shared by the watch pre-build and the foreground build.
    #[serde(default = "default_build_min_cores")]
    pub build_min_cores: u64,
    /// The release build's `--strict WHY` (`release.follow.build_strict`): it makes build_min_cores a need fab's grant
    /// mover never trims under (fleetd-fab grant_release::movable_least); empty sends no --strict.
    #[serde(default = "default_build_strict")]
    pub build_strict: String,
    /// Fab's class for the release build (`release.follow.build_priority`): normal gives the land reserve back to a
    /// train that asks (fleetd-fab reserves), p0 keeps what it was placed on.
    #[serde(default = "default_build_priority")]
    pub build_priority: String,
    /// The nodes the release build would rather not run on, a wish; none when absent.
    #[serde(default)]
    pub build_avoid_hosts: String,
    /// Shared by the end-of-tick check and the build-wait timer (releaselag.rs; fab catalog `release.lag_*`).
    #[serde(default)]
    pub lag: LagPage,
    /// While the post-flip watch holds an ordinary follow, submit the current main tip's fab release build as a cache
    /// (no stage, no swap, no link move, no canary; `quiet_s` and `min_interval_s` still hold the flip itself) so the
    /// flip after the watch replays a finished build (`release.follow.prebuild_during_watch`).
    #[serde(default = "prebuild_default")]
    pub prebuild_during_watch: bool,
    /// How much older than main's tip a commit may be that the watch's pre-build takes instead, because the landing engine
    /// listed its tests and none are red ([`listed_head`]); 0 takes the tip.
    #[serde(default)]
    pub listed_reach_s: u64,
    /// So many tests that went red in what a release brings keep it from going live (`release.follow.stop_reds`,
    /// [`red_in`]); 0 asks nothing.
    #[serde(default)]
    pub stop_reds: u64,
    /// So many tests that a landing in it brought itself, red and never green since, keep a release from going live as well
    /// (`release.follow.stop_new_reds`, [`red_in`]); 0 asks nothing.
    #[serde(default)]
    pub stop_new_reds: u64,
    /// How many commits before a pick that is kept back so are asked in its place (`release.follow.stop_reds_heads`,
    /// [`older_head`]); 0 asks none.
    #[serde(default)]
    pub stop_reds_heads: u64,
    /// The fleet global dir whose seat config the release selected by every green flip converges with its own binary
    /// ([`converge_homes`]: hook rows, agy's shared hooks file, skills links, role recipes, guides and harness keys); None
    /// converges nothing.
    #[serde(default)]
    pub hook_homes: Option<PathBuf>,
    /// The land lead every page goes to: land.red_cap.lead, else release.lag_page_seat.
    #[serde(default)]
    pub page_seat: String,
    /// The project's chat room (resolved from land_lead / land.red_cap.room / project name) for timer first-run failure notices.
    #[serde(default)]
    pub project_room: String,
    /// Measure a release's cost beside the one before it on fab once its watch read it dearer or could not judge its cost
    /// (`release.follow.cost_cleanroom`, crate::release_follow_cost): advice in the follow line; off when absent.
    #[serde(default)]
    pub cost_cleanroom: bool,
    /// While a row holds every version of main back, its newest sound commit is rehearsed on fab at most once in so many seconds
    /// (`hold_rehearsal_s`, 7200 s, [`rehearse_held`]); 0 is off, as when absent.
    #[serde(default)]
    pub hold_rehearsal_s: u64,
    /// The fetched build folders in `scratch` a settled tick leaves (`release.follow.keep_outputs`, crate::release_follow_outputs).
    #[serde(default = "OutputsSettings::off")]
    pub outputs: OutputsSettings,
    /// Keep a release of a live version ready to put into a box, built at most once in so many seconds
    /// (`release.follow.ready_every_s`, crate::release_follow_ready); 0 is off, as when absent.
    #[serde(default)]
    pub ready_every_s: u64,
    /// Staging proofs of live releases started in any 24 h (`release.follow.release_proof_per_day`, crate::release_follow_proof); 0 is off, as when absent.
    #[serde(default)]
    pub release_proof_per_day: u64,
    /// The fab home the cost measurement runs under (crate::release_follow_cost); None reads the process's `$FAB_HOME`.
    #[serde(default)]
    pub fab_home: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LagPage {
    pub seat: String,
    pub page_after_s: u64,
    /// The settings ledger that says who turned the follower off, and why.
    #[serde(default)]
    pub ledger: PathBuf,
    /// Why these pages came to the lead: the seat that holds `layer:release` cannot answer (fleetd-bones holder.rs).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub why: String,
}

impl LagPage {
    pub const DEFAULT_PAGE_AFTER_S: u64 = 5400;

    /// A page's body, with why it came to this seat.
    pub(super) fn said(&self, body: &str) -> String {
        if self.why.is_empty() { body.to_owned() } else { format!("{body} {}", self.why) }
    }

    /// The lag bounds for this follower: its own wait is the longer of its quiet window and its flip spacing, plus one
    /// timer tick ([`TICK_S`]); `page_after_s` is the time bar ([`lag_bar`]).
    pub fn settings(&self, s: &ReleaseFollowerSettings, page_after_s: u64) -> crate::releaselag::LagSettings {
        crate::releaselag::LagSettings { lag_page_after_secs: page_after_s, min_interval_secs: s.min_interval_s.max(s.quiet_s), follower_tick_secs: TICK_S }
    }
}

impl Default for LagPage {
    fn default() -> Self {
        Self { seat: String::new(), page_after_s: Self::DEFAULT_PAGE_AFTER_S, ledger: PathBuf::new(), why: String::new() }
    }
}

fn fab_setting(fab_home: Option<&Path>, global: &Path, key: &str) -> Option<serde_json::Value> {
    use fleetd_store::settings::{catalog::Catalog, products::Product};
    Product::fab(fab_home?, Some(global), Catalog::shipped_fab())
        .lookup(key, None)
        .and_then(|(v, _)| serde_json::from_str::<serde_json::Value>(&fleetd_infra::pyjson::dumps(&v)).ok())
}

/// The release-lag page's settings from the fab catalog; with no fab home, or a value of the wrong type, the defaults.
pub fn lag_page(fab_home: Option<&Path>, global: &Path) -> LagPage {
    let d = LagPage::default();
    LagPage {
        seat: fab_setting(fab_home, global, "release.lag_page_seat").and_then(|v| v.as_str().map(|t| t.trim().to_owned())).unwrap_or_default(),
        page_after_s: fab_setting(fab_home, global, "release.lag_page_after_s").and_then(|v| v.as_u64()).unwrap_or(d.page_after_s),
        ledger: global.join("settings-changes.jsonl"),
        why: String::new(),
    }
}

pub const BUILD_MIN_CORES_DEFAULT: u64 = 8;
fn default_build_min_cores() -> u64 { BUILD_MIN_CORES_DEFAULT }
/// `release.follow.build_strict`'s shipped default (fleetd-store shipped_fleet.json holds the same words).
pub const BUILD_STRICT_DEFAULT: &str = "a release build's least is its need: cargo's single-threaded resolve and link phases read idle to the grant mover";
fn default_build_strict() -> String { BUILD_STRICT_DEFAULT.to_owned() }
pub const BUILD_PRIORITY_DEFAULT: &str = "normal";
fn default_build_priority() -> String { BUILD_PRIORITY_DEFAULT.to_owned() }

impl ReleaseFollowerSettings {
    /// The placement the follow's build and the watch's pre-build both ask, so the two share one key.
    pub(super) fn build_ask(&self) -> crate::release_follower_build::BuildAsk<'_> {
        crate::release_follower_build::BuildAsk { min_core_speed: self.build_min_core_speed, min_cores: self.build_min_cores, strict: &self.build_strict, priority: &self.build_priority, avoid: &self.build_avoid_hosts }
    }
}
fn default_build_min_core_speed() -> f64 { BUILD_MIN_CORE_SPEED_DEFAULT }
fn prebuild_default() -> bool { true }

pub use fleetd_infra::release_estate::{expand, ESTATE_ROOT_KEY, LIVE_LINK};


/// The follower's channel word: `--channel` takes it and its units are named from it, so this is the one list of them.
pub const CHANNEL_KEY: &str = "release.follow.channel";
pub const CHANNEL_DEFAULT: &str = crate::argv::FOLLOWER_CHANNEL;

/// The channel word the fleet's settings name; a word that cannot be part of a unit name reads as the shipped one.
pub fn channel(global: &Path) -> String {
    fleet_setting(global, CHANNEL_KEY)
        .and_then(|v| v.as_str().map(str::to_owned))
        .filter(|w| !w.is_empty() && w.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()))
        .unwrap_or_else(|| CHANNEL_DEFAULT.to_owned())
}

fn shipped_channel() -> String { CHANNEL_DEFAULT.to_owned() }

/// The follower's own unit, ticked by its timer.
pub fn unit_base(channel: &str) -> String { format!("fleet-{channel}-release-follow") }

/// The release-lag page's own unit.
pub fn lag_unit_base(channel: &str) -> String { format!("fleet-{channel}-release-lag") }

/// Unit prefix for the transient one-shot wake timer that fires right when a watch or short hold ends.
pub fn wake_unit_prefix(channel: &str) -> String { format!("{}-wake", unit_base(channel)) }

pub const BUILD_MIN_CORE_SPEED_KEY: &str = "release.build_min_core_speed";
pub const BUILD_MIN_CORE_SPEED_DEFAULT: f64 = 0.3;

pub fn build_min_core_speed(fab_home: Option<&Path>, global: &Path) -> f64 {
    fab_setting(fab_home, global, BUILD_MIN_CORE_SPEED_KEY)
        .and_then(|v| v.as_f64())
        .filter(|x| x.is_finite() && *x >= 0.0)
        .unwrap_or(BUILD_MIN_CORE_SPEED_DEFAULT)
}

/// One fleet setting folded over the shipped catalog in `global`.
pub(crate) fn fleet_setting(global: &Path, key: &str) -> Option<serde_json::Value> {
    use fleetd_store::settings::{catalog::Catalog, products::Product};
    Product::fleet(global, None, Catalog::shipped_fleet_arc())
        .lookup(key, None)
        .and_then(|(v, _)| serde_json::from_str::<serde_json::Value>(&fleetd_infra::pyjson::dumps(&v)).ok())
}

pub fn estate_root(global: &Path) -> PathBuf {
    let raw = fleet_setting(global, ESTATE_ROOT_KEY)
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_else(|| ESTATE_ROOT_DEFAULT.to_owned());
    expand(&raw, global)
}
