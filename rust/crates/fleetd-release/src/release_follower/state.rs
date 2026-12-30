//! The follower's remembered state: the follow-state checkpoint and its page and hold types, the activation record, and the front's identity.

use super::{optional_meter, short, Baseline, ReleaseFollowerSettings, Sample, Watch, WatchOutcome};
use crate::release_follow_proof::ReleaseProof;
use crate::release_follow_watch;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// A page to the land lead that has not arrived.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct OwedPage {
    pub body: String,
    pub since: u64,
    /// Why the last try reached nobody.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
}

/// Owed pages kept; past it the oldest goes, so an estate with no lead does not grow its record with every release.
pub(super) const OWED_PAGES_KEPT: usize = 16;

/// What the channel remembers between ticks (`<estate>/follow-state.json`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FollowState {
    /// First real landing and first verified socket handover, Unix seconds. Never a pager estimate.
    #[serde(default, deserialize_with = "optional_meter")]
    pub landed_to_live: BTreeMap<String, (f64, f64)>,
    #[serde(default, deserialize_with = "optional_meter")]
    pub landed_to_live_missing: usize,
    /// A failed range read has no reliable missing count; one head does not stand for the batch.
    #[serde(default, deserialize_with = "optional_meter", skip_serializing_if = "Option::is_none")]
    pub acceptance_unbounded_at: Option<u64>,
    /// Only exact landing log timestamps. Never persist pager estimates as evidence.
    #[serde(default, deserialize_with = "optional_meter", skip_serializing_if = "BTreeMap::is_empty")]
    pub pending_land_ms: BTreeMap<String, u64>,
    /// A missing timestamp still consumes the first observation, even on rollback and replay.
    #[serde(default, deserialize_with = "optional_meter", skip_serializing_if = "BTreeMap::is_empty")]
    pub acceptance_gaps: BTreeMap<String, u64>,
    #[serde(default, deserialize_with = "optional_meter", skip_serializing_if = "Option::is_none")]
    pub acceptance: Option<(String, String, u64, Option<f64>)>,
    #[serde(default)] pub tried: BTreeSet<String>,
    #[serde(default)] pub last_flip_at: Option<u64>,
    /// Since when a voice call has held a switch back ([`call_holds`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_since: Option<u64>,
    #[serde(default)] pub last: Option<serde_json::Value>,
    /// Last forward pick, retained across subsequent holds and visible during the build wait.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_follow_decision: Option<serde_json::Value>,
    /// Terminal build failures consume one generation; an uncertain reply never does.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub build_generation: std::collections::BTreeMap<String, u64>,
    /// The post-flip watch on the release the last green flip served, while it is armed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watch: Option<Watch>,
    /// How each recent post-flip watch ended (release_follow_watch::WatchEnd, oldest first). A later flip keeps it: the
    /// question which release may go out (`source`) goes by it, and the lag page reads the live release's pass.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub watch_ends: Vec<release_follow_watch::WatchEnd>,
    /// Pages the land lead has not taken yet, by key: each is tried again on every tick, says why it did not arrive, and
    /// stands on the health page until it does ([`unpaged`]).
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub owed_pages: std::collections::BTreeMap<String, OwedPage>,
    /// The record before `watch_ends` (the live release's passed watch, cleared at every flip): read once and folded into
    /// `watch_ends` by load_state, never written.
    #[serde(default, rename = "passed_watch", skip_serializing)]
    pub legacy_passed_watch: Option<(String, u64)>,
    /// Since when main has waited for a release that stands its watch, for the lag page ([`waiting_since`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lag_waiting: Option<LagWaiting>,
    /// Recent successful non-replayed Fab build waits: what a release's build usually takes ([`lag_bar`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub build_wait_s: Vec<u64>,
    /// The serving front as the last tick read it: the start of the next flip's pre-flip baseline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample: Option<Sample>,
    /// What the serving version's calls cost by kind beside the version before it.
    #[serde(default)]
    pub kinds: release_follow_watch::CostByKind,
    /// The pre-flip reading of the last release that passed its watch, and when it was taken ([`FollowState::judged_from`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub passed_baseline: Option<(u64, Baseline)>,
    /// The fab job of the last release build that did not ship (its failure or its unconfirmed wait), named in the
    /// release-lag page with its node, grant and queue wait; a green flip clears it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_job: Option<String>,
    /// The release-lag reading the last tick ended on (releaselag.rs, its delivery beside it): `status` reads it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lag: Option<serde_json::Value>,
    /// The candidate whose release build was submitted while the watch held its follow
    /// (`release.follow.prebuild_during_watch`): the next ordinary follow takes it, however far main has moved ([`ordinary_pick`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prebuild: Option<Prebuild>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rehearsal: Option<Rehearsal>,
    /// The releases taken back in a row, and when the last one was: the wait an ordinary follow owes ([`choose`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub setback: Option<Setback>,
    /// The picks in a row that red tests kept from going live, with no release put live between them ([`tell_red`]).
    #[serde(default)]
    pub red_holds: u64,
    /// The last release its watch took back, and for which units: written before live moves.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub taken_back: Option<TakenBack>,
    /// The delivered pages whose condition still stands: every tick sees it again, and it is news once ([`owe_standing`]).
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub standing_paged: BTreeSet<String>,
    /// The staging proof of the live release (release_follow_proof.rs).
    #[serde(default)]
    pub release_proof: ReleaseProof,
    /// Unix timestamp of the currently scheduled one-shot wake timer, so repeated holds never double-arm it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wake_at: Option<u64>,
}

/// Main's wait for a release that stands: the one that stood last (its commit, and when its watch passed) and the wait's start.
/// Kept, because a release that flips and is cut or taken back moves live and the arrivals, and is still none that stands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LagWaiting { pub stood: Option<(String, u64)>, pub since: u64 }

/// The last release the watch took back, for the services that followed it. fabd-node reads it (`kept_over_a_setback`): a
/// release taken back for the front's own fault leaves fabd on it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TakenBack {
    pub sha: String,
    /// The release that serves in its place.
    pub relief: String,
    /// The units whose cores or crashes breached the watch; none when only the front did.
    pub units: Vec<String>,
    pub at: u64,
}

/// Releases that served and were taken back (a watch revert, a red canary, a flip that died) since the last watch passed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Setback {
    pub count: u64,
    /// When the last one was off the front again.
    pub at: u64,
}

/// A release build submitted during the post-flip watch, under the key the follow's own build replays.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Prebuild {
    pub sha: String,
    /// The fab job the submit's receipt named; None when the release was already staged and needed no build.
    pub job: Option<String>,
    pub at: u64,
    /// The release whose watch held the follow.
    pub watched: String,
}

/// The commit that is built and played while a row holds every version back ([`rehearse_held`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rehearsal {
    pub sha: String,
    /// The release that was live as it was picked.
    pub beside: String,
    pub at: u64,
    pub staged: bool,
}

/// Recorded before the manager or a link can change. `Committing` is durable before
/// the first post-canary effect; it is never rolled back because an adoption failed.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Activation {
    pub(super) from: String,
    pub(super) to: String,
    pub(super) at: u64,
    pub(super) prior_drop_in: Vec<u8>,
    pub(super) prior_drop_in_mode: u32,
    pub(super) prior_image: String,
    pub(super) before: FrontIdentity,
    /// On a watch revert, `from` breached; recovery must not reject the relief release (`to`).
    #[serde(default)]
    pub(super) reverts_breached_release: bool,
    /// The green candidate's watch, committed before finalization so recovery can arm it too.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) watch: Option<Watch>,
    /// The row that ended its trial with nothing else against it: the version is not barred ([`resolve_pending`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) row: Option<String>,
    #[serde(flatten)]
    pub(super) phase: ActivationPhase,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "phase", rename_all = "snake_case")]
pub(super) enum ActivationPhase {
    Prepared,
    Committing { ready: FrontIdentity },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct FrontIdentity {
    pub(super) pid: u32,
    pub(super) start_ticks: i64,
    pub(super) boot_id: String,
    pub(super) restarts: u64,
}

impl FrontIdentity {
    /// No process served before the flip: nothing to hand over from, nothing to drain, and nothing a put-back must revive.
    pub(super) fn nobody() -> Self { Self { pid: 0, start_ticks: 0, boot_id: String::new(), restarts: 0 } }
    pub(super) fn is_nobody(&self) -> bool { self.pid == 0 }
}

impl Activation {
    pub(super) fn op_id(&self) -> String { format!("follow-{}-{}", self.at, short(&self.to)) }
}

impl FrontIdentity {
    /// The identity a journal completion names: a pid alone comes round again, a pid's start tick within one boot does not.
    pub(super) fn instance(&self, selected_at: u64) -> crate::door::FrontInstance {
        crate::door::FrontInstance { instance: format!("{}/{}/{}", self.boot_id, self.pid, self.start_ticks), epoch: selected_at }
    }
}

impl FollowState {
    /// The reading kept from the last release that passed its watch, where it is what a flip away from `live` is judged
    /// against: `live` passed none, and the reading is under a day old. A reading of `live` would then be thrown away,
    /// so none is taken: a cure asked for by name waited 413 s for one.
    pub(super) fn kept_reading(&self, live: &str, now: u64) -> Option<&(u64, Baseline)> {
        let passed = self.watch.as_ref().is_none_or(|w| w.sha != live)
            && self.watch_ends.iter().rev().find(|e| e.sha == live).is_some_and(|e| e.outcome == WatchOutcome::Passed);
        self.passed_baseline.as_ref().filter(|(at, _)| !passed && at.saturating_add(release_follow_watch::READING_KEPT_S) > now)
    }

    /// The pre-flip reading a flip away from `live` at `now` is judged against: `fresh`, live's own, when live passed its
    /// watch, else the one the last passed release left. A release cut short vouches for nothing: read as the measure, a series
    /// of them took a slow drift step by step. A day old, or with none on record, the fresh reading starts the record anew.
    /// -> the reading, and a note when it is not live's own.
    pub(super) fn judged_from(&mut self, live: &str, fresh: Option<Baseline>, now: u64) -> (Option<Baseline>, String) {
        if let Some((at, kept)) = self.kept_reading(live, now) {
            return (Some(kept.clone()), format!("; {} passed no watch, so the pre-flip reading is the one from {} s ago", short(live), now.saturating_sub(*at)));
        }
        if let Some(b) = &fresh { self.passed_baseline = Some((now, b.clone())); }
        (fresh, String::new())
    }

    /// A clock that stepped back leaves stamps in the future, and every wait counted from one lasted until the clock
    /// reached it again. A wait is counted from now at the latest.
    pub(super) fn no_stamp_after(&mut self, now: u64) {
        for at in [self.last_flip_at.as_mut(), self.setback.as_mut().map(|b| &mut b.at), self.watch.as_mut().map(|w| &mut w.armed_at)].into_iter().flatten() {
            *at = (*at).min(now);
        }
        if let Some(w) = &mut self.watch { w.flipped_at = w.flipped_at.min(now); }
    }
}

pub(super) fn load_state(path: &Path) -> Result<FollowState, String> {
    match fleetd_infra::fs::read_regular(path) {
        Ok(b) => {
            let mut state: FollowState = serde_json::from_slice(&b).map_err(|e| format!("parse {}: {e}", path.display()))?;
            release_follow_watch::fold_legacy_pass(&mut state.watch_ends, state.legacy_passed_watch.take(), state.last_flip_at);
            Ok(state)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(FollowState::default()),
        Err(e) => Err(format!("read {}: {e}", path.display())),
    }
}

pub(super) fn save_state(path: &Path, state: &FollowState) -> Result<(), String> {
    // The per-commit history rides every checkpoint. Keep its pairs compact on disk.
    save_encoded(path, serde_json::to_vec(state))
}

pub(crate) fn save_json(path: &Path, state: &impl Serialize) -> Result<(), String> {
    save_encoded(path, serde_json::to_vec_pretty(state))
}

pub(super) fn save_encoded(path: &Path, encoded: serde_json::Result<Vec<u8>>) -> Result<(), String> {
    let body = encoded.map_err(|e| e.to_string())?;
    fleetd_infra::fs::replace_atomic(path, &body, fleetd_infra::fs::ReplaceOptions { mode: 0o600 }).map_err(|e| format!("write {}: {e}", path.display()))
}

pub(super) fn activation_path(s: &ReleaseFollowerSettings) -> PathBuf { s.estate_root.join("follow-activation.json") }
