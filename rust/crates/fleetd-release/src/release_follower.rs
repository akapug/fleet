
use fleetd_infra::fs::InheritedLock;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use crate::release_follow_history as history;
use crate::release_follow_outputs::{self, OutputsSettings};
use crate::release_follow_proof::{self, ReleaseProof};
use crate::release_follow_rows;
use crate::release_follow_watch::{self, Baseline, NoSample, Sample, Verdict, Watch, WatchOutcome, WatchSettings};
use crate::releaselag::FollowFact;
pub use crate::route_unit_install::{
    pinned_release_units, stale_resident_daemons_in, PinnedReleaseUnit, StaleResidentDaemon,
};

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
    /// The daily quiet window (`release.follow.quiet_start` / `release.follow.quiet_end`, "HH:MM" on the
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
    /// The settings file of the project's landing (`release.follow.land_settings`): it names the log that says when each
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
    /// The nodes the release build would rather not run on (`release.follow.build_avoid_hosts`), a wish; none when absent.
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
    /// listed its tests and none are red (`release.follow.listed_reach_s`, [`listed_head`]); 0 takes the tip.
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
    /// (`release.follow.hold_rehearsal_s`, [`rehearse_held`]); 0 is off, as when absent.
    #[serde(default)]
    pub hold_rehearsal_s: u64,
    /// The fetched build folders in `scratch` a settled tick leaves (`release.follow.keep_outputs`, crate::release_follow_outputs).
    #[serde(default = "OutputsSettings::off")]
    pub outputs: OutputsSettings,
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
    fn said(&self, body: &str) -> String {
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
    pub(crate) fn build_ask(&self) -> crate::release_follower_build::BuildAsk<'_> {
        crate::release_follower_build::BuildAsk { min_core_speed: self.build_min_core_speed, min_cores: self.build_min_cores, strict: &self.build_strict, priority: &self.build_priority, avoid: &self.build_avoid_hosts }
    }
}
fn default_build_min_core_speed() -> f64 { BUILD_MIN_CORE_SPEED_DEFAULT }
fn prebuild_default() -> bool { true }

pub use fleetd_infra::release_estate::{expand, ESTATE_ROOT_KEY, LIVE_LINK};

/// Whether a green flip re-renders the installed route timer fragments.
pub const ROUTE_UNITS_KEY: &str = "release.follow.route_units";

/// The shipped default of [`ESTATE_ROOT_KEY`] and the older name a host's settings may still use.
pub(crate) const ESTATE_ROOT_LEGACY_KEY: &str = "release.follow.estate_root";
pub const ESTATE_ROOT_DEFAULT: &str = "{global}/artifacts/fleet/runtime";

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


pub fn install(s: &ReleaseFollowerSettings, host: &mut dyn Host, release: &Path) -> Result<String, String> {
    guard_estate(&s.estate_root)?;
    let _lock = match fleetd_infra::fs::LockGuard::try_exclusive(&s.estate_root.join("follow.lock")) {
        Ok(g) => g,
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return Err(format!("{}; nothing installed", lock_held(&e))),
        Err(e) => return Err(format!("follow.lock: {e}; nothing installed")),
    };
    if pending_activation(s)?.is_some() { return Err("a pending activation must recover before install".to_owned()); }
    let sha = release.file_name().and_then(|n| n.to_str()).unwrap_or_default().to_owned();
    if sha.len() != 40 || !sha.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Err(format!("{} names no release; nothing installed", release.display()));
    }
    let want = s.estate_root.join("releases").join(&sha);
    let same = match (std::fs::canonicalize(release), std::fs::canonicalize(&want)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    };
    if !same {
        return Err(format!("{} is not {}, this estate's release; nothing installed", release.display(), want.display()));
    }
    let front = front_drop_in(s).map_err(|e| format!("{e}; nothing installed"))?;
    let serving = drop_in_release(&front).ok_or_else(|| "the front drop-in names no release; nothing installed".to_owned())?;
    if !matches!((serving.canonicalize(), want.canonicalize()), (Ok(a), Ok(b)) if a == b) {
        return Err(format!("the front drop-in names {}, not {}; nothing installed", serving.display(), want.display()));
    }
    require_route_scheduler_guard(s, host, &want).map_err(|e| format!("{e}; nothing installed"))?;
    certify_release(host, &want, &s.hub_bin_names, &s.hook_sock).map_err(|e| format!("{e}; nothing installed"))?;
    write_units(s, &want)?;
    let (follow_base, lag_base) = (unit_base(&s.channel), lag_unit_base(&s.channel));
    let timer_unit = format!("{follow_base}.timer");
    let lag_timer = format!("{lag_base}.timer");
    let (follow_service, lag_service) = (format!("{follow_base}.service"), format!("{lag_base}.service"));
    // The services are enabled without --now: that links their alias names and starts no tick.
    for words in [vec!["systemctl", "--user", "daemon-reload"], vec!["systemctl", "--user", "enable", "--now", timer_unit.as_str(), lag_timer.as_str()],
        vec!["systemctl", "--user", "enable", follow_service.as_str(), lag_service.as_str()]] {
        ok(host, &words, &s.unit_dir).map_err(|e| format!("{}: {e}", words.join(" ")))?;
    }
    point_live(&s.estate_root, &sha)?;
    Ok(format!("release follow channel installed from {} ({timer_unit} and {lag_timer} enabled); live -> {}", want.display(), short(&sha)))
}

/// Point `<estate>/live` at `releases/<sha>` (a new link renamed over the old, never a gap).
// writes: fleet's own
pub fn point_live(estate_root: &Path, sha: &str) -> Result<(), String> {
    let tmp = estate_root.join(format!(".{LIVE_LINK}.{}", std::process::id()));
    if std::fs::symlink_metadata(&tmp).is_ok() { std::fs::remove_file(&tmp).map_err(|e| format!("{}: {e}", tmp.display()))?; }
    std::os::unix::fs::symlink(format!("releases/{sha}"), &tmp).map_err(|e| format!("{}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, estate_root.join(LIVE_LINK)).map_err(|e| format!("{}/{LIVE_LINK}: {e}", estate_root.display()))
}

/// The key of the page a split between the front and live owes.
const SPLIT_KEY: &str = "release-split/";

/// Reconcile `<estate>/live` with `releases/<live>` when the symlink is missing or drifted behind
/// `30-front.conf` (for example after a hand mint or rollback), without replacing an existing link
/// when `releases/<live>` is absent on disk.
fn reconcile_live_link(host: &mut dyn Host, s: &ReleaseFollowerSettings, live: &str) -> Result<(), String> {
    let estate_root = &s.estate_root;
    let want = PathBuf::from(format!("releases/{live}"));
    let link = estate_root.join(LIVE_LINK);
    if std::fs::read_link(&link).is_ok_and(|cur| cur == want) {
        return Ok(());
    }
    if !estate_root.join(&want).is_dir() && std::fs::symlink_metadata(&link).is_ok() {
        return Err(format!("live not reconciled onto {}: {} is no directory", short(live), want.display()));
    }
    let release = estate_root.join(&want);
    require_route_scheduler_guard(s, host, &release)
        .and_then(|()| certify_release(host, &release, &s.hub_bin_names, &s.hook_sock))
        .map_err(|e| format!("live not reconciled onto {}: {e}", short(live)))?;
    point_live(estate_root, live)
}

/// A live-linked Fab node timer can follow only a ticker that performs the selected scheduler's schema preflight.
/// Read the capability from the sealed executable, not from its source tree or the current follower's version.
fn require_route_scheduler_guard(s: &ReleaseFollowerSettings, host: &mut dyn Host, release: &Path) -> Result<(), String> {
    if s.route_unit_global.is_none() {
        return Ok(());
    }
    let bin = release.join("bin/fleetd");
    let executable = bin.to_str().ok_or("route timer candidate path is not UTF-8")?;
    let argv = [executable, "tick", "fabd_node", "schema-guard-version"].map(str::to_owned);
    let (code, output) = host.run(&argv, release);
    if code != 0 || output.trim() != "fabd-node-schema-guard/1" {
        return Err(format!("{} lacks the Fab scheduler schema guard; refusing to move route timers onto it", bin.display()));
    }
    Ok(())
}

pub fn front_live_sha(s: &ReleaseFollowerSettings) -> Result<String, String> {
    live_sha(&front_drop_in(s)?).ok_or_else(|| format!("{} names no fleet release", front_drop_in_path(s).display()))
}

fn front_drop_in_path(s: &ReleaseFollowerSettings) -> PathBuf {
    s.unit_dir.join(format!("{}.d", s.front_unit)).join("30-front.conf")
}

fn front_drop_in(s: &ReleaseFollowerSettings) -> Result<String, String> {
    let p = front_drop_in_path(s);
    fleetd_infra::fs::read_regular(&p).map(|b| String::from_utf8_lossy(&b).into_owned())
        .map_err(|e| format!("read {}: {e}", p.display()))
}

/// What a seat's hook execs in a release, and the route table projection the kept client reads beside its bin/
/// (scripts/stage-fleetd installs both).
pub const CLIENT_REL: &str = "bin/fleetc";
pub const CLIENT_SIDECAR: &str = "routes-client.json";
/// The fab clients a --client release ships beside fleetc (scripts/stage-fleetd:8-11): fabclient, which the kept client
/// hands every native compute call, and fabc-client, the same tree's fabd client for the other fab verbs. A release
/// without them would activate a broken `fab` behind a green hook probe.
pub const FAB_CLIENT_RELS: [&str; 2] = ["bin/fabclient", "bin/fabc-client"];

fn is_exec_file(p: &Path) -> bool {
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// A release's commands are fit for seats: an executable client, both fab clients, its route sidecar, and each named
/// entry point resolving to an executable file.
pub fn release_ready(rel: &Path, names: &[String]) -> Result<(), String> {
    if !is_exec_file(&rel.join(CLIENT_REL)) {
        return Err(format!("{}/{CLIENT_REL} is not an executable file", rel.display()));
    }
    for fab in FAB_CLIENT_RELS {
        if !is_exec_file(&rel.join(fab)) {
            return Err(format!("{}/{fab} is not an executable file", rel.display()));
        }
    }
    if !rel.join(CLIENT_SIDECAR).is_file() {
        return Err(format!("{}/{CLIENT_SIDECAR} is missing", rel.display()));
    }
    for name in names {
        let entry = rel.join(ENTRY_POINTS_DIR).join(name);
        if !is_exec_file(&entry) {
            return Err(format!("{} does not resolve to an executable file", entry.display()));
        }
    }
    Ok(())
}

/// scripts/hook-decision-probe's core: one helper-shaped PreToolUse Bash envelope through the client's hook verb.
const HOOK_CERTIFY: &str = "printf '%s\\n' \"$3\" | FLEET_CHAT_NAME=hook-decision-probe FLEET_AGENT_HARNESS=claude FLEET_HOOK_PATIENCE_MS=10000 \"$1\" hook --sock \"$2\" --timeout 10000 --hello 4000 2>&1";

fn hook_envelope(name: &str, cmd: &str) -> String {
    serde_json::json!({
        "hook_event_name": "PreToolUse", "session_id": "hook-decision-probe", "transcript_path": "/nonexistent/hook-decision-probe.jsonl",
        "cwd": "/tmp", "permission_mode": "default", "tool_name": "Bash",
        "tool_input": {"command": cmd, "description": "hook-decision-probe"},
        "tool_use_id": format!("toolu_probe_{name}"), "agent_id": "ahookdecisionprobe", "agent_type": "general-purpose",
    })
    .to_string()
}

/// scripts/hook-decision-probe's `classify`: allow (an empty answer), deny, deny:cannot-judge, NO-ANSWER or other.
pub fn classify_hook_answer(answer: &str) -> &'static str {
    let compact: String = answer.chars().filter(|c| !c.is_whitespace()).collect();
    if compact.contains("\"permissionDecision\":\"deny\"") {
        return if answer.contains("cannot judge") { "deny:cannot-judge" } else { "deny" };
    }
    if ["no answer", "unread", "runs unchecked", "connect:", "dial "].iter().any(|w| answer.contains(w)) {
        return "NO-ANSWER";
    }
    if answer.is_empty() { "allow" } else { "other" }
}

/// The one readiness check install, reconcile and a follow share before `live` moves onto `rel`: [`release_ready`], then
/// the release's own client asked through the hook socket the seats dial, judged by its parsed decision (an allow that must
/// be allowed, a deny that must be denied; a call left unanswered fails). On a failure neither `live` nor a hub entry moves.
pub fn certify_release(host: &mut dyn Host, rel: &Path, names: &[String], sock: &Path) -> Result<(), String> {
    release_ready(rel, names)?;
    let client = rel.join(CLIENT_REL).display().to_string();
    for (name, cmd, want) in [("allow", "printf ok", "allow"), ("deny", "find / -name hook-probe-x", "deny")] {
        let argv: Vec<String> = ["sh", "-c", HOOK_CERTIFY, "hook-certify"].iter().map(|w| (*w).to_owned())
            .chain([client.clone(), sock.display().to_string(), hook_envelope(name, cmd)])
            .collect();
        let (code, out) = host.run(&argv, rel);
        let got = if code != 0 && out.trim().is_empty() { "NO-ANSWER" } else { classify_hook_answer(out.trim()) };
        if got != want {
            return Err(format!("hook client {client} answered the {name} case {got}, want {want}"));
        }
    }
    Ok(())
}

/// Where a --client release keeps its command links (`entry-points/<name> -> ../bin/fleetc`, scripts/stage-fleetd).
pub const ENTRY_POINTS_DIR: &str = "entry-points";

// writes: ~/.local/bin, links into fleet's older release only; shipped release.follow.enabled
pub fn adopt_hub_bin(bin_dir: &Path, names: &[String], estate: &Path) -> Result<usize, String> {
    let Ok(real_root) = std::fs::canonicalize(estate) else { return Ok(0) };
    // Inside the estate, with no ".." walking back out of it.
    let within = |target: &Path, root: &Path| {
        target.strip_prefix(root).is_ok_and(|tail| !tail.components().any(|part| part == std::path::Component::ParentDir))
    };
    let mut moved = 0;
    for name in names {
        if name.is_empty() || name.contains('/') || name.starts_with('.') {
            continue;
        }
        let path = bin_dir.join(name);
        let Ok(cur) = std::fs::read_link(&path) else { continue };
        let next = estate.join(LIVE_LINK).join(ENTRY_POINTS_DIR).join(name);
        if cur == next || !is_exec_file(&next) {
            continue;
        }
        let cur_abs = if cur.is_absolute() { cur.clone() } else { bin_dir.join(&cur) };
        let Ok(real) = std::fs::canonicalize(&path) else { continue };
        // A command is a file: an entry resolving to a directory is never one the follower owns.
        if real.is_dir() {
            continue;
        }
        // Neither spelling proves ownership alone: the link names a path in the estate and resolves within it.
        if !(within(&cur_abs, estate) || within(&cur_abs, &real_root)) || !within(&real, &real_root) {
            continue;
        }
        let tmp = bin_dir.join(format!(".{name}.adopt.{}", std::process::id()));
        if std::fs::symlink_metadata(&tmp).is_ok() { std::fs::remove_file(&tmp).map_err(|e| format!("{}: {e}", tmp.display()))?; }
        std::os::unix::fs::symlink(&next, &tmp).map_err(|e| format!("{}: {e}", tmp.display()))?;
        std::fs::rename(&tmp, &path).map_err(|e| format!("{}: {e}", path.display()))?;
        moved += 1;
    }
    Ok(moved)
}

// writes: fleet's own
pub fn adopt_skills_hub(hub: &Path, legacy_front: &Path, live: &Path) -> Result<usize, String> {
    let entries = match std::fs::read_dir(hub) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(format!("{}: {e}", hub.display())),
    };
    let mut moved = 0;
    for entry in entries {
        let path = entry.map_err(|e| format!("{}: {e}", hub.display()))?.path();
        if path.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with(".adopt.")) { continue; }
        let Ok(target) = std::fs::read_link(&path) else { continue };
        let Ok(rest) = target.strip_prefix(legacy_front) else { continue };
        let next = live.join(rest);
        if !next.exists() { continue; }
        let tmp = hub.join(format!(".adopt.{}", std::process::id()));
        match std::fs::remove_file(&tmp) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("{}: {e}", tmp.display())),
        }
        std::os::unix::fs::symlink(&next, &tmp).map_err(|e| format!("{}: {e}", tmp.display()))?;
        std::fs::rename(&tmp, &path).map_err(|e| format!("{}: {e}", path.display()))?;
        moved += 1;
    }
    Ok(moved)
}

/// The legacy hub adoption this flip owes.
fn adopt_legacy_skills_hub(s: &ReleaseFollowerSettings) -> Result<usize, String> {
    let Some(global) = s.hook_homes.as_deref() else { return Ok(0) };
    let Some(artifacts) = s.estate_root.parent() else { return Ok(0) };
    adopt_skills_hub(&global.join("skills-hub"), &artifacts.join("front"), &s.estate_root.join(LIVE_LINK))
}

/// The fleet settings the culture-skill links read: the selected culture and where `fleet culture install` puts one.
const CULTURE_KEY: &str = "fleet.culture";
const CULTURE_INSTALLED_DIR_KEY: &str = "culture.installed_dir";

/// Link each shipped skill the hub has no entry for, as `<hub>/<name>` -> its folder. An entry already there (current, a
/// person's own, or dangling) is never replaced: that is `fleet skills sync`'s conflict to name, not a flip's to settle.
/// No hub folder, no links. -> how many entries were made.
// writes: fleet's own
pub fn link_culture_skills(hub: &Path, shipped: &[(String, PathBuf)]) -> Result<usize, String> {
    if !hub.is_dir() {
        return Ok(0);
    }
    let mut made = 0;
    for (name, dir) in shipped {
        let path = hub.join(name);
        match std::os::unix::fs::symlink(dir, &path) {
            Ok(()) => made += 1,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(format!("{}: {e}", path.display())),
        }
    }
    Ok(made)
}

/// A culture skill new in this release gets its hub entry at the flip: the selected culture's skills, read through
/// `live` by the same reader as the hub's coverage item, each one the hub lacks linked. The flip's note says how many,
/// or why none; a culture that does not read never fails the flip.
fn link_live_culture_skills(global: Option<&Path>, estate_root: &Path) -> String {
    let Some(global) = global else { return String::new() };
    let text = |key: &str| fleet_setting(global, key).and_then(|v| v.as_str().map(str::to_owned));
    let culture = text(CULTURE_KEY).map(|c| c.trim().to_owned()).filter(|c| !c.is_empty()).unwrap_or_else(|| "plain".to_owned());
    let installed = text(CULTURE_INSTALLED_DIR_KEY);
    let live = estate_root.join(LIVE_LINK);
    let linked = fleetd_bones::stack_pass::hub::culture_skills(&culture, global, installed.as_deref(), Some(&live))
        .and_then(|shipped| link_culture_skills(&global.join("skills-hub"), &shipped));
    match linked {
        Ok(n) => format!("; culture {culture}: {n} new skill(s) linked into the hub"),
        Err(e) => format!("; culture {culture}: skills NOT linked ({e})"),
    }
}

/// The follower timer's period (OnUnitActiveSec in [`render_units`]): one tick of the release-lag page's own wait.
pub const TICK_S: u64 = 300;

/// The `systemd-run` command that schedules a one-shot wake of the follower `delay_s` seconds from now.
pub fn wake_argv(delay_s: u64, unit: &str) -> Vec<String> {
    let follower = unit.split_once("-wake-").map_or(unit, |(follower, _)| follower);
    [
        "systemd-run", "--user", "--quiet", "--collect",
        "--slice=fleet.slice",
        &format!("--unit={unit}"),
        &format!("--on-active={delay_s}s"),
        "--timer-property=AccuracySec=1s",
        "--",
        "systemctl", "--user", "start", "--no-block", &format!("{follower}.service"),
    ].map(str::to_owned).to_vec()
}

/// The `systemd-run` command of a unit that waits for fab job `job` and then starts the follower: a build the tick left
/// running costs the cure no wait for the timer. Only a build that succeeded wakes it, so a wait that cannot attach never
/// makes a loop of ticks; the timer's next tick reads that. One unit a job, whose name a second tick finds taken.
pub fn wake_when_built_argv(channel: &str, job: &str) -> Vec<String> {
    [
        "systemd-run", "--user", "--quiet", "--collect",
        "--slice=fleet.slice",
        &format!("--unit={}-{job}", wake_unit_prefix(channel)),
        "--property=RuntimeMaxSec=7200",
        // The follower's own PATH: a transient unit expands no %h.
        "--setenv=PATH",
        "--",
        "sh", "-c", "fab job wait \"$1\" >/dev/null && exec systemctl --user start --no-block \"$2\"", "sh", job, &format!("{}.service", unit_base(channel)),
    ].map(str::to_owned).to_vec()
}

/// Where the tick runs a program: the real host, or a test's.
pub trait Host {
    /// Run argv in cwd; its exit code (-1 when it could not start) and its stdout and stderr together.
    fn run(&mut self, argv: &[String], cwd: &Path) -> (i32, String);
    /// A managing command whose writes must stay serialized if this tick dies.
    fn run_fenced(&mut self, _argv: &[String], _cwd: &Path, _lock: &InheritedLock) -> (i32, String) {
        (-1, "this host does not support fenced activation".to_owned())
    }
    /// [`Host::run_fenced`], killed past `limit_s` when that is sooner than the host's own bound.
    fn run_fenced_within(&mut self, argv: &[String], cwd: &Path, lock: &InheritedLock, _limit_s: u64) -> (i32, String) {
        self.run_fenced(argv, cwd, lock)
    }
    fn sleep(&mut self, secs: u64);
    /// Deliver a keyed machine DM to a known recipient. Neither release timer runs as a seat.
    fn page_lag(&mut self, _recipient: &str, _text: &str, _key: &str) -> Result<(), String> {
        Err("this host cannot deliver release-lag pages".to_owned())
    }
    /// Post a keyed machine notice into a chat room (e.g. a timer's failed first run to its author in the project's room).
    fn post_room(&mut self, _room: &str, _text: &str, _key: &str) -> Result<(), String> {
        Err("this host cannot post room notices".to_owned())
    }
    /// The serving front's `ops.stats` data over its socket (release_follow_watch::dial_stats); a host that dials no front answers none.
    fn front_stats(&mut self, _sock: &Path) -> Result<serde_json::Value, String> { Err("this host dials no front".to_owned()) }
    /// The host's load5 a core, or None unread (which holds a health sample, never breaches on it).
    fn load_ratio(&mut self) -> Option<f64> { None }
    /// Optional synthetic elapsed seconds counter added to [`TickClock::now`] (default: none).
    fn elapsed_clock(&self) -> Option<std::sync::Arc<std::sync::atomic::AtomicU64>> {
        None
    }

    // The front's process, which only a real host reads from /proc: no default bodies. A default here answered a fixture's
    // made-up pid from whatever process of the box held it (land gate job_a25a8b4627b265eaf9703a8f). A host with no front
    // process says so with [`front_process!`](crate::front_process).
    /// Prove the ready record and running image belong to the same process incarnation.
    fn front_ready(&mut self, phase: &Path, pid: u32, exe: &Path) -> Result<(i64, String), String>;
    /// A PID reuse or reboot is not the old process. An unread live PID is not proof of drain.
    fn front_gone(&mut self, pid: u32, start_ticks: i64, boot: &str) -> Result<bool, String>;
    /// The sha256 of the image process `pid` runs.
    fn running_image(&mut self, pid: u32) -> Result<String, String>;
    /// The executable process `pid` runs, or None when it does not read.
    fn exe_of(&mut self, pid: u32) -> Option<PathBuf>;

    /// Schedule a best-effort one-shot wake of the follower `delay_s` seconds from now.
    /// Returns `Ok(true)` when scheduled, `Ok(false)` when this host does not schedule wakes, or `Err` on failure.
    fn schedule_wake(&mut self, _delay_s: u64, _unit: &str) -> Result<bool, String> {
        Ok(false)
    }
    /// Start the follower once when fab job `job` has succeeded; the same answers as [`Host::schedule_wake`].
    fn wake_when_built(&mut self, _channel: &str, _job: &str) -> Result<bool, String> { Ok(false) }
}

/// A [`Host`]'s four readings of the front's process, for a host that is not the box: `none` answers that no such process
/// reads, a field name answers as that inner host does.
#[doc(hidden)]
#[macro_export]
macro_rules! front_process {
    (none) => {
        fn front_ready(&mut self, _: &std::path::Path, pid: u32, _: &std::path::Path) -> Result<(i64, String), String> { Err(format!("this host runs no pid {pid}")) }
        fn front_gone(&mut self, pid: u32, _: i64, _: &str) -> Result<bool, String> { Err(format!("this host runs no pid {pid}")) }
        fn running_image(&mut self, pid: u32) -> Result<String, String> { Err(format!("this host runs no pid {pid}")) }
        fn exe_of(&mut self, _: u32) -> Option<std::path::PathBuf> { None }
    };
    ($inner:ident) => {
        fn front_ready(&mut self, phase: &std::path::Path, pid: u32, exe: &std::path::Path) -> Result<(i64, String), String> { self.$inner.front_ready(phase, pid, exe) }
        fn front_gone(&mut self, pid: u32, start: i64, boot: &str) -> Result<bool, String> { self.$inner.front_gone(pid, start, boot) }
        fn running_image(&mut self, pid: u32) -> Result<String, String> { self.$inner.running_image(pid) }
        fn exe_of(&mut self, pid: u32) -> Option<std::path::PathBuf> { self.$inner.exe_of(pid) }
    };
}

/// The executable the front unit's main process runs: the process proof of which release serves (a drop-in's text is
/// not proof; scripts/front-swap can exit nonzero while the candidate serves).
fn serving_exe(host: &mut dyn Host, s: &ReleaseFollowerSettings, cwd: &Path) -> Result<PathBuf, String> {
    // /proc/<pid>/exe can read unreadable for a moment right after a handover (the process exit and systemd's restart are
    // apart by far less than a tick): a real swap must not be refused on one transient unread, so ask again twice.
    let (pid, _) = front_reading(host, &s.front_unit, cwd)?;
    for attempt in 0..3 {
        if let Some(exe) = host.exe_of(pid) { return Ok(exe); }
        if attempt < 2 { host.sleep(1); }
    }
    Err(format!("the executable of the front's main pid {pid} did not read"))
}

/// Whether two paths name one file (both resolved when they resolve).
fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) { (Ok(x), Ok(y)) => x == y, _ => a == b }
}

/// Whether the front's main process runs `release`'s fleetd.
fn serves(host: &mut dyn Host, s: &ReleaseFollowerSettings, release: &str, cwd: &Path) -> Result<bool, String> {
    serving_exe(host, s, cwd).map(|exe| same_file(&exe, &s.estate_root.join("releases").join(release).join("bin/fleetd")))
}

fn boot_id() -> Result<String, String> {
    let bytes = fleetd_infra::fs::read_regular(Path::new("/proc/sys/kernel/random/boot_id"))
        .map_err(|e| format!("boot identity: {e}"))?;
    let text = std::str::from_utf8(&bytes).map_err(|e| format!("boot identity: {e}"))?;
    if text.trim().is_empty() { return Err("empty boot identity".to_owned()); }
    Ok(text.trim().to_owned())
}

/// The front's release-lag delivery service: recipient, sealed ask, idempotency key.
pub type LagPageFn<'a> = &'a dyn Fn(&str, &str, &str) -> Result<(), String>;

/// The host's processes, each held to `timeout_s` (killed past it: a hung fab or git never holds the follow lock forever).
pub struct RealHost<'a> { pub timeout_s: u64, pub lag_page: LagPageFn<'a> }

impl Host for RealHost<'_> {
    fn page_lag(&mut self, recipient: &str, text: &str, key: &str) -> Result<(), String> {
        (self.lag_page)(recipient, text, key)
    }
    fn run(&mut self, argv: &[String], cwd: &Path) -> (i32, String) {
        self.run_command(argv, cwd, None, self.timeout_s)
    }
    fn run_fenced(&mut self, argv: &[String], cwd: &Path, lock: &InheritedLock) -> (i32, String) {
        self.run_command(argv, cwd, Some(lock), self.timeout_s)
    }
    fn run_fenced_within(&mut self, argv: &[String], cwd: &Path, lock: &InheritedLock, limit_s: u64) -> (i32, String) {
        self.run_command(argv, cwd, Some(lock), limit_s.min(self.timeout_s))
    }
    fn sleep(&mut self, secs: u64) { std::thread::sleep(std::time::Duration::from_secs(secs)); }
    fn front_stats(&mut self, sock: &Path) -> Result<serde_json::Value, String> { release_follow_watch::dial_stats(sock, 10) }
    fn load_ratio(&mut self) -> Option<f64> {
        let read = |p: &str| fleetd_infra::fs::read_regular(Path::new(p)).ok().and_then(|b| String::from_utf8(b).ok());
        release_follow_watch::load_ratio(&read("/proc/loadavg")?, &read("/proc/stat")?)
    }
    fn front_ready(&mut self, phase: &Path, pid: u32, exe: &Path) -> Result<(i64, String), String> {
        use std::os::unix::fs::MetadataExt;
        #[derive(Deserialize)]
        struct Ready { pid: u32, start_ticks: i64, boot_id: String, phase: String }
        let start = fleetd_infra::proc::process_starttime(pid).ok_or_else(|| format!("pid {pid} has no readable start tick"))?;
        let boot = boot_id()?;
        let record: Ready = serde_json::from_slice(&fleetd_infra::fs::read_regular(phase).map_err(|e| format!("{}: {e}", phase.display()))?)
            .map_err(|e| format!("{}: {e}", phase.display()))?;
        let running = std::fs::metadata(format!("/proc/{pid}/exe")).map_err(|e| format!("pid {pid} executable: {e}"))?;
        let wanted = std::fs::metadata(exe).map_err(|e| format!("{}: {e}", exe.display()))?;
        if record.pid != pid || record.start_ticks != start || record.boot_id != boot || record.phase != "ready"
            || (running.dev(), running.ino()) != (wanted.dev(), wanted.ino())
            || fleetd_infra::proc::process_starttime(pid) != Some(start)
        {
            return Err(format!("pid {pid} is not a ready instance of {}", exe.display()));
        }
        Ok((start, boot))
    }

    fn front_gone(&mut self, pid: u32, start_ticks: i64, boot: &str) -> Result<bool, String> {
        if boot_id()? != boot { return Ok(true); }
        match fleetd_infra::proc::process_starttime(pid) {
            Some(start) => Ok(start != start_ticks),
            None => match std::fs::symlink_metadata(format!("/proc/{pid}")) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(true),
                _ => Err(format!("cannot establish whether pid {pid} drained")),
            },
        }
    }

    fn running_image(&mut self, pid: u32) -> Result<String, String> {
        fleetd_infra::crypto::sha256_file(Path::new(&format!("/proc/{pid}/exe"))).map_err(|e| format!("pid {pid} image: {e}"))
    }

    fn exe_of(&mut self, pid: u32) -> Option<PathBuf> {
        std::fs::read_link(format!("/proc/{pid}/exe")).ok()
    }
    fn schedule_wake(&mut self, delay_s: u64, unit: &str) -> Result<bool, String> {
        let argv = wake_argv(delay_s, unit);
        let cwd = std::env::temp_dir();
        let (code, out) = self.run_command(&argv, &cwd, None, 5);
        if code == 0 {
            Ok(true)
        } else {
            Err(format!("systemd-run exit {code}: {}", out.trim()))
        }
    }
    fn wake_when_built(&mut self, channel: &str, job: &str) -> Result<bool, String> {
        let (code, out) = self.run_command(&wake_when_built_argv(channel, job), &std::env::temp_dir(), None, 5);
        // An earlier tick's wait for the same job still runs.
        if code == 0 || out.contains("already loaded") { Ok(true) } else { Err(format!("systemd-run exit {code}: {}", out.trim())) }
    }
}

impl RealHost<'_> {
    fn run_command(&self, argv: &[String], cwd: &Path, lock: Option<&InheritedLock>, limit_s: u64) -> (i32, String) {
        use std::io::Read;
        // `env NAME=VALUE ... PROG` unwraps to one exec of PROG with the assignments set: env(1) would
        // exec the same image after a second execve (fleetd_infra::child::env_exec).
        let (at, env_pairs) = fleetd_infra::child::env_exec(argv).unwrap_or((0, Vec::new()));
        let Some((first, rest)) = argv.get(at..).and_then(|a| a.split_first()) else { return (-1, "empty argv".to_owned()) };
        let mut command = std::process::Command::new(first);
        for (k, v) in &env_pairs {
            command.env(k, v);
        }
        // A group of its own, so the bound ends what the command started with it.
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
        command.args(rest).current_dir(cwd).stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
        let child = match lock { Some(lock) => lock.spawn_holding(command), None => command.spawn() };
        let mut child = match child {
            Ok(c) => c,
            Err(e) => return (-1, format!("{first}: {e}")),
        };
        let prog = std::path::Path::new(first).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| first.clone());
        let drain = |r: Option<Box<dyn Read + Send>>, tag: &str| {
            let said = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let into = said.clone();
            let name = format!("release-cmd-{tag}:{prog}");
            let reader = std::thread::spawn(move || {
                fleetd_infra::dutyio::fold(&name, move || {
                    let (Some(mut r), mut buf) = (r, [0u8; 8192]) else { return };
                    loop {
                        match r.read(&mut buf) {
                            Ok(0) => return,
                            Ok(k) => into.lock().unwrap_or_else(|e| e.into_inner()).extend_from_slice(&buf[..k]),
                            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                            Err(_) => return,
                        }
                    }
                });
            });
            (said, reader)
        };
        let out = drain(child.stdout.take().map(|r| Box::new(r) as Box<dyn Read + Send>), "out");
        let err = drain(child.stderr.take().map(|r| Box::new(r) as Box<dyn Read + Send>), "err");
        let deadline = std::time::Instant::now() + fleetd_infra::time::safe_duration_secs(limit_s as f64);
        // The leader is reaped last: until then its pid names its group and nothing else.
        let ended = loop {
            match fleetd_infra::child::exited_unreaped(&mut child) {
                Ok(false) if std::time::Instant::now() < deadline => std::thread::sleep(std::time::Duration::from_millis(200)),
                ended => break ended,
            }
        };
        let drained = |until: std::time::Instant| loop {
            if out.1.is_finished() && err.1.is_finished() { break true; }
            if std::time::Instant::now() >= until { break false; }
            std::thread::sleep(std::time::Duration::from_millis(5));
        };
        // What the command left may still write, inside the same bound. Then it ends with the command: a member that lived on
        // held the pipes, or follow.lock with no pipe, and every later tick found the lock taken.
        let closed = matches!(ended, Ok(true)) && drained(deadline);
        if !closed || lock.is_some() {
            let _ = fleetd_infra::isolation::kill_process_group(child.id());
            drained(std::time::Instant::now() + std::time::Duration::from_secs(1));
        }
        let status = child.wait();
        let code = match ended { Ok(true) => status.ok().and_then(|st| st.code()).unwrap_or(-1), Ok(false) => -2, Err(_) => -1 };
        let said = |b: &std::sync::Mutex<Vec<u8>>| String::from_utf8_lossy(&b.lock().unwrap_or_else(|e| e.into_inner())).into_owned();
        let text = said(&out.0) + &said(&err.0);
        if code == -2 { return (-2, format!("{first}: killed past its {limit_s} s bound; said: {text}")); }
        (code, text)
    }
}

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
const OWED_PAGES_KEPT: usize = 16;

/// The one run of console_presses of a version the follower built: its job, and what it said once it ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Press { pub job: Option<String>, pub at: u64, pub said: Option<String> }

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
    /// The console's buttons pressed on each version built, by its commit ([`read_presses`]).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub presses: BTreeMap<String, Press>,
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
struct Activation {
    from: String,
    to: String,
    at: u64,
    prior_drop_in: Vec<u8>,
    prior_drop_in_mode: u32,
    prior_image: String,
    before: FrontIdentity,
    /// On a watch revert, `from` breached; recovery must not reject the relief release (`to`).
    #[serde(default)]
    reverts_breached_release: bool,
    /// The green candidate's watch, committed before finalization so recovery can arm it too.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    watch: Option<Watch>,
    /// The row that ended its trial with nothing else against it: the version is not barred ([`resolve_pending`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    row: Option<String>,
    #[serde(flatten)]
    phase: ActivationPhase,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "phase", rename_all = "snake_case")]
enum ActivationPhase {
    Prepared,
    Committing { ready: FrontIdentity },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct FrontIdentity {
    pid: u32,
    start_ticks: i64,
    boot_id: String,
    restarts: u64,
}

impl FrontIdentity {
    /// No process served before the flip: nothing to hand over from, nothing to drain, and nothing a put-back must revive.
    fn nobody() -> Self { Self { pid: 0, start_ticks: 0, boot_id: String::new(), restarts: 0 } }
    fn is_nobody(&self) -> bool { self.pid == 0 }
}

impl Activation {
    fn op_id(&self) -> String { format!("follow-{}-{}", self.at, short(&self.to)) }
}

impl FrontIdentity {
    /// The identity a journal completion names: a pid alone comes round again, a pid's start tick within one boot does not.
    fn instance(&self, selected_at: u64) -> crate::door::FrontInstance {
        crate::door::FrontInstance { instance: format!("{}/{}/{}", self.boot_id, self.pid, self.start_ticks), epoch: selected_at }
    }
}

/// Where a flip of the live front stands, for the estate journal's readers ([`crate::door::record_live_flip`]).
enum FlipStep<'a> {
    /// The front is about to be touched.
    Opened,
    /// `0` is proven serving the release the activation selected.
    Served(&'a FrontIdentity),
    /// The candidate was refused; `0` is the front that serves the release before it, put back or never gone.
    PutBack(&'a FrontIdentity),
}

/// Write the flip's rows to `<fleet global>/artifacts/fleet/journal.jsonl`, where every reader looks for them. A record
/// never decides a flip: a row that does not write is said on the tick's line. No fleet global named, no journal.
fn journal_flip(s: &ReleaseFollowerSettings, a: &Activation, step: FlipStep<'_>, now: u64) -> String {
    use crate::door::{record_live_flip, JournalEventKind as Row, LiveFlip};
    let Some(global) = s.hook_homes.as_deref() else { return String::new() };
    let (estate, door) = (global.join("artifacts").join("fleet"), crate::door::DoorSettings::default());
    let op_id = a.op_id();
    let flip = LiveFlip { op_id: &op_id, from: &a.from, to: &a.to };
    let whole = [Row::FlipIntent, Row::RestartPending, Row::RestartComplete];
    let wrote = match step {
        FlipStep::Opened => record_live_flip(&estate, flip, &[Row::FlipIntent], None, &door, now),
        FlipStep::Served(ready) => record_live_flip(&estate, flip, &whole, Some(&ready.instance(a.at)), &door, now),
        FlipStep::PutBack(prior) => {
            let back = format!("{op_id}-back");
            record_live_flip(&estate, flip, &[Row::FlipOrphaned], None, &door, now).and_then(|()| {
                if prior.is_nobody() { return Ok(()); }
                record_live_flip(&estate, LiveFlip { op_id: &back, from: &a.to, to: &a.from }, &whole, Some(&prior.instance(a.at)), &door, now)
            })
        }
    };
    wrote.err().map(|e| format!("; the flip is not in the release journal: {e}")).unwrap_or_default()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision { Hold(String), Follow { sha: String, why: String } }

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Urgency {
    /// An open break-glass intent names the candidate.
    BreakGlass { actor: String },
}

/// The pure choice of one tick. A cure (`urgent`) skips min_behind, quiet_s, min_interval_s and the quiet-hours
/// window (release.follow.quiet_start..quiet_end, empty ends off); a backlog of
/// `flip_at_behind` commits skips min_interval_s only and the window still holds it. Every check after the decision (build, certify, canary) still runs.
#[allow(clippy::too_many_arguments)]
pub fn decide(live: &str, main: &str, behind: u64, main_age_s: u64, now: u64, state: &FollowState, s: &ReleaseFollowerSettings, urgent: Option<&Urgency>) -> Decision {
    choose(live, main, behind, main_age_s, now, state, s, urgent).0
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HoldClock {
    /// No clock ends it: release.follow.enabled off, a tried commit, under min_behind.
    Unbounded,
    /// Live is the quiet candidate: the next main commit's own quiet window bounds it ([`quiet_wait`]).
    Next,
    /// Seconds left of quiet_s, min_interval_s, the quiet-hours window or until the next watch judgement.
    Left(u64),
}

/// "HH:MM" as seconds of the wall-clock day; None when it is not a bounded 24-hour clock time. One-digit hours
/// read as two-digit ones ("3:00" is 03:00); anything else malformed — a word, a bare hour, seconds — is None.
fn parse_hhmm(text: &str) -> Option<u32> {
    let (h, m) = text.split_once(':')?;
    if h.is_empty() || h.len() > 2 || m.len() != 2 || !h.bytes().all(|b| b.is_ascii_digit()) || !m.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let (h, m) = (h.parse::<u32>().ok()?, m.parse::<u32>().ok()?);
    (h < 24 && m < 60).then_some(h * 3600 + m * 60)
}

/// The follow's quiet-hours window as seconds of the wall-clock day, when both ends parse and differ. Anything
/// else — an empty end, equal ends, an unparseable value — is no window (off), never a midnight-to-midnight one.
fn quiet_window(s: &ReleaseFollowerSettings) -> Option<(u32, u32)> {
    let (start, end) = (parse_hhmm(s.quiet_start.trim())?, parse_hhmm(s.quiet_end.trim())?);
    (start != end).then_some((start, end))
}

/// Whether `tod` (seconds of the wall day) falls inside the window start..end: a start before the end is a
/// same-day window (03:00-04:40), a start past it an overnight one (23:00-02:00 holds 23:00-24:00 and 00:00-02:00).
/// The start edge is inside, the end edge outside.
fn in_quiet_window(start: u32, end: u32, tod: u32) -> bool {
    if start < end { tod >= start && tod < end } else { tod >= start || tod < end }
}

/// Seconds of the host-local wall day at the unix second `now`, in the zone time.localtime reads (fleetd_infra
/// `Zone::local`: $TZ, else /etc/localtime, else UTC — the hub runs America/Los_Angeles, so the operator's PT
/// wall clock is the clock this reads). DST shifts the wall clock itself, which is the reading meant here:
/// 03:00 local is 03:00 on the operator's clock, whatever the offset.
fn local_secs_of_day(now: u64) -> u32 {
    let zone = fleetd_infra::time::Zone::local();
    u32::try_from((now as i64 + zone.offset_at(now as i64)).rem_euclid(86400)).unwrap_or(0)
}

/// [`decide`] and the clock of its hold (one order of checks for both).
#[allow(clippy::too_many_arguments)]
fn choose(live: &str, main: &str, behind: u64, main_age_s: u64, now: u64, state: &FollowState, s: &ReleaseFollowerSettings, urgent: Option<&Urgency>) -> (Decision, HoldClock) {
    let follow = |why: String| (Decision::Follow { sha: main.to_owned(), why }, HoldClock::Unbounded);
    let hold = |why: String, clock: HoldClock| (Decision::Hold(why), clock);
    if !s.enabled { return hold("release.follow.enabled is off".to_owned(), HoldClock::Unbounded); }
    if live == main || behind == 0 { return hold(format!("live {} is the candidate", short(live)), HoldClock::Next); }
    if state.tried.contains(main) { return hold(format!("{} was tried and rolled back; it is never deployed twice", short(main)), HoldClock::Unbounded); }
    let waits = format!("release.follow.quiet_s {} and min_interval_s {}", s.quiet_s, s.min_interval_s);
    let window = if quiet_window(s).is_some() { " and the quiet-hours window" } else { "" };
    if let Some(Urgency::BreakGlass { actor }) = urgent {
        return follow(format!("break glass by {actor}: past {waits}{window}; the build, the certify and the canary still run"));
    }
    // The quiet-hours window gates only the decision to START a flip, and only ordinary ones (a cure passed above);
    // a flip already in progress runs in the activation machine, which choose() never gates.
    if let Some((start, end)) = quiet_window(s) {
        let tod = local_secs_of_day(now);
        if in_quiet_window(start, end, tod) {
            // Wall seconds to the end read on today's clock; a DST jump inside the window shifts the answer by the
            // jump, and the next tick retells it.
            let left = u64::from((end + 86400 - tod).rem_euclid(86400));
            return hold(format!("inside release.follow.quiet_start..quiet_end ({}..{} local): no ordinary flip starts in the quiet window; a cure passes it as it passes {waits}", s.quiet_start.trim(), s.quiet_end.trim()), HoldClock::Left(left));
        }
    }
    if behind < s.min_behind { return hold(format!("{behind} behind, under release.follow.min_behind {}", s.min_behind), HoldClock::Unbounded); }
    // A head already built has nothing left to wait for: a main that lands every minute is never quiet, and [`ordinary_pick`]
    // has dropped a build main took a commit of back since.
    let built = state.prebuild.as_ref().is_some_and(|p| p.sha == main);
    if !built && main_age_s < s.quiet_s { return hold(format!("main {} moved {main_age_s} s ago, under release.follow.quiet_s {}", short(main), s.quiet_s), HoldClock::Left(s.quiet_s - main_age_s)); }
    // Main's next commit carries what was just taken back, and the way back itself made the backlog: neither the backlog nor
    // the interval since the flip that failed answers for it. Each setback in a row waits one interval more.
    if let Some(b) = &state.setback {
        let wait = s.min_interval_s.saturating_mul(b.count);
        let since = now.saturating_sub(b.at);
        if since < wait {
            return hold(format!("{} release(s) in a row were taken back, the last {since} s ago: the next ordinary follow waits {wait} s (release.follow.min_interval_s {} each)", b.count, s.min_interval_s), HoldClock::Left(wait - since));
        }
    }
    if let Some(at) = state.last_flip_at {
        let since = now.saturating_sub(at);
        if since < s.min_interval_s {
            if s.flip_at_behind > 0 && behind >= s.flip_at_behind {
                return follow(format!("{behind} behind, at least release.follow.flip_at_behind {}: past min_interval_s {} (last flip {since} s ago)", s.flip_at_behind, s.min_interval_s));
            }
            let backlog = if s.flip_at_behind > 0 { format!(", and {behind} behind is under release.follow.flip_at_behind {}", s.flip_at_behind) } else { String::new() };
            return hold(format!("last flip {since} s ago, under release.follow.min_interval_s {}{backlog}", s.min_interval_s), HoldClock::Left(s.min_interval_s - since));
        }
    }
    follow(format!("{} and past release.follow.min_interval_s {}", if built { "built" } else { "quiet" }, s.min_interval_s))
}

pub(crate) fn is_sha(text: &str) -> bool { text.len() == 40 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) }

pub fn breakglass_ledger(s: &ReleaseFollowerSettings) -> PathBuf {
    s.estate_root.join(crate::follow::FollowSettings::DEFAULT_BREAK_GLASS_LEDGER_FILENAME)
}

pub fn record_break_glass(s: &ReleaseFollowerSettings, req: &crate::follow::BreakGlassRequest, now: u64) -> Result<crate::follow::BreakGlassLedgerEntry, String> {
    use crate::follow::{BreakGlassLedgerEntry, BreakGlassPhase, FollowSettings};
    guard_estate(&s.estate_root)?;
    if !is_sha(&req.sha) { return Err(format!("break glass names a full lowercase sha, not {:?}", req.sha)); }
    if req.actor.trim().is_empty() || req.reason.trim().is_empty() { return Err("break glass needs --actor and --reason".to_owned()); }
    let ttl = req.ttl_secs.unwrap_or(s.breakglass_ttl_s.max(FollowSettings::DEFAULT_BREAK_GLASS_MIN_TTL_SECS));
    if !(FollowSettings::DEFAULT_BREAK_GLASS_MIN_TTL_SECS..=FollowSettings::DEFAULT_BREAK_GLASS_MAX_TTL_SECS).contains(&ttl) {
        return Err(format!("break-glass ttl {ttl} s outside {}..={} s (the least is two ticks of the follower)", FollowSettings::DEFAULT_BREAK_GLASS_MIN_TTL_SECS, FollowSettings::DEFAULT_BREAK_GLASS_MAX_TTL_SECS));
    }
    let entry = BreakGlassLedgerEntry {
        ts: now, phase: BreakGlassPhase::Intent, sha: req.sha.clone(), actor: req.actor.clone(), reason: req.reason.clone(),
        ttl_secs: ttl, expires_at: now.saturating_add(ttl), succeeded: None, detail: Some("recorded for the release follow channel".to_owned()),
        extra: req.proof_extra(),
    };
    crate::append_jsonl_line(&breakglass_ledger(s), &entry).map_err(|e| format!("break-glass ledger: {e}"))?;
    Ok(entry)
}

/// The open break-glass intents, the newest first: each unexpired at `now`, with no outcome row for its sha written at or
/// after it. All of them: a repeat for a commit that went live meanwhile is open too, and must not hide what still waits.
pub fn open_intents(s: &ReleaseFollowerSettings, now: u64) -> Result<Vec<crate::follow::BreakGlassLedgerEntry>, String> {
    let mut open = unanswered_intents(s)?;
    open.retain(|i| i.expires_at > now);
    Ok(open)
}

/// Every intent no outcome row answers, run out or not, the newest first.
fn unanswered_intents(s: &ReleaseFollowerSettings) -> Result<Vec<crate::follow::BreakGlassLedgerEntry>, String> {
    use crate::follow::{BreakGlassLedgerEntry, BreakGlassPhase};
    let path = breakglass_ledger(s);
    let raw = match fleetd_infra::fs::read_regular(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("break-glass ledger unread ({}: {e})", path.display())),
    };
    let mut open: Vec<BreakGlassLedgerEntry> = Vec::new();
    for line in raw.split(|b| *b == b'\n') {
        let Ok(row) = serde_json::from_slice::<BreakGlassLedgerEntry>(line) else { continue };
        match row.phase {
            BreakGlassPhase::Intent => open.push(row),
            BreakGlassPhase::Outcome => open.retain(|i| !(i.sha == row.sha && i.ts <= row.ts)),
        }
    }
    open.sort_by_key(|i| std::cmp::Reverse(i.ts));
    Ok(open)
}

/// Close an intent with the outcome row of the tick that deployed it (or failed to).
fn close_intent(s: &ReleaseFollowerSettings, intent: &crate::follow::BreakGlassLedgerEntry, now: u64, said: &Result<String, String>) -> Result<(), String> {
    let row = crate::follow::BreakGlassLedgerEntry {
        ts: now, phase: crate::follow::BreakGlassPhase::Outcome, succeeded: Some(said.is_ok()),
        detail: Some(match said { Ok(l) | Err(l) => l.clone() }), ..intent.clone()
    };
    crate::append_jsonl_line(&breakglass_ledger(s), &row).map_err(|e| format!("; break-glass outcome not recorded: {e}"))
}

/// How the outcome of a request that nothing deployed in its time begins.
pub const RAN_OUT: &str = "ran out unread";

/// Every request whose time is over and that no outcome answers gets its outcome row, so that a lost one is on record. Its
/// moment is the one it ran out at, so it answers no request made since; a commit with a request still open is that one's.
/// -> a note for the tick's line.
fn answer_run_out(s: &ReleaseFollowerSettings, host: &mut dyn Host, now: u64) -> String {
    let all = match unanswered_intents(s) { Ok(all) => all, Err(e) => return format!("; {e}") };
    let (open, out): (Vec<_>, Vec<_>) = all.into_iter().partition(|i| i.expires_at > now);
    if out.is_empty() { return String::new(); }
    let (live, mut said, mut seen) = (front_live_sha(s).unwrap_or_default(), String::new(), BTreeSet::new());
    for i in out.iter().filter(|i| !open.iter().any(|o| o.sha == i.sha)) {
        if !seen.insert(i.sha.as_str()) { continue; }
        // A repeat for a commit that went live by itself meanwhile lost nothing.
        let line = if matches!(carries_live(host, &s.repo, &i.sha, &live), Ok(true)) { Ok(format!("its commit is live; the request itself ran out after {} s", i.ttl_secs)) }
            else { Err(format!("{RAN_OUT}: no tick of the release follower deployed it within its {} s", i.ttl_secs)) };
        if line.is_err() { said.push_str(&format!("; the break-glass request for {} {RAN_OUT}", short(&i.sha))); }
        if let Err(e) = close_intent(s, i, i.expires_at, &line) { said.push_str(&e); }
    }
    said
}

/// Whether somebody asked for a commit by name and said it goes now, call or no call.
fn asked_now(intents: &[crate::follow::BreakGlassLedgerEntry]) -> bool {
    intents.iter().any(|i| i.extra.get("now").is_some_and(|v| v == true))
}

/// What makes this tick's candidate a cure: an open break-glass intent on main's first-parent line ahead of live. Of several,
/// the one nearest main's tip, which carries the others. An intent for a commit live already carries is on no such line, so it
/// never takes live back. -> (the candidate, its urgency, the intents it deploys, its own first, a note). One git walk, and only
/// when an intent exists; unreadable evidence grants nothing and is said.
#[allow(clippy::type_complexity)]
fn urgency(host: &mut dyn Host, s: &ReleaseFollowerSettings, state: &FollowState, live: &str, settled: &str, tip: &str, now: u64)
    -> Result<(String, Option<Urgency>, Vec<crate::follow::BreakGlassLedgerEntry>, String), String> {
    let (open, mut note) = match open_intents(s, now) { Ok(i) => (i, String::new()), Err(e) => (Vec::new(), format!("; {e}")) };
    if open.is_empty() { return Ok((settled.to_owned(), None, Vec::new(), note)); }
    let range = git(host, &s.repo, &["rev-list", "--first-parent", &format!("{live}..{tip}")])?;
    let range: Vec<&str> = range.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    // One intent a commit, its newest.
    let asked: Vec<_> = range.iter().filter(|c| !state.tried.contains(**c)).filter_map(|c| open.iter().find(|i| i.sha == *c)).cloned().collect();
    let left: BTreeSet<&str> = open.iter().filter(|i| !asked.iter().any(|a| a.sha == i.sha)).map(|i| short(&i.sha)).collect();
    if !left.is_empty() {
        let left = left.into_iter().collect::<Vec<_>>().join(", ");
        note.push_str(&format!("; the break-glass intent for {left} is not on main's first-parent line ahead of live, or was tried: not deployed"));
    }
    let urgent = asked.first().map(|i| Urgency::BreakGlass { actor: i.actor.clone() });
    Ok((asked.first().map_or(settled, |i| i.sha.as_str()).to_owned(), urgent, asked, note))
}

fn newer_intent(host: &mut dyn Host, s: &ReleaseFollowerSettings, sha: &str, clock: &TickClock) -> Option<String> {
    let repo = s.repo.display().to_string();
    let intent = open_intents(s, clock.now()).ok()?.into_iter().filter(|i| i.ts > clock.start() && i.sha != sha).find(|i|
        host.run(&argv(&["env", "GIT_CONFIG_GLOBAL=/dev/null", "git", "-C", &repo, "merge-base", "--is-ancestor", &i.sha, sha]), &s.repo).0 != 0)?;
    Some(format!("yield: break glass by {} for {} was recorded while this tick built {}, which does not carry it; nothing flipped, and the next tick deploys it", intent.actor, short(&intent.sha), short(sha)))
}

/// How the line of a pass begins whose commit is unwanted since it was picked, after the commit's own name.
const UNWANTED: &str = " is not switched to: ";

/// One look of a build's wait, and how many of them a tick waits for it (what the tick's host gives one command).
const BUILD_LOOK_S: u64 = 60;
const BUILD_LOOKS: u64 = 90;

/// What changed since a commit was picked, asked while its build is waited for and once more before the switch, by
/// name or not: main took a commit back that it brings, or somebody turned the follower off (its settings are as
/// they were when the pass began, up to a build ago). A main that does not read again is judged as it was read
/// last. -> the pass's whole line.
fn unwanted_since(s: &ReleaseFollowerSettings, host: &mut dyn Host, live: &str, sha: &str) -> Result<Option<String>, String> {
    let _ = read_main(s, host);
    let tip = git(host, &s.repo, &["rev-parse", "origin/main"])?;
    let gone = taken_since(s, host, live, sha, &tip)?;
    // The setting is read after main, which is a call to the remote and may take long.
    let off = s.hook_homes.as_deref().and_then(|global| fleet_setting(global, "release.follow.enabled")).is_some_and(|v| v == false);
    if off { return Ok(Some(format!("yield: {}: release.follow.enabled was turned off while it was built; nothing is switched, and an ask by name stays open", short(sha)))); }
    Ok(gone.map(|why| format!("yield: {why}")))
}

/// Why a switch waits for a voice call, which a new front would cut into: one is open, or ended less than two minutes ago (a
/// dropped call is dialled again), and it has been waited for less than release.follow.wait_for_call_s. None: no call, a call state that does not read, or it has waited long enough.
fn call_holds(s: &ReleaseFollowerSettings, state: &mut FollowState, now: u64) -> Option<String> {
    let global = s.hook_homes.as_deref()?;
    // Ten minutes is console.voice_quiet_end_min's default, taken too where it is 0: an old sheet never holds a release.
    let quiet = fleet_setting(global, "console.voice_quiet_end_min").and_then(|v| v.as_u64()).filter(|m| *m > 0).unwrap_or(10);
    if !fleetd_infra::oncall::call_is_open(&s.front_state_root, now, quiet * 60, 120) {
        state.call_since = None;
        return None;
    }
    let limit = fleet_setting(global, "release.follow.wait_for_call_s").and_then(|v| v.as_u64()).unwrap_or(3600);
    let held = now.saturating_sub(*state.call_since.get_or_insert(now));
    (held < limit).then(|| format!("a voice call is open and the switch waits for it and two minutes more, {held} s of at most release.follow.wait_for_call_s {limit}"))
}

/// Why a commit is not switched to for a row it does not fit or for what main took back since, and what to ask for in its place; None: nothing.
fn taken_since(s: &ReleaseFollowerSettings, host: &mut dyn Host, live: &str, sha: &str, tip: &str) -> Result<Option<String>, String> {
    let rows = release_follow_rows::standing(s);
    if let Some(row) = release_follow_rows::refuses(&rows, host, &s.repo, sha) {
        let send = newest_fit(s, host, live, tip)?.map_or_else(|| "no commit of it fits yet".to_owned(), |(_, c)| format!("{} is the newest that fits every row", short(&c)));
        return Ok(Some(format!("{}{UNWANTED}{row}. Main is at {}; {send}", short(sha), short(tip))));
    }
    let Some((why, by)) = taken_back_by(host, &s.repo, live, sha, tip)? else { return Ok(None) };
    // The first commit without it may bring another one that main took back later: then the one after that take-out.
    let mut clean = by;
    while let Some(at) = &clean {
        match taken_back_by(host, &s.repo, live, at, tip)? {
            Some((_, later)) if later != clean => clean = later,
            Some(_) => clean = None,
            None => break,
        }
    }
    let send = clean.map_or_else(|| "no commit of it is without that yet".to_owned(), |c| format!("send {} instead", short(&c)));
    Ok(Some(format!("{}{UNWANTED}{why}. Main is at {}; {send}, or wait for the next release", short(sha), short(tip))))
}

/// Main as the remote has it now, for one asked for by name right after it landed.
pub fn read_main(s: &ReleaseFollowerSettings, host: &mut dyn Host) -> Result<(), String> {
    if unwatched(s) { return Ok(()); }
    fetch_main(host, &s.repo, &mut FollowFact::Other { name: "error".to_owned(), why: None })
}

pub(crate) fn short(sha: &str) -> &str { sha.get(..12).unwrap_or(sha) }

pub fn guard_estate(root: &Path) -> Result<(), String> {
    for link in ["current", "front"] {
        if std::fs::symlink_metadata(root.join(link)).is_ok() {
            return Err(format!("{} holds {link}: that is a legacy release estate, and the release follower never writes there", root.display()));
        }
    }
    Ok(())
}

/// The release sha the front unit's drop-in names (`.../releases/<sha>/bin/fleetd`).
pub fn live_sha(drop_in: &str) -> Option<String> {
    drop_in_release(drop_in)?.file_name()?.to_str().map(str::to_owned)
}

/// The absolute release directory in front-swap's ExecStart (including its optional env wrapper).
fn drop_in_release(drop_in: &str) -> Option<&Path> {
    drop_in.lines().filter_map(|l| l.strip_prefix("ExecStart=")).find_map(|argv| {
        argv.split_ascii_whitespace().find_map(|word| {
            let release = Path::new(word.strip_suffix("/bin/fleetd")?);
            let sha = release.file_name()?.to_str()?;
            (release.is_absolute() && release.parent()?.file_name()?.to_str()? == "releases"
                && sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit())).then_some(release)
        })
    })
}

/// Render the follower's own units and, with the route handoff on (`release.follow.route_units`), the route timer
/// fragments from `rel`, then reload the manager once for both — in this process: [`rerender_units`] on the release
/// `live` already names, or a green flip whose settings name no fleet global. A flip with one hands the render to the
/// release it selected instead ([`flip_units`]); the line keeps the route writer's per-fragment observations.
fn publish_units(s: &ReleaseFollowerSettings, host: &mut dyn Host, lock: &InheritedLock, rel: &Path, cwd: &Path, now: u64) -> Result<String, String> {
    let (summary, installed) = unit_pass(s, host, rel, now)?;
    fenced(host, lock, &["systemctl", "--user", "daemon-reload"], cwd).map_err(|e| format!("follower-unit reload still pending: {e}{summary}"))?;
    let first_runs = crate::route_unit_install::first_run_new_timers(s, host, rel, &installed, cwd);
    Ok(format!("{summary}{first_runs}"))
}

/// The render half of [`publish_units`] and [`flip_units`]: the follower's own units, the route timer fragments and the
/// resident units from `rel`, with the route writer's per-fragment observations. No command runs here, so the release
/// flipped to and the follower that spawned it render the same files. The lead is told once of the timers that release
/// ships and nobody installed.
fn unit_pass(s: &ReleaseFollowerSettings, host: &mut dyn Host, rel: &Path, now: u64) -> Result<(String, Vec<String>), String> {
    write_units(s, rel)?;
    let (route_units, installed) = match &s.route_unit_global {
        None => (format!("; route timer fragments: {ROUTE_UNITS_KEY} is off"), Vec::new()),
        Some(global) => match crate::route_unit_install::refresh(s, rel, global, now, true) {
            Ok((line, missing, installed)) => (line + &tell_missing(s, host, &missing), installed),
            Err(e) => (format!("; route timer fragments not refreshed: {e}"), Vec::new()),
        },
    };
    let resident_units = crate::route_unit_install::refresh_resident_units(s, rel, true)
        .unwrap_or_else(|e| format!("; resident units not refreshed: {e}"));
    let stale_note = rel
        .file_name()
        .and_then(|n| n.to_str())
        .map(|live| crate::route_unit_install::stale_daemons_note(Path::new("/proc"), &s.estate_root, live))
        .unwrap_or_default();
    Ok((format!("{route_units}{resident_units}{stale_note}"), installed))
}

pub fn flip_units(s: &ReleaseFollowerSettings, host: &mut dyn Host, rel: &Path, cwd: &Path, now: u64) -> Result<String, String> {
    let (summary, installed) = unit_pass(s, host, rel, now)?;
    let words = ["systemctl", "--user", "daemon-reload"];
    command_result(&words, host.run(&argv(&words), cwd))
        .map_err(|e| format!("follower-unit reload still pending: {e}{summary}"))?;
    let first_runs = crate::route_unit_install::first_run_new_timers(s, host, rel, &installed, cwd);
    Ok(format!("{summary}{first_runs}"))
}

pub fn rerender_units(s: &ReleaseFollowerSettings, host: &mut dyn Host, now: u64, dry_run: bool) -> Result<String, String> {
    guard_estate(&s.estate_root)?;
    let lock = match InheritedLock::try_exclusive(&s.estate_root.join("follow.lock")) {
        Ok(g) => g,
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return Err(format!("{}; nothing rendered", lock_held(&e))),
        Err(e) => return Err(format!("follow.lock: {e}; nothing rendered")),
    };
    if pending_activation(s)?.is_some() {
        return Err("a pending activation must recover before units are rendered".to_owned());
    }
    let live = front_live_sha(s)?;
    let link = s.estate_root.join(LIVE_LINK);
    let linked = std::fs::read_link(&link).map_err(|e| format!("{}: {e}; nothing rendered", link.display()))?;
    if linked != Path::new("releases").join(&live) {
        return Err(format!("{} names {}, not the front's release {}; nothing rendered", link.display(), linked.display(), short(&live)));
    }
    let rel = s.estate_root.join("releases").join(&live);
    require_route_scheduler_guard(s, host, &rel).map_err(|e| format!("{e}; nothing rendered"))?;
    if dry_run {
        let route = match &s.route_unit_global {
            None => format!("; route timer fragments: {ROUTE_UNITS_KEY} is off"),
            Some(global) => crate::route_unit_install::refresh(s, &rel, global, now, false).map(|(line, _, _)| line)
                .unwrap_or_else(|e| format!("; route timer fragments not planned: {e}")),
        };
        let resident = crate::route_unit_install::refresh_resident_units(s, &rel, false)
            .unwrap_or_else(|e| format!("; resident units not planned: {e}"));
        let stale = crate::route_unit_install::stale_daemons_note(Path::new("/proc"), &s.estate_root, &live);
        return Ok(format!("dry run, nothing written: units from {}{route}{resident}{stale}", short(&live)));
    }
    let route = publish_units(s, host, &lock, &rel, &s.estate_root, now)?;
    Ok(format!("units rendered from {}{route}", short(&live)))
}

/// The follower's service and timer for a caller without a fleet global directory.
pub fn render_units(release_dir: &Path, channel: &str) -> (String, String) {
    tick_units(release_dir, channel, "run", 7200)
}

/// The names the follower and lag units also answer to:
/// `Alias=` in the unit's [Install], made a link by `systemctl enable`, which starts nothing. The file keeps its old
/// name, so every reader of the old name is unchanged. Down path: drop the Alias lines, daemon-reload, `reenable` the
/// timers and `disable` the services; that removes the alias links and leaves the timers active.
pub const UNIT_ALIAS: &str = "fleet-release-follow";
const LAG_UNIT_ALIAS: &str = "fleet-release-lag";

fn tick_units(release_dir: &Path, channel: &str, verb: &str, timeout: u64) -> (String, String) {
    let rel = release_dir.display();
    let (base, alias) = if verb == "lag" { (lag_unit_base(channel), LAG_UNIT_ALIAS) } else { (unit_base(channel), UNIT_ALIAS) };
    let service = format!("[Unit]\nDescription={base} for {rel}\n\n[Service]\nType=oneshot\nWorkingDirectory={rel}\nEnvironment=PATH=%h/.local/bin:/usr/local/bin:/usr/bin:/bin\nNice=19\nIOSchedulingClass=idle\nCPUQuota=50%\nSlice=fleet.slice\nMemoryMax=2G\nMemorySwapMax=0\nTimeoutStartSec={timeout}\nExecStart={rel}/bin/fleetd tick release follow {verb} --channel {channel} --timer\n\n[Install]\nAlias={alias}.service\n");
    let timer = format!("[Unit]\nDescription={base} every {TICK_S}s\n\n[Timer]\nOnBootSec=15min\nRandomizedDelaySec=0\nOnUnitActiveSec={TICK_S}s\nUnit={base}.service\n\n[Install]\nWantedBy=timers.target\nAlias={alias}.timer\n");
    (service, timer)
}

// writes: ~/.config/systemd/user; shipped release.follow.enabled
fn write_units(s: &ReleaseFollowerSettings, rel: &Path) -> Result<(), String> {
    // The tick always passes the fleet global in hook_homes, even when route timer ownership is off.
    // Only the follower gets the build/deploy budget; lag must still page during a long build.
    let follow = s.hook_homes.as_deref()
        .and_then(|global| fleet_setting(global, "releasefollow.timeout_s"))
        .and_then(|value| value.as_u64().filter(|seconds| *seconds > 0))
        .map_or_else(|| render_units(rel, &s.channel), |seconds| tick_units(rel, &s.channel, "run", seconds));
    for (base, (service, timer)) in [(unit_base(&s.channel), follow), (lag_unit_base(&s.channel), tick_units(rel, &s.channel, "lag", TICK_S))] {
        for (name, body) in [(format!("{base}.service"), service), (format!("{base}.timer"), timer)] {
            fleetd_infra::fs::replace_atomic(&s.unit_dir.join(&name), body.as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o644 }).map_err(|e| format!("{name}: {e}"))?;
        }
    }
    Ok(())
}

fn argv(words: &[&str]) -> Vec<String> { words.iter().map(|w| (*w).to_owned()).collect() }

fn ok(host: &mut dyn Host, words: &[&str], cwd: &Path) -> Result<String, String> {
    command_result(words, host.run(&argv(words), cwd))
}

fn fenced(host: &mut dyn Host, lock: &InheritedLock, words: &[&str], cwd: &Path) -> Result<String, String> {
    command_result(words, host.run_fenced(&argv(words), cwd, lock))
}

fn command_result(words: &[&str], (code, out): (i32, String)) -> Result<String, String> {
    if code == 0 { Ok(out) } else { Err(format!("{} exit {code}: {}", words.join(" "), out.trim().chars().rev().take(400).collect::<String>().chars().rev().collect::<String>())) }
}

/// Ask once more after a timeout, or when another fetch beat this one to the ref, before deciding from main. Only the command, exit code and classified
/// failure go to the pager: the local diagnostic can include a private remote URL.
fn fetch_main(host: &mut dyn Host, repo: &Path, fact: &mut FollowFact) -> Result<(), String> {
    let path = repo.display().to_string();
    let fetch = ["git", "-C", &path, "fetch", "-q", "origin", "main"];
    let args = argv(&fetch);
    let timed_out = |code: i32, output: &str| {
        let lower = output.to_ascii_lowercase();
        code == -2 || lower.contains("timed out") || lower.contains("timeout")
    };
    let (mut code, mut output) = host.run(&args, repo);
    let beaten = code != 0 && (output.contains("incorrect old value provided") || output.contains("cannot lock ref"));
    let retry = code != 0 && timed_out(code, &output);
    if retry || beaten { (code, output) = host.run(&args, repo); }
    if code != 0 {
        let failure = if timed_out(code, &output) { "timed out" } else { "failed" };
        let again = if retry { " after one timeout retry" } else if beaten { " after another fetch beat it to the ref once" } else { "" };
        *fact = FollowFact::Other { name: "error".into(), why: Some(format!(
            "git fetch -q origin main exit {code}: {failure}{again}; lag uses cached origin/main")) };
    }
    command_result(&fetch, (code, output)).map(|_| ())
}

pub(crate) fn git(host: &mut dyn Host, repo: &Path, words: &[&str]) -> Result<String, String> {
    let mut all = vec!["env", "GIT_CONFIG_GLOBAL=/dev/null", "git", "-C"];
    let r = repo.display().to_string();
    all.push(&r);
    all.extend_from_slice(words);
    ok(host, &all, repo).map(|s| s.trim().to_owned())
}

fn unit_prop(host: &mut dyn Host, unit: &str, prop: &str, cwd: &Path) -> String {
    match ok(host, &["systemctl", "--user", "show", "--value", "-p", prop, unit], cwd) { Ok(v) => v.trim().to_owned(), Err(e) => format!("unread: {e}") }
}

impl FollowState {
    /// The reading kept from the last release that passed its watch, where it is what a flip away from `live` is judged
    /// against: `live` passed none, and the reading is under a day old. A reading of `live` would then be thrown away,
    /// so none is taken: a cure asked for by name waited 413 s for one.
    fn kept_reading(&self, live: &str, now: u64) -> Option<&(u64, Baseline)> {
        let passed = self.watch.as_ref().is_none_or(|w| w.sha != live)
            && self.watch_ends.iter().rev().find(|e| e.sha == live).is_some_and(|e| e.outcome == WatchOutcome::Passed);
        self.passed_baseline.as_ref().filter(|(at, _)| !passed && at.saturating_add(release_follow_watch::READING_KEPT_S) > now)
    }

    /// The pre-flip reading a flip away from `live` at `now` is judged against: `fresh`, live's own, when live passed its
    /// watch, else the one the last passed release left. A release cut short vouches for nothing: read as the measure, a series
    /// of them took a slow drift step by step. A day old, or with none on record, the fresh reading starts the record anew.
    /// -> the reading, and a note when it is not live's own.
    fn judged_from(&mut self, live: &str, fresh: Option<Baseline>, now: u64) -> (Option<Baseline>, String) {
        if let Some((at, kept)) = self.kept_reading(live, now) {
            return (Some(kept.clone()), format!("; {} passed no watch, so the pre-flip reading is the one from {} s ago", short(live), now.saturating_sub(*at)));
        }
        if let Some(b) = &fresh { self.passed_baseline = Some((now, b.clone())); }
        (fresh, String::new())
    }

    /// A clock that stepped back leaves stamps in the future, and every wait counted from one lasted until the clock
    /// reached it again. A wait is counted from now at the latest.
    fn no_stamp_after(&mut self, now: u64) {
        for at in [self.last_flip_at.as_mut(), self.setback.as_mut().map(|b| &mut b.at), self.watch.as_mut().map(|w| &mut w.armed_at)].into_iter().flatten() {
            *at = (*at).min(now);
        }
    }
}

fn load_state(path: &Path) -> Result<FollowState, String> {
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

fn save_state(path: &Path, state: &FollowState) -> Result<(), String> {
    // The per-commit history rides every checkpoint. Keep its pairs compact on disk.
    save_encoded(path, serde_json::to_vec(state))
}

pub(crate) fn save_json(path: &Path, state: &impl Serialize) -> Result<(), String> {
    save_encoded(path, serde_json::to_vec_pretty(state))
}

// writes: fleet's own
fn save_encoded(path: &Path, encoded: serde_json::Result<Vec<u8>>) -> Result<(), String> {
    let body = encoded.map_err(|e| e.to_string())?;
    fleetd_infra::fs::replace_atomic(path, &body, fleetd_infra::fs::ReplaceOptions { mode: 0o600 }).map_err(|e| format!("write {}: {e}", path.display()))
}

fn activation_path(s: &ReleaseFollowerSettings) -> PathBuf { s.estate_root.join("follow-activation.json") }

fn pending_activation(s: &ReleaseFollowerSettings) -> Result<Option<Activation>, String> {
    let path = activation_path(s);
    match fleetd_infra::fs::read_regular(&path) {
        Ok(data) => serde_json::from_slice(&data).map_err(|e| format!("parse {}: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("read {}: {e}", path.display())),
    }
}

/// The release a front's executable (`releases/<sha>/bin/fleetd`) belongs to.
fn release_of(exe: &Path) -> Option<&str> {
    exe.ancestors().nth(2)?.file_name()?.to_str().filter(|sha| sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn release_bin(s: &ReleaseFollowerSettings, sha: &str) -> PathBuf {
    s.estate_root.join("releases").join(sha).join("bin/fleetd")
}

fn require_drained(host: &mut dyn Host, front: &FrontIdentity) -> Result<(), String> {
    if front.is_nobody() { return Ok(()); }
    if host.front_gone(front.pid, front.start_ticks, &front.boot_id)? { return Ok(()); }
    Err(format!("the previous front pid {} has not drained", front.pid))
}

/// The accept gate a reloading front opens beside its socket and removes when the handover ends either way (fleetd-front
/// handover.rs `GATE_SOCK`), under the front's state root.
const FRONT_GATE_REL: &str = "run/gate.sock";

/// Seconds a rollback's front-swap waits for the previous release to serve: the candidate still serves meanwhile.
const ROLLBACK_SWAP_WAIT_S: &str = "60";

/// The front that serves now, when it is ready, runs the recorded previous image, and is the pre-flip process or one that
/// started after that process drained.
fn previous_serves(s: &ReleaseFollowerSettings, host: &mut dyn Host, a: &Activation, exe: &Path) -> Option<FrontIdentity> {
    if serves(host, s, &a.from, &s.repo) != Ok(true) { return None; }
    let serving = sample_front(host, s, exe, &s.repo).ok()?;
    let previous = host.running_image(serving.pid).is_ok_and(|image| image == a.prior_image) && (serving.pid == a.before.pid && serving.start_ticks == a.before.start_ticks || require_drained(host, &a.before).is_ok());
    previous.then_some(serving)
}

/// Whether the unit manager's loaded `ExecStart` for `unit` names `exe` (exact argv word, with or without an
/// `/usr/bin/env` wrapper). Systemd's `NeedDaemonReload` checks `st_mtim > dropin_mtime` (`unit.c`), so a put-back
/// that moves an older mtime back (e.g. `front-swap`'s `cp -p` + `mv -f`) without completing `daemon-reload` reports
/// `NeedDaemonReload=no` while the manager still holds the candidate's `ExecStart`.
fn unit_exec_has(host: &mut dyn Host, unit: &str, exe: &Path, cwd: &Path) -> bool {
    let exe = exe.to_string_lossy();
    unit_prop(host, unit, "ExecStart", cwd)
        .split_whitespace()
        .any(|w| w == exe.as_ref() || w.strip_prefix("argv[]=") == Some(exe.as_ref()))
}

/// Seconds a rejected candidate that no longer serves is given to leave (its stop budget and exit tail, twice over).
const CANDIDATE_DRAIN_S: u32 = 15;

/// Whether no process of the front's unit runs the rejected candidate any more. Read from the unit's cgroup: a tick that
/// died after the candidate gave the socket back left no record of its pid. What does not read is no proof.
fn candidate_left(s: &ReleaseFollowerSettings, host: &mut dyn Host, a: &Activation) -> Result<bool, String> {
    let group = unit_prop(host, &s.front_unit, "ControlGroup", &s.repo);
    if !group.starts_with('/') { return Err(format!("{}'s cgroup did not read: {group:?}", s.front_unit)); }
    let candidate = release_bin(s, &a.to);
    let pids = ok(host, &["cat", &format!("/sys/fs/cgroup{group}/cgroup.procs")], &s.repo)?;
    Ok(!pids.split_whitespace().filter_map(|p| p.parse().ok()).any(|pid| host.exe_of(pid).is_some_and(|exe| same_file(&exe, &candidate))))
}

/// Restart the front's unit. A unit that gave up starting (its start limit) refuses even a restart until it is reset.
fn restart_front(s: &ReleaseFollowerSettings, host: &mut dyn Host, lock: &InheritedLock, cwd: &Path) -> Result<String, String> {
    if let Err(e) = fenced(host, lock, &["systemctl", "--user", "reset-failed", "--", &s.front_unit], cwd) { eprintln!("release follow: {e}"); }
    fenced(host, lock, &["systemctl", "--user", "restart", "--", &s.front_unit], cwd)
}

/// The way back when no front answers: there is no socket to hand over, and scripts/front-swap refuses a unit with no main
/// process. The unit's own drop-in takes the release's binary in the place of the one before it, and the unit is
/// restarted. [`rollback_prepared`] undoes it.
// writes: ~/.config/systemd/user; shipped release.follow.enabled
fn cold_start(s: &ReleaseFollowerSettings, host: &mut dyn Host, lock: &InheritedLock, a: &Activation, cwd: &Path) -> Result<String, String> {
    let drop = front_drop_in_path(s);
    let prior = std::str::from_utf8(&a.prior_drop_in).map_err(|e| format!("{}: {e}", drop.display()))?;
    let (from, to) = (release_bin(s, &a.from).display().to_string(), release_bin(s, &a.to).display().to_string());
    if !prior.contains(&from) { return Err(format!("{} does not name {from}", drop.display())); }
    fleetd_infra::fs::replace_atomic(&drop, prior.replace(&from, &to).as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: a.prior_drop_in_mode })
        .map_err(|e| format!("{}: {e}", drop.display()))?;
    fenced(host, lock, &["systemctl", "--user", "daemon-reload"], cwd)?;
    restart_front(s, host, lock, cwd)
}

/// Put the front back on the release before the flip. -> the front that serves it, or nobody when none did before.
// writes: ~/.config/systemd/user; shipped release.follow.enabled
fn rollback_prepared(s: &ReleaseFollowerSettings, host: &mut dyn Host, lock: &InheritedLock, a: &Activation) -> Result<FrontIdentity, String> {
    let cwd = &s.repo;
    let exe = release_bin(s, &a.from);
    let drop = front_drop_in_path(s);
    let (current, _, metadata) = fleetd_infra::fs::read_no_follow_meta(&drop, u64::MAX, false)
        .map_err(|e| format!("{}: {e}", drop.display()))?;
    if current != a.prior_drop_in {
        let text = std::str::from_utf8(&current).map_err(|e| format!("{}: {e}", drop.display()))?;
        let candidate = release_bin(s, &a.to);
        if drop_in_release(text) != candidate.parent().and_then(Path::parent) {
            return Err(format!("{} was changed outside the pending activation", drop.display()));
        }
    }
    let mut restored = false;
    if current != a.prior_drop_in || metadata.permissions().mode() & 0o777 != a.prior_drop_in_mode {
        fleetd_infra::fs::replace_atomic(&drop, &a.prior_drop_in, fleetd_infra::fs::ReplaceOptions { mode: a.prior_drop_in_mode })
            .map_err(|e| format!("restore {}: {e}", drop.display()))?;
        restored = true;
    }
    // Put the configuration back independently of whether the previous image is still safe to start.
    if fleetd_infra::crypto::sha256_file(&exe).map_err(|e| format!("{}: {e}", exe.display()))? != a.prior_image {
        return Err(format!("{} no longer holds the previous running image; drop-in restored but manager not reloaded", exe.display()));
    }
    // Restored bytes always need a manager reload, and so does a manager whose loaded ExecStart does not name the
    // previous release (NeedDaemonReload only checks st_mtim > dropin_mtime, so an older mtime put back before
    // daemon-reload reports "no" while the manager still holds the candidate). A manager that already read this drop-in
    // needs none (one takes seconds here, in which no call gets its scope).
    if restored || unit_prop(host, &s.front_unit, "NeedDaemonReload", cwd) != "no" || !unit_exec_has(host, &s.front_unit, &exe, cwd) {
        fenced(host, lock, &["systemctl", "--user", "daemon-reload"], cwd)?;
    }
    // While a handover's gate stands beside the socket, a reload already delivered can still be building a candidate, so
    // the ready process is uncertain. With none open: a ready front of the previous image is the restored front
    // (front-swap put it back, or the front never left), and only the record is left to settle.
    let handover_open = s.front_state_root.join(FRONT_GATE_REL).exists();
    if let Some(serving) = (!handover_open).then(|| previous_serves(s, host, a, &exe)).flatten() {
        for _ in 0..CANDIDATE_DRAIN_S {
            if candidate_left(s, host, a)? { return Ok(serving); }
            host.sleep(1);
        }
        eprintln!("release follow: {} serves the previous release, and the rejected candidate still runs in it; it is restarted", s.front_unit);
    }
    // A ready candidate gives the socket back the way it took it, with no gap. One that does not (or has not drained
    // after handing the socket back) is restarted below.
    if !handover_open && serves(host, s, &a.to, cwd) == Ok(true) {
        if let Ok(candidate) = sample_front(host, s, &release_bin(s, &a.to), cwd) {
            let swap = fenced(host, lock, &["sh", "scripts/front-swap", "--unit", &s.front_unit, "--state-root", &s.front_state_root.display().to_string(),
                "--wait", ROLLBACK_SWAP_WAIT_S, &exe.display().to_string()], cwd);
            if fleetd_infra::fs::read_regular(&drop).ok().as_ref() != Some(&a.prior_drop_in) {
                fleetd_infra::fs::replace_atomic(&drop, &a.prior_drop_in, fleetd_infra::fs::ReplaceOptions { mode: a.prior_drop_in_mode })
                    .map_err(|e| format!("restore {}: {e}", drop.display()))?;
                fenced(host, lock, &["systemctl", "--user", "daemon-reload"], cwd)?;
            }
            if let Some(serving) = previous_serves(s, host, a, &exe) {
                if require_drained(host, &candidate).is_ok() { return Ok(serving); }
            }
            if let Err(e) = swap { eprintln!("release follow: the candidate did not hand the socket back ({e}); {} is restarted", s.front_unit); }
        }
    }
    // Restart with group-wide retirement, never a second HUP on an uncertain process. Refuse a unit that cannot drain it.
    if unit_prop(host, &s.front_unit, "KillMode", cwd) != "control-group" {
        return Err("cannot recover an uncertain handover without KillMode=control-group".to_owned());
    }
    let serving = match restart_front(s, host, lock, cwd).and_then(|_| sample_front(host, s, &exe, cwd)) {
        Ok(serving) => serving,
        // The release before was down before the flip: its configuration is back, and waiting for it to serve would hold
        // every later cure behind this put-back.
        Err(e) if a.before.is_nobody() => {
            eprintln!("release follow: {} is back in {} and does not serve, as before the flip: {e}", short(&a.from), s.front_unit);
            return Ok(FrontIdentity::nobody());
        }
        Err(e) => return Err(e),
    };
    require_drained(host, &a.before)?;
    if host.running_image(serving.pid)? != a.prior_image || fleetd_infra::fs::read_regular(&drop).ok().as_ref() != Some(&a.prior_drop_in) {
        return Err("restored front or drop-in does not match the recorded preimage".to_owned());
    }
    Ok(serving)
}

/// Take a breached release back, once the front's drop-in names the relief release: the way out is forward, since undoing
/// the flip would serve the breached release again. The relief release served before, and until it is linked the front and
/// everything that reads live run two releases: it is certified at once, and a red answer (the breached release's load
/// still drains) is asked again inside release.follow.canary_s. A handover left open, a front that does not serve the relief
/// release and a breached process that does not drain are all settled by one restart onto it.
/// -> the ready front and the seconds its probe waited, or why the relief release cannot be kept (the flip is undone then,
/// so that a front serves).
fn finish_revert(s: &ReleaseFollowerSettings, host: &mut dyn Host, lock: &InheritedLock, a: &Activation) -> Result<(FrontIdentity, u64), String> {
    let (cwd, exe) = (&s.repo, release_bin(s, &a.to));
    let gate = s.front_state_root.join(FRONT_GATE_REL);
    // A tick that died before its swap: the breach still stands, and nothing judges it once this activation is closed.
    if front_live_sha(s)? == a.from && !gate.exists() {
        let swap = if a.before.is_nobody() { cold_start(s, host, lock, a, cwd) } else {
            fenced(host, lock, &["sh", "scripts/front-swap", "--unit", &s.front_unit, "--state-root", &s.front_state_root.display().to_string(), &exe.display().to_string()], cwd)
        };
        if let Err(e) = swap { eprintln!("release follow: the swap back to {} said {e}; the serving front judges it", short(&a.to)); }
    }
    if front_live_sha(s)? != a.to { return Err("the front does not flip to it".to_owned()); }
    let settled = (0..CANDIDATE_DRAIN_S).any(|_| {
        let over = !gate.exists() && serves(host, s, &a.to, cwd) == Ok(true) && require_drained(host, &a.before).is_ok();
        if !over { host.sleep(1); }
        over
    });
    if !settled {
        if unit_prop(host, &s.front_unit, "KillMode", cwd) != "control-group" {
            return Err("an uncertain handover is not restarted without KillMode=control-group".to_owned());
        }
        fenced(host, lock, &["systemctl", "--user", "daemon-reload"], cwd)?;
        restart_front(s, host, lock, cwd)?;
    }
    let serving = sample_front(host, s, &exe, cwd)?;
    require_drained(host, &a.before)?;
    let (rel, mut sat, mut asked) = (s.estate_root.join("releases").join(&a.to), 0, 0);
    // A relief front the manager has had to start again may be in a crash loop, and nothing watches it once it is linked: it
    // sits out the canary as the same process first. (A restart by hand sets the manager's count back to zero.)
    let started_before = if settled { a.before.restarts } else { 0 };
    if serving.restarts > started_before {
        host.sleep(s.canary_s);
        sat = s.canary_s;
    }
    while let Err(e) = certify_release(host, &rel, &s.hub_bin_names, &s.hook_sock) {
        if asked >= s.canary_s { return Err(format!("release not certified: {e}")); }
        let step = REVERT_PROBE_S.min(s.canary_s - asked);
        host.sleep(step);
        asked += step;
    }
    if sample_front(host, s, &exe, cwd)? != serving || front_live_sha(s)? != a.to {
        return Err("the ready process or configured release changed while it was certified".to_owned());
    }
    Ok((serving, sat + asked))
}

/// How often a trial looks for a commit asked for by name, and for a row against its own version.
const ASK_LOOK_S: u64 = 15;

/// Sit out the trial of `live`. A commit asked for by name meanwhile starts its build at once, under the key its
/// own follow replays: the trial holds the lock and the unit, so nobody else could, and the ask waited the trial
/// out before its build began. The build waits for nothing here and the trial for no build. -> a note for the
/// tick's line; the error is a row against `live` said since the switch from `from`.
fn trial(s: &ReleaseFollowerSettings, host: &mut dyn Host, state: &FollowState, live: &str, from: Option<&str>, clock: &TickClock) -> Result<String, String> {
    let (mut left, mut begun, mut said) = (s.canary_s, BTreeSet::new(), String::new());
    while left > 0 {
        let step = left.min(ASK_LOOK_S);
        host.sleep(step);
        left -= step;
        if let Some(row) = from.and_then(|from| release_follow_rows::ends_trial(s, host, live, from)) { return Err(row); }
        if !matches!(open_intents(s, clock.now()), Ok(open) if !open.is_empty()) { continue; }
        let Ok((sha, Some(_), ..)) = urgency(host, s, state, live, live, "origin/main", clock.now()) else { continue };
        if !begun.insert(sha.clone()) || release_bin(s, &sha).exists() { continue; }
        let generation = state.build_generation.get(&sha).copied().unwrap_or_default();
        said.push_str(&match crate::release_follower_build::prebuild(|w, d| host.run(w, d), &s.repo, &s.scratch, &sha, s.build_ask(), generation) {
            Ok(job) => format!("; {} was asked for by name during the trial and builds ({job})", short(&sha)),
            Err(e) => format!("; the build of {}, asked for by name during the trial, did not submit ({e}): its own follow submits it", short(&sha)),
        });
    }
    Ok(said)
}

/// Whom the version `sha` newly refuses, by the recorder's table. With `release.follow.watch_revert` off it is only said: the way
/// on when a refusal is right and the service is what must change.
fn refused_since(s: &ReleaseFollowerSettings, sha: &str, from: u64) -> crate::release_follow_callers::Look {
    let mut look = s.watch.callers.as_deref().map(|table| crate::release_follow_callers::look(table, sha, from)).unwrap_or_default();
    if !s.watch.revert { look.note = look.breach.take().or(look.note); }
    look
}

/// A commit asked for by name while this tick held the lock is deployed next, not at the timer's next tick: a start of the
/// unit meanwhile found it running and did nothing.
fn wake_for_ask(s: &ReleaseFollowerSettings, host: &mut dyn Host, state: &mut FollowState, clock: &TickClock) -> String {
    let now = clock.now();
    let asked = front_live_sha(s).and_then(|live| urgency(host, s, state, &live, &live, "origin/main", now));
    let Ok((sha, Some(_), ..)) = asked else { return String::new() };
    let at = now + ASK_WAKE_S;
    match host.schedule_wake(ASK_WAKE_S, &format!("{}-{at}", wake_unit_prefix(&s.channel))) {
        Ok(true) => { state.wake_at = Some(at); format!("; {} was asked for by name and is next", short(&sha)) }
        Ok(false) => String::new(),
        Err(why) => format!("; {} was asked for by name, and no wake for it ({why})", short(&sha)),
    }
}

/// Time for this tick's unit to end before it is started again.
const ASK_WAKE_S: u64 = 3;

/// Settle the activation a tick that died left open.
fn recover_pending(s: &ReleaseFollowerSettings, host: &mut dyn Host, lock: &InheritedLock, state: &mut FollowState, a: &mut Activation, now: u64, clock: &TickClock) -> Result<String, String> {
    let mut undone = String::new();
    if a.reverts_breached_release && matches!(a.phase, ActivationPhase::Prepared) {
        match finish_revert(s, host, lock, a) {
            Ok((ready, _)) => {
                a.phase = ActivationPhase::Committing { ready };
                save_json(&activation_path(s), a)?;
            }
            Err(why) => undone = format!("; the revert could not be finished: {why}"),
        }
    }
    resolve_pending(s, host, lock, state, a, now, clock).map(|l| format!("{l}{undone}")).map_err(|l| format!("{l}{undone}"))
}

fn resolve_pending(s: &ReleaseFollowerSettings, host: &mut dyn Host, lock: &InheritedLock, state: &mut FollowState, a: &Activation, now: u64, clock: &TickClock) -> Result<String, String> {
    let line = match &a.phase {
        ActivationPhase::Prepared => {
            let prior = rollback_prepared(s, host, lock, a).map_err(|e| format!("activation {} still needs rollback: {e}", short(&a.to)))?;
            // A row bars its version itself, and only while it stands.
            if a.row.is_none() { state.tried.insert(if a.reverts_breached_release { a.from.clone() } else { a.to.clone() }); }
            // A relief release that did not hold leaves the breached one serving: the way forward is not made to wait.
            let (to, from) = (short(&a.to), short(&a.from));
            let serves = if prior.is_nobody() { "does not serve either" } else { "serves" };
            if a.reverts_breached_release {
                end_breached_watch(state, &a.from, now);
                owe_page(state, revert_failed_key(&a.from), format!("the flip back to {to} did not hold; {from}, which breached its watch, {serves}"), now);
            } else {
                note_setback(state, clock.now());
                let why = a.row.as_ref().map_or("did not pass its flip and was rolled back".to_owned(), |row| format!("was taken back only for {row}; it may go live once that row is gone"));
                owe_page(state, format!("release-setback/{to}-rolled-back"), format!("release {to} {why}; {from} serves again"), now);
            }
            let note = journal_flip(s, a, FlipStep::PutBack(&prior), clock.now());
            format!("recovered: rolled back {} to {}{note}", short(&a.to), short(&a.from))
        }
        ActivationPhase::Committing { ready } => {
            let exe = release_bin(s, &a.to);
            let mut serving = sample_front(host, s, &exe, &s.repo)?;
            if !a.reverts_breached_release && !state.landed_to_live.contains_key(&a.to) && !state.acceptance_gaps.contains_key(&a.to) {
                // A restart is not the first handover. A recovered activation can only use the
                // exact process proven by the original canary, never its replacement's gate.
                let accepted = if &serving == ready {
                    accepted_at(&s.front_state_root.join("serve-phase.json"), ready, a.at, clock.now())
                } else { None };
                state.acceptance = Some((a.from.clone(), a.to.clone(), a.at, accepted));
            }
            require_drained(host, &a.before)?;
            if &serving != ready {
                // Its first trial was green: what is said against it now is said of a live version.
                trial(s, host, state, &a.to, None, clock)?;
                if sample_front(host, s, &exe, &s.repo)? != serving {
                    return Err("the green candidate restarted during its recovery canary; the activation is still pending".to_owned());
                }
            }
            let rel = exe.parent().and_then(Path::parent).ok_or("candidate has no release directory")?;
            // The operator may have opted into live-linked route timers since the candidate first passed its canary.
            require_route_scheduler_guard(s, host, rel)?;
            certify_release(host, rel, &s.hub_bin_names, &s.hook_sock)?;
            let certified = sample_front(host, s, &exe, &s.repo)?;
            if certified != serving || front_live_sha(s).ok().as_deref() != Some(&a.to) {
                return Err("the candidate's process or drop-in changed during finalization; the activation is still pending".to_owned());
            }
            serving = certified;
            let note = complete_green(s, host, lock, state, a, rel, &s.repo, now, clock)?;
            if a.reverts_breached_release {
                let (to, from) = (short(&a.to), short(&a.from));
                owe_page(state, format!("release-setback/{from}-reverted"), format!("release {from} breached its watch and was taken back; {to} serves again"), now);
            }
            return Ok(format!("followed: {} -> {}, canary green, pid {}{note}", short(&a.from), short(&a.to), serving.pid));
        }
    };
    save_state(&s.estate_root.join("follow-state.json"), state)?;
    save_json(&activation_path(s), &Option::<Activation>::None)?;
    Ok(line)
}

fn revert_failed_key(breached: &str) -> String { format!("release-setback/{}-revert-failed", short(breached)) }

const ACTIVATION_KEY: &str = "release-activation/";

/// The page an activation that is still open owes: one key and one text, whichever clock sends it.
fn activation_page(a: &Activation) -> (String, String) {
    let (to, from) = (short(&a.to), short(&a.from));
    (format!("{ACTIVATION_KEY}{to}-{}", a.at),
     format!("the flip {from} -> {to} is not settled: the front, live and the units can name two releases, and no release is followed until it settles. Read `fab release follow status` and the follower's journal"))
}

/// What a hold owes when main's tip is past the candidate: the tip, how many commits it runs ahead, and when the oldest
/// of them (the next candidate) has sat `release.follow.quiet_s`. Empty when the candidate is the tip.
/// -> the note, and the seconds until that next commit settles (None when the candidate is the tip, or is built already).
fn quiet_wait(host: &mut dyn Host, s: &ReleaseFollowerSettings, candidate: &str, tip: &str, built: bool, now: u64) -> Result<(String, Option<u64>), String> {
    if candidate == tip { return Ok((String::new(), None)); }
    let ahead = git(host, &s.repo, &["rev-list", "--count", &format!("{candidate}..{tip}")])?;
    if built { return Ok((format!("; main tip {} is {ahead} ahead of the candidate, whose build is kept: they ride the next release", short(tip)), None)); }
    let next = git(host, &s.repo, &["rev-list", "--first-parent", "--reverse", &format!("{candidate}..{tip}")])?;
    let next = next.lines().next().unwrap_or(tip).to_owned();
    let next_at: u64 = git(host, &s.repo, &["log", "-1", "--format=%ct", &next])?.parse().map_err(|e| format!("commit time: {e}"))?;
    let settles_in = (next_at + s.quiet_s).saturating_sub(now);
    Ok((format!("; main tip {} is {ahead} ahead of the candidate, none quiet for release.follow.quiet_s {} yet: the next, {}, settles in {settles_in} s",
        short(tip), s.quiet_s, short(&next)), Some(settles_in)))
}

/// Why follow.lock was not taken: contention (another follow or a hand mint holds it), or a lock file replaced while it
/// was taken (`fleetd_infra::fs::lock_replaced`, the error that carries a message).
fn lock_held(e: &std::io::Error) -> String {
    match e.get_ref() {
        Some(why) => format!("follow.lock: {why}"),
        None => "another follow or a hand mint holds follow.lock".to_owned(),
    }
}

/// The live process holding follow.lock: its pid, how long it has run, and the step follow-state.json last recorded. None
/// when the lock is free, or the process that took it is gone (a child that kept the descriptor is no follower).
fn lock_holder_words(s: &ReleaseFollowerSettings) -> Option<String> {
    let pid = fleetd_infra::fs::flock_holder(&s.estate_root.join("follow.lock"))?;
    // /proc counts start times in hundredths of a second (USER_HZ).
    let started = u64::try_from(fleetd_infra::proc::process_starttime(pid)?).ok()? / 100;
    // fail-open-allow: an unread uptime names no holder, so the silence pages as it did with a free lock
    let up = std::fs::read_to_string("/proc/uptime").ok()?.split(['.', ' ']).next()?.parse::<u64>().ok()?;
    let last = load_state(&s.estate_root.join("follow-state.json")).ok().and_then(|state| state.last);
    let step = last.map(|l| {
        let sha = l["candidate"].as_str().or_else(|| l["live"].as_str()).unwrap_or("unknown");
        format!(", last record: {} of {} at {}", l["action"].as_str().unwrap_or("unknown"), short(sha), l["at"])
    }).unwrap_or_default();
    Some(format!("follow.lock is held by pid {pid}, up {} s{step}", up.saturating_sub(started)))
}

pub fn run_tick(s: &ReleaseFollowerSettings, host: &mut dyn Host, now: u64) -> Result<String, String> {
    guard_estate(&s.estate_root)?;
    let lock = match InheritedLock::try_exclusive(&s.estate_root.join("follow.lock")) {
        Ok(g) => g,
        // The holder owns follow-state.json: this tick writes nothing, and the lag timer reads the lock's holder itself.
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return Ok(format!("hold: {}{}", lock_held(&e), lock_holder_words(s).map(|w| format!("; {w}")).unwrap_or_default())),
        Err(e) => return Err(format!("follow.lock: {e}")),
    };
    let state_path = s.estate_root.join("follow-state.json");
    let mut state = load_state(&state_path)?;
    state.no_stamp_after(now);
    // complete_green may have checkpointed the receipt just before the tick was interrupted.
    record_acceptance(s, host, &mut state);
    let tick_clock = match host.elapsed_clock() {
        Some(extra) => TickClock::new_with(now, Some(extra)),
        None => TickClock::new(now),
    };
    let ran_out = answer_run_out(s, host, now);
    if let Some(mut pending) = pending_activation(s)? {
        let line = recover_pending(s, host, &lock, &mut state, &mut pending, now, &tick_clock);
        record_acceptance(s, host, &mut state);
        let mut next = ran_out;
        if line.is_err() { let (key, body) = activation_page(&pending); owe_standing(&mut state, key, body, now); }
        else { next.push_str(&wake_for_ask(s, host, &mut state, &tick_clock)); }
        tell_lapsed(s, host, &mut state, tick_clock.now());
        return end_tick(s, host, &mut state, &state_path, line, next, None);
    }
    standing_ended(&mut state, ACTIVATION_KEY);
    tell_board(s, &mut state, now);
    let held = named_jobs(&state);
    let mut fact = FollowFact::Other { name: "error".to_owned(), why: Some("could not determine the next release".to_owned()) };
    let line = tick(s, host, &lock, &mut state, &state_path, &tick_clock, &mut fact);
    tell_lapsed(s, host, &mut state, tick_clock.now());
    record_acceptance(s, host, &mut state);
    let mut note = format!("{ran_out}{}", release_lag(s, host, &mut state, fact, tick_clock.now(), now));
    if let (Ok(None), Ok(live)) = (pending_activation(s), front_live_sha(s)) {
        let (rehearsing, rehearsed) = rehearse_held(s, host, &mut state, &live, tick_clock.now());
        note.push_str(&rehearsing);
        note.push_str(&crate::release_follow_cost::said(s, tick_clock.now()));
        // And the live release's staging proof: one background run per promoted release, started, never waited on. While a row
        // holds the switch, it proves the commit that is rehearsed instead.
        let mut proof = std::mem::take(&mut state.release_proof);
        let state_dir = state_path.parent().map(Path::to_path_buf).unwrap_or_default();
        let of = rehearsed.as_deref().map_or(release_follow_proof::Of::Live(&live), release_follow_proof::Of::Held);
        let (said, red) = release_follow_proof::converge(s, host, &mut proof, &state_dir, of, tick_clock.now(), &mut |r| {
            state.release_proof = r.clone();
            save_state(&state_path, &state)
        });
        note.push_str(&said);
        state.release_proof = proof;
        if let Some((sha, body)) = red { owe_page(&mut state, format!("release-proof:{sha}"), body, now); }
    }
    read_presses(s, host, &mut state, tick_clock.now());
    end_tick(s, host, &mut state, &state_path, line, note, Some(held))
}

const PRESSES_KEPT: usize = 32;
const PRESSES_WAIT_S: u64 = 7200;
const CONSOLE_KEEPER: &str = "fleet-demotb-claude";

/// Each version the follower builds gets one job of console_presses, submitted right behind its build. It holds nothing.
fn keep_press(state: &mut FollowState, sha: &str, submitted: Result<String, String>, now: u64) {
    let (job, said) = match submitted {
        Ok(job) => (Some(job), None),
        Err(why) => (None, Some(format!("not run: {why}"))),
    };
    state.presses.insert(sha.to_owned(), Press { job, at: now, said });
    while state.presses.len() > PRESSES_KEPT {
        let Some(oldest) = state.presses.iter().min_by_key(|(_, p)| p.at).map(|(k, _)| k.clone()) else { break };
        state.presses.remove(&oldest);
    }
}

/// Read each open run. A red one is one line to the console's keeper, once: its answer is kept before the next tick.
fn read_presses(s: &ReleaseFollowerSettings, host: &mut dyn Host, state: &mut FollowState, now: u64) {
    let open: Vec<_> = state.presses.iter().filter(|(_, p)| p.said.is_none()).filter_map(|(sha, p)| Some((sha.clone(), p.job.clone()?, p.at))).collect();
    for (sha, job, at) in open {
        let said = match crate::release_follower_build::pressed(|w, d| host.run(w, d), &s.scratch, &job) {
            Some(said) => said,
            None if now.saturating_sub(at) >= PRESSES_WAIT_S => "not run: no answer from fab in 2 h".to_owned(),
            None => continue,
        };
        if let Some(line) = said.strip_prefix("red: ") {
            let body = format!("version {} did not pass the press of every console button ({job}): {line}. Nothing was held.", short(&sha));
            tell_asker(host, state, format!("console-presses/{}", short(&sha)), CONSOLE_KEEPER, &body, now);
        }
        if let Some(p) = state.presses.get_mut(&sha) { p.said = Some(said); }
    }
}

/// The builds `state` names: its build and its prebuild.
fn named_jobs(state: &FollowState) -> BTreeSet<String> {
    state.build_job.iter().chain(state.prebuild.iter().filter_map(|p| p.job.as_ref())).cloned().collect()
}

/// Every tick that held the lock ends here: the owed pages go out, what is still owed is remembered, and the line says both.
/// `held`: the builds the state named as the tick began; None, for a tick that settled an activation, prunes no output.
fn end_tick(s: &ReleaseFollowerSettings, host: &mut dyn Host, state: &mut FollowState, path: &Path, line: Result<String, String>, mut note: String, held: Option<BTreeSet<String>>) -> Result<String, String> {
    note.push_str(&deliver_owed(s, host, state));
    let saved = save_state(path, state);
    // Last, and only on a record that stands: what the state named as the tick began or names now stays, and an activation
    // still pending keeps everything.
    if let Some(mut held) = held.filter(|_| s.enabled && saved.is_ok() && matches!(pending_activation(s), Ok(None))) {
        held.extend(named_jobs(state));
        note.push_str(&release_follow_outputs::prune(&s.outputs, &s.scratch, &held));
    }
    let line = line.map(|l| format!("{l}{note}")).map_err(|l| format!("{l}{note}"));
    match saved { Ok(()) => line, Err(e) => Err(match line { Ok(l) | Err(l) => format!("{l}; {e}") }) }
}

/// The tick's one clock: the caller's wall reading (its `start`) and the tick's own start, so every judgement reads ONE value (`now`) and a step that outlives the interval is judged on the clock it ends at.
#[derive(Clone)]
pub struct TickClock {
    base: u64,
    started: std::time::Instant,
    extra: Option<std::sync::Arc<std::sync::atomic::AtomicU64>>,
}

impl TickClock {
    pub fn new(base: u64) -> Self { Self { base, started: std::time::Instant::now(), extra: None } }
    fn new_with(base: u64, extra: Option<std::sync::Arc<std::sync::atomic::AtomicU64>>) -> Self {
        Self { base, started: std::time::Instant::now(), extra }
    }
    /// The clock the caller handed the tick (the value the tick's decision began on).
    pub fn start(&self) -> u64 { self.base }
    /// The wall reading now, advanced by everything the tick has spent so far.
    pub fn now(&self) -> u64 {
        let extra = self.extra.as_ref().map_or(0, |a| a.load(std::sync::atomic::Ordering::Acquire));
        self.base.saturating_add(self.started.elapsed().as_secs()).saturating_add(extra)
    }
}

/// The tick under the lock, with no pending activation. `fact` is what it ended on, in the release-lag page's words.
#[allow(clippy::too_many_arguments)]
fn tick(s: &ReleaseFollowerSettings, host: &mut dyn Host, lock: &InheritedLock, state: &mut FollowState, state_path: &Path,
    tick_clock: &TickClock, fact: &mut FollowFact) -> Result<String, String> {
    let live = front_live_sha(s)?;
    // The watch on the last green flip judges the serving front first (a release that made the hub unusable goes back before
    // anything else moves), and the reading opens the next flip's pre-flip baseline.
    let (reading, watch_note, reverted) = judge_live(s, host, lock, state, &live, tick_clock, false);
    if let Some(line) = reverted { return taken_back(state, state_path, fact, &live, tick_clock, line); }
    let opening = reading.and_then(Result::ok);
    let prior = std::mem::replace(&mut state.sample, opening.clone());
    let reconcile_note = match reconcile_live_link(host, s, &live) {
        // Healed: the same split is news again.
        Ok(()) => {
            standing_ended(state, SPLIT_KEY);
            // A flip moves the hooks itself; this finds what it could not move, and a release another hand put live.
            s.hook_homes.as_deref().map(|global| converge_hooks(host, lock, &s.estate_root.join("releases").join(&live), global, &s.estate_root)).unwrap_or_default()
        }
        Err(e) => {
            let linked = std::fs::read_link(s.estate_root.join(LIVE_LINK)).ok()
                .and_then(|p| p.file_name().map(|n| short(&n.to_string_lossy()).to_owned())).unwrap_or_else(|| "nothing".to_owned());
            owe_standing(state, format!("{SPLIT_KEY}{}-{linked}-{}", short(&live), state.last_flip_at.unwrap_or_default()),
                format!("the front runs {} and live names {linked}, and live cannot move: the units and seats that read live run another release than the front. Read `fab release follow status` and the follower's journal", short(&live)), tick_clock.now());
            format!("; {e}")
        }
    };
    // Under `release.watch` none origin is not asked; a flip under way is still judged against the ref already here.
    if !unwatched(s) { fetch_main(host, &s.repo, fact)?; }
    // Every judgement past the fetch reads the clock as it is now, not as the tick's caller handed it.
    let now = tick_clock.now();
    let rows_note = release_follow_rows::settle(s, host, state, &live, now);
    let tip = git(host, &s.repo, &["rev-parse", "origin/main"])?;
    let quiet_before = format!("--before=@{}", now.saturating_sub(s.quiet_s));
    let settled = git(host, &s.repo, &["rev-list", "-1", "--first-parent", &quiet_before, "origin/main"])?;
    let settled = if settled.is_empty() { tip.clone() } else { settled };
    // A cure moves the candidate past the quiet pick: an open break-glass intent.
    let (main, urgent, intents, urgency_note) = urgency(host, s, state, &live, &settled, &tip, now)?;
    let prior_prebuild = state.prebuild.clone();
    let (main, prebuilt_note) = if urgent.is_none() { ordinary_pick(s, host, state, &live, main, &tip)? } else { (main, String::new()) };
    // A first-parent walk can enter a side branch when a land merged main into its tip.
    // Check the final pick (including a cure or replayed pre-build) before any build or flip.
    // The watch's explicit recovery above is deliberately not a forward deployment.
    let (main, ancestry_note) = if main == live || carries_live(host, &s.repo, &live, &main)? {
        (main, String::new())
    } else {
        if main == tip || !carries_live(host, &s.repo, &live, &tip)? {
            return Err(format!("main {} does not contain live {}; refusing a rollback", short(&tip), short(&live)));
        }
        let note = format!("; skipped {} without live {}; using main {}", short(&main), short(&live), short(&tip));
        (tip.clone(), note)
    };
    let reconcile_note = format!("{urgency_note}{prebuilt_note}{ancestry_note}{reconcile_note}{watch_note}{rows_note}");
    let behind: u64 = git(host, &s.repo, &["rev-list", "--count", &format!("{live}..{main}")])?.parse().map_err(|e| format!("rev-list count: {e}"))?;
    let main_at: u64 = git(host, &s.repo, &["log", "-1", "--format=%ct", &main])?.parse().map_err(|e| format!("commit time: {e}"))?;
    let chosen = choose(&live, &main, behind, now.saturating_sub(main_at), now, state, s, urgent.as_ref());
    let (decision, clock) = match chosen {
        // An ordinary follow waits until the live release stood its watch (release_follow_watch::holds) or the watch ended; a
        // cure does not. The current tip's build runs meanwhile as a cache, so the watch and the next build overlap.
        (Decision::Follow { .. }, _) if urgent.is_none() && watch_holds(s, state, now).is_some() => {
            let why = watch_holds(s, state, now).unwrap_or_default();
            // watch_tick kept this live release's watch open. Its next judgement is one tick away, not the
            // whole window (which can exceed quiet_s and min_interval_s). Never extend the original deadline
            // or the failure threshold; a future arm is not evidence of a scheduled wait.
            let clock = state.watch.as_ref().and_then(|w| now.checked_sub(w.armed_at))
                .filter(|&elapsed| elapsed < s.watch.window_s)
                .map_or(HoldClock::Unbounded, |elapsed| HoldClock::Left(TICK_S.min(s.watch.window_s - elapsed)));
            let built = prebuild(s, host, state, &live, &tip, &main, behind, now);
            (Decision::Hold(format!("the watch on {} is open for release.follow.watch_s {} after its flip and holds the next version: {why}{built}",
                short(&live), s.watch.window_s)), clock)
        }
        // A pass does not start a release while a voice call is open.
        (Decision::Follow { sha, why }, clock) if !asked_now(&intents) => match call_holds(s, state, now) {
            Some(held) => (Decision::Hold(held), HoldClock::Next),
            None => (Decision::Follow { sha, why }, clock),
        },
        // While the watch holds the flip anyway, main's tip is built as soon as a tick sees it, without waiting for quiet_s
        // or min_interval_s; enabled, carries_live, tried and min_behind still gate the pre-build.
        (Decision::Hold(why), clock) if urgent.is_none() && state.watch.is_some() && s.prebuild_during_watch => {
            let built = prebuild(s, host, state, &live, &tip, &main, behind, now);
            (Decision::Hold(format!("{why}{built}")), clock)
        }
        d => d,
    };
    let (sha, why) = match decision {
        Decision::Follow { sha, why } => {
            if state.wake_at.is_some_and(|w| w <= now) { state.wake_at = None; }
            (sha, why)
        }
        Decision::Hold(why) => {
            // The candidate is main's newest QUIET first-parent commit, not its tip: a hold must say how far the tip runs
            // ahead of it, or "behind 0" reads as a stale main.
            let (waiting, settles_in) = quiet_wait(host, s, &main, &tip, state.prebuild.as_ref().is_some_and(|p| p.sha == main), now)?;
            let left = match clock { HoldClock::Unbounded => None, HoldClock::Next => settles_in, HoldClock::Left(l) => Some(l) };
            let wake_note = schedule_hold_wake(s, host, state, &live, &tip, left, now);
            // A tick's record carries the clock it ends at: the silence alarm counts from it.
            state.last = Some(serde_json::json!({"at": tick_clock.now(), "action": "hold", "live": live, "main": main, "tip": tip, "behind": behind, "why": why}));
            save_state(state_path, state)?;
            // Only the hold itself, never appended command diagnostics, goes into a page.
            let summary = why.split_once(';').map_or(why.as_str(), |(hold, _)| hold);
            *fact = FollowFact::Wait { why: Some(summary.to_owned()) };
            return Ok(format!("hold: {why} (release {} behind {behind}){waiting}{wake_note}{reconcile_note}", short(&live)));
        }
    };
    let (sha, why, behind, held) = match if urgent.is_none() { older_head(s, host, state, &live, &sha, &tip) } else { None } {
        Some((red, Some(older))) => {
            if let Some(p) = state.prebuild.take_if(|p| p.sha == sha) {
                if let Some(job) = &p.job { crate::release_follower_build::cancel_prebuild(|w, d| host.run(w, d), &s.scratch, job); }
            }
            let behind = git(host, &s.repo, &["rev-list", "--count", &format!("{live}..{older}")])?.parse().map_err(|e| format!("rev-list count: {e}"))?;
            let why = format!("{why}; {} taken before it: {}", short(&older), red.trim_start_matches("yield: "));
            (older, why, behind, None)
        }
        Some((red, None)) => (sha, why, behind, Some(red)),
        // An ask by name is no judgement of reds, but what main took back is asked of it before it is built, as of any other.
        None => { let gone = if urgent.is_some() { taken_since(s, host, &live, &sha, &tip)? } else { None }; (sha, why, behind, gone.map(|g| format!("yield: {g}"))) }
    };
    // Record the choice before consuming the pre-build. A later hold replaces `last`, not this evidence.
    let trigger = match &urgent {
        Some(Urgency::BreakGlass { actor }) => serde_json::json!({"kind": "break_glass", "actor": actor,
            "sha": intents.first().map(|i| &i.sha), "at": intents.first().map(|i| i.ts)}),
        None => serde_json::json!({"kind": "ordinary"}),
    };
    state.last_follow_decision = Some(serde_json::json!({
        "at": now, "live": live, "tip": tip, "settled": settled, "candidate": sha, "trigger": trigger, "why": why,
        "prebuild": prior_prebuild, "prebuild_selected": state.prebuild.as_ref().is_some_and(|p| p.sha == sha),
        "prebuild_enabled": s.prebuild_during_watch, "build_min_cores": s.build_min_cores, "build_strict": s.build_strict,
        "build_priority": s.build_priority,
    }));
    // A follow takes the pre-build out of the state, so a red build or canary on it never pins the follower to it.
    // A cure for another commit also drops and best-effort cancels any superseded watch
    // pre-build before starting the cure's build so it stops sharing Fab cores with the cure.
    let why = match state.prebuild.take_if(|p| p.sha == sha) {
        Some(p) => format!("{why}; pre-built during the watch on {} ({})", short(&p.watched), p.job.as_deref().unwrap_or("already staged")),
        None if urgent.is_some() && held.is_none() => match state.prebuild.take() {
            Some(old) => {
                let cancelled = old.job.as_deref()
                    .is_some_and(|old_job| crate::release_follower_build::cancel_prebuild(|w, d| host.run(w, d), &s.scratch, old_job));
                let cancel_note = if cancelled { ", old job cancelled" } else { "" };
                format!("{why}; dropped superseded pre-build {}{cancel_note}", short(&old.sha))
            }
            None => why,
        },
        None => why,
    };
    let mut build_fact = None;
    // A break-glass deploy waits for nothing; the watch it cuts pages when it judged nothing (arm_watch).
    let ordinary = urgent.is_none();
    let judge_first = s.prebuild_during_watch && ordinary;
    let mut breached = false;
    let flip = Flip::Follow { opening: opening.as_ref(), prior: prior.as_ref(), build_fact: &mut build_fact, judge_first, ordinary, call_waits: !asked_now(&intents), breached: &mut breached };
    let line = match held { Some(red) => Ok(red), None => follow(s, host, lock, state, &live, &sha, behind, now, tick_clock, flip) };
    // The live release breached before the flip. An intent stays open, as after a breach at the tick's start.
    if breached { return taken_back(state, state_path, fact, &live, tick_clock, line); }
    // The new front is read as soon as its start-up is over, not at the timer's next tick.
    let line = line.map(|l| if state.watch.as_ref().is_some_and(|w| w.sha == sha) { format!("{l}{}", schedule_hold_wake(s, host, state, &sha, &tip, None, tick_clock.now())) } else { l });
    tell_refused(state, &sha, &line, build_fact.as_ref(), tick_clock.now());
    tell_red(state, &live, &line, tick_clock.now());
    let line = line
        .map(|l| format!("{l}; {why}{reconcile_note}"))
        .map_err(|l| format!("{l}; {why}{reconcile_note}"));
    // The deploy's outcome row closes the intents it served: all that a green one carries, and only its own where it failed (a
    // yield leaves them open for the next tick, but one for a commit that main took back since ends with that reason).
    let mut line = line;
    let unconfirmed = line.is_err() && matches!(&build_fact, Some(FollowFact::Follow { result, .. }) if result == "unconfirmed" || result == "timed out");
    let gone = line.as_ref().ok().filter(|l| l.starts_with("yield:") && l.contains(UNWANTED)).map(|l| l.trim_start_matches("yield: ").to_owned());
    let served = match &line { Ok(l) if l.starts_with("yield:") => usize::from(gone.is_some()), Ok(_) => intents.len(),
        // Fab said neither how the build ended nor gave its files: the job may run on, and the request with it.
        Err(_) if unconfirmed => 0,
        Err(_) => 1 };
    for i in intents.iter().take(served) {
        if let Err(e) = close_intent(s, i, now, &gone.clone().map_or_else(|| line.clone(), Err)) { line = line.map(|l| format!("{l}{e}")).map_err(|l| format!("{l}{e}")); }
    }
    // The timer's next tick asks again, not this one's end: fab may be what does not answer.
    let next = if unconfirmed { String::new() } else { wake_for_ask(s, host, state, tick_clock) };
    let line = line.map(|l| format!("{l}{next}")).map_err(|l| format!("{l}{next}"));
    *fact = build_fact.unwrap_or_else(|| follow_fact(&line, "deploy", &sha));
    state.last = Some(serde_json::json!({"at": tick_clock.now(), "action": "follow", "live": live, "candidate": sha, "behind": behind, "said": match &line { Ok(l) => l.clone(), Err(e) => e.clone() }}));
    save_state(state_path, state)?;
    line
}

/// One reading of the serving front, judged by the open watch. `again` is a second one in the same tick: a dark front is
/// counted in ticks, so within one tick's time it does not count twice. -> the reading, a note, and the tick's whole answer
/// when the live release breached.
#[allow(clippy::type_complexity)]
fn judge_live(s: &ReleaseFollowerSettings, host: &mut dyn Host, lock: &InheritedLock, state: &mut FollowState, live: &str, clock: &TickClock, again: bool) -> (Option<Result<Sample, NoSample>>, String, Option<Result<String, String>>) {
    let reading = (s.watch.window_s > 0).then(|| front_sample(host, s, &s.scratch));
    let mut cost_note = String::new();
    // Whose calls they are, the process says: the drop-in and the live link each name another release while a flip is under way.
    if let Some(Ok(r)) = &reading {
        let grew = host.exe_of(r.pid).as_deref().and_then(release_of).and_then(|ran| state.kinds.read(ran, r, &s.watch));
        if let Some(grew) = grew { cost_note = name_dearer(s, host, state, &grew, clock.now()); }
    }
    let dark = match &reading { Some(Ok(r)) => r.up_s.is_none(), Some(Err(NoSample::NoProcess(_))) => true, _ => false };
    if let Some(w) = state.watch.as_mut().filter(|_| again && dark && clock.now().saturating_sub(clock.start()) < TICK_S) {
        w.unanswered = w.unanswered.saturating_sub(1);
    }
    let unit_names = state.watch.as_ref().map(|w| w.units.clone()).unwrap_or_default();
    // An empty list still says `sampled 0 units` (a RED line in the tick): the bar is armed and judging nothing.
    let unit_read = (s.watch.window_s > 0 && (s.watch.unit_cores_max > 0.0 || s.watch.unit_crashes > 0)).then(|| {
        if unit_names.is_empty() { Some(std::collections::BTreeMap::new()) } else { read_release_units(host, &unit_names, &s.scratch) }
    }).flatten();
    // A paused follower starts no front that somebody stopped.
    let judged = reading.clone().map(|r| r.map_err(|e| if s.enabled { e } else { format!("{e}; release.follow.enabled is off").into() }));
    let (note, reverted) = watch_tick(s, host, lock, state, live, judged, unit_read.as_ref(), clock);
    (reading, format!("{note}{cost_note}"), reverted)
}

/// Why the open watch still holds an ordinary follow; None with no watch open, or once its release stood.
fn watch_holds(s: &ReleaseFollowerSettings, state: &FollowState, now: u64) -> Option<String> {
    let open = state.watch.as_ref()?;
    release_follow_watch::holds(open, &s.watch, s.min_interval_s, now)
        .or_else(|| release_follow_watch::whole_due(&state.watch_ends, open, &s.watch, now))
}

/// A version whose calls cost more is named to the land lead and stays; fab measures the two beside each other when it is asked to.
fn name_dearer(s: &ReleaseFollowerSettings, host: &mut dyn Host, state: &mut FollowState, d: &release_follow_watch::Dearer, now: u64) -> String {
    let (sha, before) = (short(&d.sha), short(&d.before));
    owe_page(state, format!("release-dearer/{sha}"), format!("Release {sha} costs more than {before}, the version before it: {}. It stays live: cost takes no release back. \
        Read what it changed for that kind of call.", d.grew), now);
    format!("; {sha} costs more than {before}: {}{}", d.grew, crate::release_follow_cost::start(s, host, &d.before, &d.sha, now))
}

const REFUSED_KEY: &str = "release-refused/";

/// A release that a step refused (its checkout, its build, its staging, its canary) is paged at the first refusal with the
/// refusing line, once a candidate, not when main has waited the lag page's bar out. A build whose answer is only missing is asked again.
fn tell_refused(state: &mut FollowState, sha: &str, line: &Result<String, String>, build: Option<&FollowFact>, now: u64) {
    let Err(said) = line else {
        if line.as_ref().is_ok_and(|l| !l.starts_with("yield:")) { standing_ended(state, REFUSED_KEY); }
        return;
    };
    if matches!(build, Some(FollowFact::Follow { result, .. }) if result != "failed") { return; }
    let lines = || said.lines().map(str::trim).filter(|l| !l.is_empty());
    let why = lines().find(|l| ["REFUSED", "refus", "did not apply", "rror:"].iter().any(|w| l.contains(w))).or_else(|| lines().next_back()).unwrap_or("it said nothing");
    // The front's own last line, where a front that would not start left one (scripts/front-swap).
    let why = said.find("the next front would not start: ").map_or(why, |at| said[at..].lines().next().unwrap_or(why));
    owe_standing(state, format!("{REFUSED_KEY}{}", short(sha)), format!("release {} did not go live, a step refused it: {why:.400}. The follower tries again at every tick; nothing newer goes live before it does", short(sha)), now);
}

/// The tick ends on a breach of the live release. It drops the build the watch started: its candidate goes back to being an
/// ordinary pick.
fn taken_back(state: &mut FollowState, state_path: &Path, fact: &mut FollowFact, live: &str, clock: &TickClock, line: Result<String, String>) -> Result<String, String> {
    state.prebuild = None;
    state.wake_at = None;
    *fact = follow_fact(&line, "revert", live);
    state.last = Some(serde_json::json!({"at": clock.now(), "action": "revert", "live": live, "said": match &line { Ok(l) | Err(l) => l.clone() }}));
    save_state(state_path, state)?;
    line
}

/// Only exit 1 means a proven non-descendant. Missing history and command errors must hold the release.
pub(crate) fn carries_live(host: &mut dyn Host, repo: &Path, live: &str, candidate: &str) -> Result<bool, String> {
    if !is_sha(live) || !is_sha(candidate) { return Err("cannot check release ancestry without full commit ids".into()); }
    if live == candidate { return Ok(true); }
    if let Some(answer) = history::is_ancestor(host, repo, live, candidate) { return Ok(answer); }
    let args = argv(&["env", "GIT_CONFIG_GLOBAL=/dev/null", "git", "-C", &repo.display().to_string(), "merge-base", "--is-ancestor", live, candidate]);
    match host.run(&args, repo) {
        (0, _) => Ok(true),
        (1, _) => Ok(false),
        (code, _) => Err(format!("git merge-base --is-ancestor {live} {candidate} exited {code}; no release")),
    }
}

/// The candidate of an ordinary follow. One build at a time, and it is finished: the head the watch pre-built stays
/// the candidate however many commits land after it, for a main that moves every minute would throw away each build
/// for the next. What the quiet time held off was a head main took back right after its land. So a head, built or
/// quiet, that carries a commit main has reverted since is not taken, nor is one that was tried, is not on main
/// between live and the tip, or whose build ended red. Then main's newest quiet commit is the candidate, and its
/// tip where that one is spoiled too. -> the candidate, and the note for the tick's line.
fn ordinary_pick(s: &ReleaseFollowerSettings, host: &mut dyn Host, state: &mut FollowState, live: &str, settled: String, tip: &str) -> Result<(String, String), String> {
    let mut note = String::new();
    if let Some(p) = state.prebuild.clone() {
        let spoiled = if state.tried.contains(&p.sha) { Some("it was tried and rolled back".to_owned()) }
            else if p.sha == live || !carries_live(host, &s.repo, live, &p.sha)? || !carries_live(host, &s.repo, &p.sha, tip)? { Some("it is not between live and main".to_owned()) }
            else if let Some(undone) = reverted_since(host, &s.repo, live, &p.sha, tip)? { Some(undone) }
            else if let Some(row) = release_follow_rows::refuses(&release_follow_rows::standing(s), host, &s.repo, &p.sha) { Some(row) }
            else if p.job.as_deref().is_some_and(|job| crate::release_follower_build::ended_red(|w, d| host.run(w, d), &s.scratch, job)) { Some("its build ended red".to_owned()) }
            else { None };
        let Some(why) = spoiled else { return Ok((p.sha, note)) };
        let cancelled = p.job.as_deref().is_some_and(|job| crate::release_follower_build::cancel_prebuild(|w, d| host.run(w, d), &s.scratch, job));
        state.prebuild = None;
        note = format!("; dropped pre-build {}: {why}{}", short(&p.sha), if cancelled { ", its job cancelled" } else { "" });
    }
    if let Some(undone) = reverted_since(host, &s.repo, live, &settled, tip)? {
        note.push_str(&format!("; passed {} by for main {}: {undone}", short(&settled), short(tip)));
        return Ok((tip.to_owned(), note));
    }
    Ok((settled, note))
}

/// Why `head` is not to go live after what main took back between it and `tip`: it would bring a commit that was undone, or
/// an undo there does not read, and then nobody can say what it undid. Two shapes are read: the line git, the land door's undo
/// and the trunk keeper write, and the land engine's record ([`taken_out`]). The newest is read first, for an undo that was
/// undone itself took nothing back. An undo of a commit live already runs, or that only a lane knew, spoils nothing. Nor does
/// the undo of a take-out of the land engine that `head` holds: that commit only took a change out, so `head` brings nothing by it.
fn reverted_since(host: &mut dyn Host, repo: &Path, live: &str, head: &str, tip: &str) -> Result<Option<String>, String> {
    Ok(taken_back_by(host, repo, live, head, tip)?.map(|(why, _)| why))
}

/// [`reverted_since`], with the commit that took it back: the first one of main without it. None where an undo does not read.
#[allow(clippy::type_complexity)]
fn taken_back_by(host: &mut dyn Host, repo: &Path, live: &str, head: &str, tip: &str) -> Result<Option<(String, Option<String>)>, String> {
    if head == tip { return Ok(None); }
    history::hold(host, repo, live, tip);
    let undone = match undone_in(host, repo, head, tip)? { Ok(undone) => undone, Err(why) => return Ok(Some((why, None))) };
    if undone.is_empty() { return Ok(None); }
    let carried = match history::carried(repo, live, head) { Some(c) => c, None => git(host, repo, &["rev-list", &format!("{live}..{head}")])? };
    // One whose message does not read counts as a change.
    let mut only_took = |c: &str| history::message(repo, c).map_or_else(|| git(host, repo, &["log", "-1", "--format=%B", c]), Ok).is_ok_and(|m| matches!(taken_out(&m), Ok(Some(_))));
    // The newest take-out first: main is without every one of them from there on.
    Ok(undone.iter().find_map(|u| carried.lines().find(|c| c.starts_with(u.gone.as_str()) && !only_took(c))
        .map(|c| (format!("main took {} back since", short(c)), Some(u.by.clone())))))
}

/// One undo on main: the commit that went, the one that took it, and every commit that went with it (all that a merge had landed).
/// `landing`: the record of a landing took it, and not a take-out of the engine or a plain revert. `back`: the take-out of it is itself
/// undone by a landing: the change is on main again, by another commit than `gone`.
pub(crate) struct Undone { pub gone: String, pub by: String, pub brought: Vec<String>, landing: bool, pub back: bool }

/// What the commits after `head` up to `tip` took back, the newest first.
pub(crate) fn undone_in(host: &mut dyn Host, repo: &Path, head: &str, tip: &str) -> Result<Result<Vec<Undone>, String>, String> {
    // A newer undo comes before the one it undid, so each row is asked of what stands undone already.
    let marked = |message: &str| message.lines().any(|l| l.starts_with("This reverts commit ") || l.starts_with(LAND_RECORD));
    let said = match history::since(host, repo, head, tip, ["This reverts commit ", LAND_RECORD]) {
        Some(since) => since.iter().filter(|(_, m)| marked(m)).map(|(c, m)| format!("\u{1}{c}\n{m}\n")).collect(),
        None => git(host, repo, &["log", "--topo-order", "--format=%x01%H%n%B", "--grep=^This reverts commit ", &format!("--grep=^{LAND_RECORD}"), &format!("{head}..{tip}")])?,
    };
    let mut undone: Vec<Undone> = Vec::new();
    for row in said.split('\u{1}') {
        let (commit, message) = row.split_once('\n').unwrap_or((row, ""));
        let of_it = |u: &&Undone| !u.back && (commit.starts_with(u.gone.as_str()) || u.brought.iter().any(|c| c == commit));
        let taken = taken_out(message);
        let back = undone.iter().any(|u| of_it(&u));
        if back {
            if !matches!(taken, Ok(Some(_))) { continue; }
            // A commit that is not on main's own line came with a landing.
            let line = match history::first_parents(repo, head, tip) { Some(line) => line, None => git(host, repo, &["rev-list", "--first-parent", &format!("{head}..{tip}")])? };
            if !undone.iter().filter(of_it).all(|u| u.landing || !line.contains(&u.by)) { continue; }
        }
        let mut gone: Vec<String> = message.lines().filter_map(|l| l.strip_prefix("This reverts commit "))
            .map(|l| l.split(|c: char| !c.is_ascii_hexdigit()).next().unwrap_or_default().to_owned()).filter(|sha| sha.len() >= 7).collect();
        let landing = matches!(taken, Ok(None)) && message.lines().any(|l| l.starts_with(LAND_RECORD));
        match taken {
            Ok(landed) => gone.extend(landed),
            Err(why) => return Ok(Err(format!("the land record of {} does not read ({why}), so what main took back is not known", short(commit)))),
        }
        gone.dedup();
        for gone in gone {
            // One this repository does not know brought nothing here.
            let brought = history::brought(host, repo, &gone);
            undone.push(Undone { gone, by: commit.to_owned(), brought, landing, back });
        }
    }
    Ok(Ok(undone))
}

/// The newest commit of main after `live` that fits every row and brings nothing main took out, and how many are newer.
pub(crate) fn newest_fit(s: &ReleaseFollowerSettings, host: &mut dyn Host, live: &str, tip: &str) -> Result<Option<(usize, String)>, String> {
    let rows = release_follow_rows::standing(s);
    if rows.as_ref().is_ok_and(|r| !r.is_empty()) { history::hold(host, &s.repo, live, tip); }
    let main = git(host, &s.repo, &["rev-list", "--first-parent", &format!("{live}..{tip}")])?;
    Ok(main.lines().enumerate().find(|(_, c)| release_follow_rows::refuses(&rows, host, &s.repo, c).is_none() && matches!(reverted_since(host, &s.repo, live, c, tip), Ok(None)))
        .map(|(n, c)| (n, c.to_owned())))
}

/// The row the land engine puts under every commit it makes on main.
pub(crate) const LAND_RECORD: &str = "Land-Record: ";

/// The commit a take-out of the land engine took from main: its record names the change that went out in `undoes`, and in
/// `change` itself as "undo <the commit that landed it> of <that change>". A landing's record names none.
fn taken_out(message: &str) -> Result<Option<String>, String> {
    #[derive(Deserialize)]
    struct Record { change: String, undoes: Option<String> }
    let Some(row) = message.lines().rev().find_map(|l| l.strip_prefix(LAND_RECORD)) else { return Ok(None) };
    let Record { change, undoes } = serde_json::from_str(row).map_err(|e| e.to_string())?;
    let Some(gone) = undoes else { return Ok(None) };
    change.strip_prefix("undo ").and_then(|c| c.split_once(" of ")).filter(|(commit, of)| is_sha(commit) && *of == gone)
        .map(|(commit, _)| Some(commit.to_owned())).ok_or_else(|| format!("its change {change:.80} names no commit"))
}

/// Main's commits after `live` up to `sha`, the oldest first, and the answers of their tests; None where nothing is asked, or
/// the log does not read.
fn reds_of(s: &ReleaseFollowerSettings, host: &mut dyn Host, live: &str, sha: &str) -> Option<(Vec<String>, fleetd_land::answered::Reds)> {
    if s.stop_reds == 0 && s.stop_new_reds == 0 { return None; }
    let log = fleetd_land::project::Kept::read(&s.land_settings).ok()?.log;
    let range: Vec<String> = git(host, &s.repo, &["log", "--first-parent", "--reverse", "--format=%H", &format!("{live}..{sha}")]).ok()?.lines().map(str::to_owned).collect();
    let reds = fleetd_land::answered::reds_in(&log, &range).ok()?;
    Some((range, reds))
}

const NOT_PUT_LIVE: &str = " is not put live: ";

/// Why a release of `sha` stays off: at least release.follow.stop_reds tests are red in what it brings and were not
/// before it. Read when it is picked ([`older_head`]) and once more before the switch, for the first answers come
/// while it builds. A few are no reason: every other release of a day has one or two. But one is enough where a
/// landing brought the test itself and it never passed (release.follow.stop_new_reds): that is the landing's own
/// word that it does not work, and no old test that wavers. An answer that is not there, or a log that does not
/// read, holds nothing.
fn red_in(s: &ReleaseFollowerSettings, host: &mut dyn Host, live: &str, sha: &str) -> Option<String> {
    let (range, reds) = reds_of(s, host, live, sha)?;
    held_words(s, sha, &reds, range.len())
}

/// The same of the first `n` commits of the range, the last of them `sha`.
fn held_words(s: &ReleaseFollowerSettings, sha: &str, reds: &fleetd_land::answered::Reds, n: usize) -> Option<String> {
    let held = |red: Vec<String>, bar: u64, what: &str| (bar > 0 && red.len() as u64 >= bar).then(|| format!("yield: {}{NOT_PUT_LIVE}{} {what} {bar}), {} first. Asked for by name it goes",
        short(sha), red.len(), red.first().map_or("", String::as_str)));
    held(reds.first(n), s.stop_reds, "tests went red in what it brings (release.follow.stop_reds")
        .or_else(|| held(reds.never_green(n), s.stop_new_reds, "tests that came with it are red and never passed (release.follow.stop_new_reds"))
}

/// Why `sha` is kept back, for a row ([`release_follow_rows`]) or its red tests, and the commit to take in its
/// place: the newest of the release.follow.stop_reds_heads before it that brings fewer red tests than the bars.
/// Without one a kept-back release only grows, and a longer one is kept back more often. A break no answer has
/// shown yet is not known at an older commit either; the question before the switch asks again. None: nothing keeps
/// `sha`.
fn older_head(s: &ReleaseFollowerSettings, host: &mut dyn Host, state: &FollowState, live: &str, sha: &str, tip: &str) -> Option<(String, Option<String>)> {
    let (rows, reds) = (release_follow_rows::standing(s), reds_of(s, host, live, sha));
    if rows.as_ref().is_ok_and(|r| !r.is_empty()) { history::hold(host, &s.repo, live, tip); }
    let by_row = release_follow_rows::refuses(&rows, host, &s.repo, sha);
    let red = |c: &str, n: usize| reds.as_ref().and_then(|(_, reds)| held_words(s, c, reds, n));
    let range = match (&reds, &by_row) {
        (Some((range, _)), _) => range.clone(),
        (None, Some(_)) => git(host, &s.repo, &["log", "--first-parent", "--reverse", "--format=%H", &format!("{live}..{sha}")]).map(|l| l.lines().map(str::to_owned).collect()).unwrap_or_default(),
        (None, None) => return None,
    };
    let why = by_row.as_ref().map(|w| format!("yield: {}{UNWANTED}{w}", short(sha))).or_else(|| red(sha, range.len()))?;
    // A row is asked of all of main after live, the reds of so many commits that fit the rows.
    let mut left = if by_row.is_some() { s.stop_reds_heads.max(1) } else { s.stop_reds_heads };
    for (n, c) in range.iter().enumerate().rev().skip(1) {
        if left == 0 { break; }
        if release_follow_rows::refuses(&rows, host, &s.repo, c).is_some() { continue; }
        left -= 1;
        if red(c, n + 1).is_none() && !state.tried.contains(c) && matches!(reverted_since(host, &s.repo, live, c, tip), Ok(None))
            && matches!(carries_live(host, &s.repo, live, c), Ok(true)) { return Some((why, Some(c.clone()))); }
    }
    Some((why, None))
}

const RED_KEY: &str = "release-red/";

/// Two picks in a row that red tests kept from going live, with nothing older to take, are told to the lead once: only a cure on
/// main or an ask by name moves live then, and nobody would see it.
fn tell_red(state: &mut FollowState, live: &str, line: &Result<String, String>, now: u64) {
    let Ok(said) = line else { return };
    if !said.starts_with("yield:") {
        state.red_holds = 0;
        return standing_ended(state, RED_KEY);
    }
    if !said.contains(NOT_PUT_LIVE) { return; }
    state.red_holds += 1;
    if state.red_holds < 2 { return; }
    let why = said.trim_start_matches("yield: ").split(". Asked for by name").next().unwrap_or(said);
    owe_standing(state, format!("{RED_KEY}{}", short(live)), format!("no release went live twice in a row, for red tests: {why}. Live stays {}. A cure on main lets the next one go, \
        or a commit asked for by name: fab release follow --break-glass SHA --actor NAME --reason TEXT", short(live)), now);
}

/// The newest eligible listed head ahead of live within release.follow.listed_reach_s of the tip with no red tests,
/// and the number still without an answer there. A preference and never a wait: a missing or unreadable list leaves the tip.
fn listed_head(s: &ReleaseFollowerSettings, host: &mut dyn Host, state: &FollowState, live: &str, tip: &str, now: u64) -> Option<(String, usize)> {
    if s.listed_reach_s == 0 { return None; }
    let log = fleetd_land::project::Kept::read(&s.land_settings).ok()?.log;
    let said = git(host, &s.repo, &["log", "--first-parent", "--format=%H %ct", &format!("{live}..{tip}")]).ok()?;
    let rows: Vec<(&str, u64)> = said.lines().filter_map(|l| l.split_once(' ')).filter_map(|(c, at)| Some((c, at.parse().ok()?))).collect();
    let oldest = rows.first()?.1.saturating_sub(s.listed_reach_s);
    let near: Vec<String> = rows.iter().take_while(|(_, at)| *at >= oldest).map(|(c, _)| (*c).to_owned()).collect();
    let stands = fleetd_land::answered::on(&log, &near, now.saturating_mul(1000)).ok()?;
    let rows = release_follow_rows::standing(s);
    near.into_iter().find_map(|c| {
        let stand = stands.get(&c)?;
        (stand.red.is_empty() && !state.tried.contains(&c)
            && matches!(reverted_since(host, &s.repo, live, &c, tip), Ok(None)) && matches!(carries_live(host, &s.repo, live, &c), Ok(true))
            && release_follow_rows::refuses(&rows, host, &s.repo, &c).is_none()).then_some((c, stand.open.len()))
    })
}

/// While the watch holds an ordinary follow, main's tip, or the head near it that [`listed_head`] prefers, is built (release.follow.prebuild_during_watch): its release
/// build is submitted detached under the key the follow's own build replays and never waited on, so the watch keeps its tick
/// rhythm and the flip after it replays a finished job. Nothing is staged, swapped or linked: one release is still judged at
/// a time. `enabled`, `carries_live`, `state.tried` and `min_behind` gate it. A pre-build the state still names is kept
/// ([`ordinary_pick`] drops a spoiled one first), so one build runs at a time and none is cancelled for a newer tip.
/// -> the note for the hold's line.
#[allow(clippy::too_many_arguments)]
fn prebuild(s: &ReleaseFollowerSettings, host: &mut dyn Host, state: &mut FollowState, live: &str, tip: &str, main: &str, main_behind: u64, now: u64) -> String {
    if !s.enabled || !s.prebuild_during_watch { return String::new(); }
    if let Some(p) = &state.prebuild {
        return format!("; {} pre-built meanwhile ({})", short(&p.sha), p.job.as_deref().unwrap_or("already staged"));
    }
    if tip == live { return String::new(); }
    let listed = listed_head(s, host, state, live, tip, now);
    // A tip that red tests keep back is not built where an older commit can go.
    let older = if listed.is_none() { older_head(s, host, state, live, tip, tip).and_then(|(_, c)| c) } else { None };
    let (tip, taken) = match (&listed, &older) {
        (Some((h, open)), _) => (h.as_str(), format!(": no red; {open} test{} without an answer at this head", if *open == 1 { "" } else { "s" })),
        (None, Some(h)) => (h.as_str(), ": the newest commit that neither red tests nor a row keep back".to_owned()),
        (None, None) => (tip, String::new()),
    };
    if state.tried.contains(tip) { return String::new(); }
    if let Some(row) = release_follow_rows::refuses(&release_follow_rows::standing(s), host, &s.repo, tip) { return format!("; {} is not pre-built: {row}", short(tip)); }
    if main != tip {
        match carries_live(host, &s.repo, live, tip) {
            Ok(true) => {}
            Ok(false) | Err(_) => return String::new(),
        }
    }
    let tip_behind = if main == tip {
        main_behind
    } else if s.min_behind <= 1 {
        // tip != live and carries_live(live, tip) is true => at least 1 commit ahead of live.
        1
    } else {
        match git(host, &s.repo, &["rev-list", "--count", &format!("{live}..{tip}")])
            .ok()
            .and_then(|n| n.parse::<u64>().ok())
        {
            Some(n) => n,
            None => return String::new(),
        }
    };
    if tip_behind < s.min_behind {
        return String::new();
    }
    let job = if s.estate_root.join("releases").join(tip).join("bin/fleetd").exists() { None } else {
        let generation = state.build_generation.get(tip).copied().unwrap_or_default();
        match crate::release_follower_build::prebuild(|w, d| host.run(w, d), &s.repo, &s.scratch, tip, s.build_ask(), generation) {
            Ok(job) => {
                if !state.presses.get(tip).is_some_and(|p| p.job.is_some()) {
                    let submitted = crate::release_follower_build::presses(|w, d| host.run(w, d), &s.repo, &s.scratch, tip);
                    keep_press(state, tip, submitted, now);
                }
                Some(job)
            }
            Err(e) => return format!("; the pre-build of {} did not submit ({e}): the next tick submits it again", short(tip)),
        }
    };
    let said = format!("; pre-building {} meanwhile ({}, release.follow.prebuild_during_watch){taken}", short(tip), job.as_deref().unwrap_or("already staged"));
    state.prebuild = Some(Prebuild { sha: tip.to_owned(), job, at: now, watched: live.to_owned() });
    said
}

/// While a row holds every commit of main back, the newest commit that no red test keeps back is built and staged
/// as its own release will be, and played beside the live one: its calls here (crate::release_follow_cost), its
/// scenarios by the caller (release_follow_proof). The row is no judgement of a commit, so the pick does not ask
/// it. Nothing live is switched or ended, and no tick waits for the build. -> the words for the follow line, and
/// the commit once it is staged.
fn rehearse_held(s: &ReleaseFollowerSettings, host: &mut dyn Host, state: &mut FollowState, live: &str, now: u64) -> (String, Option<String>) {
    let none = (String::new(), None);
    let rows = release_follow_rows::standing(s).is_ok_and(|rows| !rows.is_empty());
    if !s.enabled || s.hold_rehearsal_s == 0 || !rows || state.rehearsal.as_ref().is_some_and(|r| r.beside != live) {
        state.rehearsal = None;
        return none;
    }
    if state.rehearsal.as_ref().is_none_or(|r| now >= r.at.saturating_add(s.hold_rehearsal_s)) {
        if let Some(sha) = held_pick(s, host, state, live) {
            let staged = state.rehearsal.as_ref().is_some_and(|r| r.sha == sha && r.staged);
            state.rehearsal = Some(Rehearsal { sha, beside: live.to_owned(), at: now, staged });
        }
    }
    let Some(mut r) = state.rehearsal.clone() else { return none };
    let mut said = String::new();
    if !r.staged {
        if let Err(e) = stage_aside(s, host, state, &r.sha, now) { return (format!("; rehearsal of {}: {e}", short(&r.sha)), None); }
        said = crate::release_follow_cost::start(s, host, live, &r.sha, now);
        r.staged = true;
        state.rehearsal = Some(r.clone());
    }
    (said, Some(r.sha))
}

/// The newest commit of main that no red test keeps back, where a row lets none go live; None where one may.
fn held_pick(s: &ReleaseFollowerSettings, host: &mut dyn Host, state: &FollowState, live: &str) -> Option<String> {
    let tip = git(host, &s.repo, &["rev-parse", "origin/main"]).ok()?;
    if tip == live || !matches!(newest_fit(s, host, live, &tip), Ok(None)) { return None; }
    let range = git(host, &s.repo, &["log", "--first-parent", "--reverse", "--format=%H", &format!("{live}..{tip}")]).ok()?;
    let range: Vec<&str> = range.lines().collect();
    let reds = reds_of(s, host, live, &tip);
    let red = |c: &str, n: usize| reds.as_ref().is_some_and(|(_, reds)| held_words(s, c, reds, n).is_some());
    range.iter().enumerate().rev().take(usize::try_from(s.stop_reds_heads.max(1)).unwrap_or(usize::MAX)).find(|(n, c)|
        !red(c, n + 1) && !state.tried.contains(**c) && matches!(reverted_since(host, &s.repo, live, c, &tip), Ok(None)) && matches!(carries_live(host, &s.repo, live, c), Ok(true)))
        .map(|(_, c)| (*c).to_owned())
}

/// The release of `sha` in the estate beside the others, built under the key its own switch replays and linked by nothing.
/// Err: what it still waits for, or why it is not there.
fn stage_aside(s: &ReleaseFollowerSettings, host: &mut dyn Host, state: &FollowState, sha: &str, now: u64) -> Result<(), String> {
    let rel = s.estate_root.join("releases").join(sha);
    if !rel.join("bin/fleetd").exists() {
        let generation = state.build_generation.get(sha).copied().unwrap_or_default();
        let bin = crate::release_follower_build::build(|w: &[String], d: &Path| host.run(w, d), |_| Err("it is being built".to_owned()), &s.repo, &s.scratch, sha, s.build_ask(), 1, generation)
            .map_err(|e| e.to_string())?;
        let wt = checkout(s, sha);
        if !wt.exists() { git(host, &s.repo, &["worktree", "add", "--detach", &wt.display().to_string(), sha])?; }
        let staged = stage_release(host, &wt, &bin, &rel);
        let gone = git(host, &s.repo, &["worktree", "remove", "--force", &wt.display().to_string()]);
        staged?;
        gone?;
    }
    reconcile_manifest(&rel, sha, Some(s.repo.as_path()), now)
}

/// Compute the one-shot wake `(delay_s, wake_at)` for a hold tick so the follower fires right when
/// the front's start-up, the interval, the open watch or a short hold ends instead of waiting up to `TICK_S` (300 s) for the periodic timer.
/// Returns `None` (falling back to the periodic timer) when disabled, idle, tried, unbounded,
/// past the watch deadline (e.g. `keep_open` for a late release unit), more than `TICK_S` away,
/// or already scheduled at or before this deadline.
fn next_wake_deadline(
    s: &ReleaseFollowerSettings,
    state: &FollowState,
    live: &str,
    tip: &str,
    hold_left: Option<u64>,
    now: u64,
) -> Option<(u64, u64)> {
    // An old look board is asked about again soon, also by a paused follower: that reading takes a release back.
    if let Some(first) = state.watch.as_ref().filter(|w| w.sha == live).and_then(|w| w.board_since) {
        let wake_at = first.saturating_add(release_follow_watch::BOARD_AGAIN_S).max(now) + 1;
        return (!state.wake_at.is_some_and(|w| w > now && w <= wake_at)).then_some((wake_at - now, wake_at));
    }
    if !s.enabled { return None; }
    let waits = tip != live && !state.tried.contains(tip);
    let remaining = if let Some(w) = &state.watch {
        if s.watch.window_s == 0 || w.sha != live {
            return None;
        }
        // The front's first judged reading is due as its start-up ends, whether or not a version waits; the next version, when
        // the interval is over and that reading's first sample is long enough.
        let bars = &s.watch.health;
        let settled = (bars.samples > 0).then(|| state.sample.as_ref().filter(|r| r.pid == w.pid).and_then(|r| r.up_s)
            .map_or(w.armed_at.saturating_add(bars.settle_s), |up| now.saturating_add(bars.settle_s.saturating_sub(up))));
        let next = w.armed_at.saturating_add(s.min_interval_s).max(w.health.latency.at.saturating_add(s.watch.answer_sample_s));
        let ends = w.armed_at.saturating_add(s.watch.window_s);
        let due = settled.into_iter().chain([next, ends].into_iter().filter(|_| waits)).filter(|at| *at > now).min()?;
        due - now
    } else {
        hold_left.filter(|_| waits)?
    };
    if remaining == 0 || remaining > TICK_S {
        return None;
    }
    let delay_s = remaining.saturating_add(1);
    let wake_at = now.saturating_add(delay_s);
    if state.wake_at.is_some_and(|w| w > now && w <= wake_at) {
        return None;
    }
    Some((delay_s, wake_at))
}

fn schedule_hold_wake(
    s: &ReleaseFollowerSettings,
    host: &mut dyn Host,
    state: &mut FollowState,
    live: &str,
    tip: &str,
    hold_left: Option<u64>,
    now: u64,
) -> String {
    if state.wake_at.is_some_and(|w| w <= now) {
        state.wake_at = None;
    }
    let Some((delay_s, wake_at)) = next_wake_deadline(s, state, live, tip, hold_left, now) else {
        return String::new();
    };
    let unit = format!("{}-{wake_at}", wake_unit_prefix(&s.channel));
    match host.schedule_wake(delay_s, &unit) {
        Ok(true) => {
            state.wake_at = Some(wake_at);
            format!("; wake scheduled in {delay_s} s ({unit})")
        }
        Ok(false) => String::new(),
        Err(why) => format!("; wake not scheduled ({why})"),
    }
}

fn follow_fact(line: &Result<String, String>, step: &str, candidate: &str) -> FollowFact {
    match line {
        Ok(l) if l.starts_with("yield:") => FollowFact::Wait { why: Some(l.clone()) },
        Ok(l) => FollowFact::Follow { candidate: Some(candidate.to_owned()), result: "followed".to_owned(), step: None, reason: None, why: Some(l.clone()) },
        Err(e) => {
            let reason = if e.starts_with("env GIT_CONFIG_GLOBAL=/dev/null git ") { "git worktree operation failed" }
                else if e.starts_with("sh scripts/stage-fleetd ") { "release staging failed" }
                else { "see the follower's local diagnostic" };
            FollowFact::Follow { candidate: Some(candidate.to_owned()), result: "failed".to_owned(), step: Some(step.to_owned()), reason: Some(reason.to_owned()), why: None }
        }
    }
}

/// The end of the log that holds the lands still waiting: some hours of a busy day.
const ARRIVALS_TAIL: u64 = 8 << 20;

// The optional counter is not a release precondition. Consume the whole value before attempting its schema.
fn optional_meter<'de, D: serde::Deserializer<'de>, T: serde::de::DeserializeOwned + Default>(d: D) -> Result<T, D::Error> {
    Ok(serde_json::from_value(serde_json::Value::deserialize(d)?).unwrap_or_default())
}

fn accepted_at(path: &Path, first: &FrontIdentity, flip: u64, now: u64) -> Option<f64> {
    // sample_front verified /proc/exe against the candidate. Recheck identity on this optional read:
    // a new process may already have published its own record. Never substitute `since` (ready).
    let phase: serde_json::Value = serde_json::from_slice(&fleetd_infra::fs::read_regular(path).ok()?).ok()?;
    let at = phase["accepted_at"].as_f64()?;
    let ready = phase["since"].as_f64()?;
    (phase["phase"] == "ready" && phase["pid"] == first.pid && phase["start_ticks"] == first.start_ticks
        && phase["boot_id"] == first.boot_id && at > 0.0 && at >= flip as f64 && at <= ready
        // TickClock truncates both the tick start and elapsed time to whole seconds.
        && ready < now.saturating_add(2) as f64).then_some(at)
}

// A week of history plus the current and rolling days. Keep even a burst well below the
// 8 MiB follow-state census ceiling (24k pretty-printed SHA pairs plus 24k pending dates).
const METER_ROWS: usize = 24_000;
const METER_SECONDS: u64 = 9 * 86400;

fn record_acceptance(s: &ReleaseFollowerSettings, host: &mut dyn Host, state: &mut FollowState) {
    let Some((from, to, flip, accepted)) = state.acceptance.take() else { return };
    // Recovery can checkpoint before the next lag read. Never count the prior snapshot's
    // waiting commits again alongside the acceptance that just superseded it.
    if let Some(serde_json::Value::Object(lag)) = &mut state.lag {
        lag.remove("pending_lands");
        lag.remove("pending_count");
        lag.remove("pending_unknown");
    }
    let cutoff = flip.saturating_sub(METER_SECONDS);
    state.landed_to_live.retain(|_, pair| pair.1 >= cutoff as f64);
    state.acceptance_gaps.retain(|_, at| *at >= cutoff);
    state.acceptance_unbounded_at = state.acceptance_unbounded_at.filter(|&at| at >= cutoff);
    let range = if is_sha(&from) && is_sha(&to) {
        git(host, &s.repo, &["rev-list", "--first-parent", &format!("{from}..{to}")]).ok()
    } else { None };
    let commits: BTreeSet<_> = range.as_deref().unwrap_or_default().lines().collect();
    if !commits.contains(to.as_str()) || commits.iter().any(|sha| !is_sha(sha)) {
        // No range means at least its head lacks evidence. Never guess the batch size.
        state.acceptance_unbounded_at = Some(flip);
        if is_sha(&to) && !state.landed_to_live.contains_key(&to) { state.acceptance_gaps.entry(to).or_insert(flip); }
    } else {
        let mut landed = first_lands(landing_times(&s.land_settings, &commits, ARRIVALS_TAIL));
        for sha in &commits {
            if let Some(ms) = state.pending_land_ms.remove(*sha) {
                let at = landed.entry((*sha).to_owned()).or_insert(ms);
                *at = (*at).min(ms);
            }
        }
        // Only after a flip, and only on a miss, look farther back for a long build.
        if landed.len() < commits.len() {
            for (sha, ms) in first_lands(landing_times(&s.land_settings, &commits, 4 * ARRIVALS_TAIL)) {
                let at = landed.entry(sha).or_insert(ms);
                *at = (*at).min(ms);
            }
        }
        for sha in commits {
            if state.landed_to_live.contains_key(sha) || state.acceptance_gaps.contains_key(sha) { continue; }
            let start = landed.get(sha).map(|ms| *ms as f64 / 1000.0);
            if let Some(pair) = start.zip(accepted).filter(|&(a, b)| a > 0.0 && a <= b) {
                state.landed_to_live.insert(sha.to_owned(), pair);
            } else {
                state.acceptance_gaps.insert(sha.to_owned(), flip);
            }
        }
    }
    let extra = (state.landed_to_live.len() + state.acceptance_gaps.len()).saturating_sub(METER_ROWS);
    if extra > 0 {
        let mut oldest: Vec<_> = state.landed_to_live.iter().map(|(sha, pair)| (pair.1 as u64, sha.clone()))
            .chain(state.acceptance_gaps.iter().map(|(sha, at)| (*at, sha.clone()))).collect();
        oldest.sort_unstable();
        for (at, sha) in oldest.into_iter().take(extra) {
            state.acceptance_unbounded_at = Some(state.acceptance_unbounded_at.unwrap_or(0).max(at));
            state.landed_to_live.remove(&sha);
            state.acceptance_gaps.remove(&sha);
        }
    }
    state.landed_to_live_missing = state.acceptance_gaps.len() + extra;
}

/// In log order, retaining milliseconds for the meter and the pager's existing last-row semantics.
fn landing_times(settings: &Path, pending: &BTreeSet<&str>, limit: u64) -> Vec<(String, u64)> {
    #[derive(Deserialize)]
    struct Row {
        at_ms: u64,
        event: Event,
    }
    #[derive(Deserialize)]
    struct Event {
        #[serde(default)]
        landed: Option<Landed>,
    }
    #[derive(Deserialize)]
    struct Landed {
        place: Place,
    }
    #[derive(Deserialize)]
    struct Place {
        commit: String,
    }
    if pending.is_empty() { return Vec::new(); }
    let Ok(kept) = fleetd_land::project::Kept::read(settings) else { return Vec::new() };
    let tail = fleetd_infra::filecache::read_tail(&kept.log, limit).map(|(bytes, _)| bytes).unwrap_or_default();
    let rows = String::from_utf8_lossy(&tail);
    let landed = rows.lines().filter(|line| line.contains("\"landed\"")).filter_map(|line| {
        let row = serde_json::from_str::<Row>(line).ok()?;
        let l = row.event.landed?;
        Some((l.place.commit, row.at_ms))
    });
    landed.filter(|(sha, _)| pending.contains(sha.as_str())).collect()
}

fn first_lands(rows: Vec<(String, u64)>) -> BTreeMap<String, u64> {
    let mut first = BTreeMap::new();
    for (sha, ms) in rows.into_iter().filter(|(_, ms)| *ms > 0) {
        let at = first.entry(sha).or_insert(ms);
        *at = (*at).min(ms);
    }
    first
}

fn arrivals(rows: &[(String, u64)], now: i64) -> BTreeMap<String, i64> {
    rows.iter().filter_map(|(sha, ms)| {
        let at = i64::try_from(ms / 1000).ok()?;
        (at <= now).then(|| (sha.clone(), at))
    }).collect()
}

/// A batch can spend longer than the page threshold in its gate before main moves. Each observation
/// dates the whole batch newly reachable then. Only its tip needs storing: while any of that batch
/// remains unreleased, its tip remains in live..main (including across a partial flip).
struct LagReading { live: String, tip: String, behind: u64, oldest: Option<i64>, newest: Option<i64>, pending_lands: BTreeMap<String, u64>, pending_unknown: usize }

fn lag_reading(s: &ReleaseFollowerSettings, host: &mut dyn Host, state: &FollowState, now: i64, started: i64)
    -> Result<(LagReading, fleetd_infra::fs::LockGuard), String> {
    let live = front_live_sha(s)?;
    let tip = git(host, &s.repo, &["rev-parse", "origin/main"])?;
    let range = git(host, &s.repo, &["rev-list", "--first-parent", "--topo-order", &format!("{live}..{tip}")])?;
    let pending: BTreeSet<_> = range.lines().collect();
    if !is_sha(&tip) || pending.iter().any(|sha| !is_sha(sha)) || (!pending.is_empty() && !pending.contains(tip.as_str())) {
        return Err("invalid release lag range".into());
    }
    let rows = landing_times(&s.land_settings, &pending, ARRIVALS_TAIL);
    let mut seen = arrivals(&rows, now);
    // Count unserved commits only, before mixing in first sightings for the page.
    let unserved: BTreeSet<_> = pending.iter().copied().filter(|sha| {
        !state.landed_to_live.contains_key(*sha) && !state.acceptance_gaps.contains_key(*sha)
    }).collect();
    let exact = first_lands(rows);
    let pending_lands: BTreeMap<_, _> = unserved.iter().filter_map(|&sha| {
        let ms = exact.get(sha).into_iter().chain(state.pending_land_ms.get(sha)).copied().min()?;
        (ms > 0 && ms as f64 <= now as f64 * 1000.0).then(|| (sha.to_owned(), ms))
    }).take(METER_ROWS).collect();
    let pending_unknown = unserved.len() - pending_lands.len();
    // The timer can see another batch while the follower is blocked in Fab. Share observations
    // under the episode lock, never write the follower's in-flight checkpoint from the timer.
    let lock = page_lock(s, state)?;
    let path = s.estate_root.join("release-lag-arrivals.json");
    let prior: BTreeMap<String, i64> = match fleetd_infra::fs::read_regular(&path) {
        Ok(b) => serde_json::from_slice(&b).map_err(|e| format!("parse {}: {e}", path.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
        Err(e) => return Err(format!("read {}: {e}", path.display())),
    };
    // A late ticket answer must never move an already observed arrival forward.
    for (sha, &at) in &prior {
        if pending.contains(sha.as_str()) {
            seen.entry(sha.clone()).and_modify(|t| *t = (*t).min(at)).or_insert(at);
        }
    }
    // Recover evidence from a pre-upgrade reading and from the decision saved BEFORE the wait.
    // Never import the old arrival_at (committer time), or a candidate picked behind the tip.
    let previous = state.lag.iter().filter(|l| l["behind"].as_u64().is_some_and(|n| n > 0));
    let decision = state.last_follow_decision.iter().filter(|d| {
        d["at"].as_i64().is_some_and(|at| at >= started) || state.last.as_ref().is_some_and(|l| l["action"] == "build" && l["at"] == d["at"])
    });
    for record in previous.chain(decision) {
        if let (Some(sha), Some(at)) = (record["tip"].as_str(), record["at"].as_i64()) {
            if pending.contains(sha) && (0..=now).contains(&at) {
                seen.entry(sha.to_owned()).and_modify(|t| *t = (*t).min(at)).or_insert(at);
            }
        }
    }
    if !pending.is_empty() { seen.entry(tip.clone()).or_insert(now); }
    if seen != prior { save_json(&path, &seen)?; }
    let oldest = seen.values().min().copied();
    let newest = seen.get(&tip).copied();
    Ok((LagReading { live, tip, behind: pending.len() as u64, oldest, newest, pending_lands, pending_unknown }, lock))
}

/// Serialize only the episode decision and delivery, never the build or Git reads.
fn page_lock(s: &ReleaseFollowerSettings, state: &FollowState) -> Result<fleetd_infra::fs::LockGuard, String> {
    let lock = fleetd_infra::fs::LockGuard::try_exclusive(&s.estate_root.join("release-lag-page.lock"))
        .map_err(|e| format!("release-lag-page.lock: {e}"))?;
    // A slow timer reading may have crossed the end of the build. Don't page a superseded wait.
    if state.last.as_ref().is_some_and(|l| l["action"] == "build") {
        let current = load_state(&s.estate_root.join("follow-state.json"))?;
        if current.last != state.last || current.build_job != state.build_job {
            return Err("build changed during lag check".into());
        }
    }
    Ok(lock)
}

/// How many of the newest builds and watches say what a release usually takes, and the fewest that say anything.
const BUILD_HISTORY: usize = 10;
const LAG_RECORDS_MIN: usize = 3;

/// A release that takes twice its usual time is late: once is a slow build, twice a stopped one.
const LAG_PAGE_X: f64 = 2.0;

/// The time bar and its words: LAG_PAGE_X times what a release usually takes from its build to the end of its watch
/// (the median build wait on record, the trial, the median watch that passed), or the fixed release.lag_page_after_s while
/// fewer than three of either are on record.
fn lag_bar(s: &ReleaseFollowerSettings, state: &FollowState) -> (u64, String) {
    let usual = |newest: Vec<u64>| {
        let mut v: Vec<u64> = newest.into_iter().take(BUILD_HISTORY).collect();
        v.sort_unstable();
        (v.len() >= LAG_RECORDS_MIN).then(|| v[v.len() / 2])
    };
    let build = usual(state.build_wait_s.iter().rev().copied().collect());
    let watch = if s.watch.window_s == 0 { Some(0) } else {
        usual(state.watch_ends.iter().rev().filter(|e| e.outcome.stood()).map(|e| e.ended_at.saturating_sub(e.armed_at)).collect())
    };
    let (Some(build), Some(watch)) = (build, watch) else {
        return (s.lag.page_after_s, format!("release.lag_page_after_s, with under {LAG_RECORDS_MIN} builds or watches on record"));
    };
    let whole = build.saturating_add(s.canary_s).saturating_add(watch).max(s.min_interval_s);
    let bar = (whole as f64 * LAG_PAGE_X) as u64;
    (bar, format!("{LAG_PAGE_X} times the usual {} min: build {}, trial {}, watch {}", whole / 60, build / 60, s.canary_s / 60, watch / 60))
}

/// Since when main has waited for a release that stands. A watch that passed ends the wait, and the next begins there, or at
/// the first land after it. With no land waiting and no watch open there is no wait. Where nothing is watched, live stands.
fn waiting_since(s: &ReleaseFollowerSettings, state: &mut FollowState, live: &str, arrival: Option<i64>, now: u64) -> Option<LagWaiting> {
    let stood = if s.watch.window_s == 0 { Some((live.to_owned(), state.last_flip_at.unwrap_or(0))) } else {
        state.watch_ends.iter().rev().find(|e| e.outcome.stood()).map(|e| (e.sha.clone(), e.ended_at))
    };
    let kept = state.lag_waiting.take();
    if arrival.is_none() && state.watch.is_none() { return None; }
    let waiting = kept.filter(|k| k.stood == stood).unwrap_or_else(|| {
        let from = arrival.and_then(|at| u64::try_from(at).ok()).unwrap_or(now);
        LagWaiting { since: stood.as_ref().map_or(from, |(_, at)| from.max(*at)), stood }
    });
    state.lag_waiting = Some(LagWaiting { since: waiting.since.min(now), ..waiting });
    state.lag_waiting.clone()
}

/// A row that covers a wait for a release ends within this time; a longer one is paged as any other wait.
const ROW_COVERS_S: u64 = 86_400;

/// Whether rows keep every commit of main after `live` back, and the last of them ends within [`ROW_COVERS_S`].
fn rows_hold(s: &ReleaseFollowerSettings, host: &mut dyn Host, live: &str, tip: &str, now: u64) -> bool {
    let Ok(rows) = release_follow_rows::standing(s) else { return false };
    let ends = rows.into_iter().filter_map(|row| { let until = row.until; release_follow_rows::refuses(&Ok(vec![row]), host, &s.repo, tip).map(|_| until) }).max();
    ends.is_some_and(|at| at <= now.saturating_add(ROW_COVERS_S)) && matches!(newest_fit(s, host, live, tip), Ok(None))
}

const HELD_KEY: &str = "release-held/";

/// `release.watch` is none: fleet asks nobody for a new release, its own checkout's origin included.
fn unwatched(s: &ReleaseFollowerSettings) -> bool {
    let word = s.hook_homes.as_deref().and_then(|global| fleet_setting(global, fleetd_infra::parts::RELEASE));
    !fleetd_infra::parts::watch_releases(word.as_ref().and_then(|v| v.as_str()))
}

/// A follower that is switched off is told at once, with who did it and why, and once until it is on again.
fn tell_held(s: &ReleaseFollowerSettings, state: &mut FollowState, live: &str, behind: u64, now: u64) {
    if s.enabled || unwatched(s) { return standing_ended(state, HELD_KEY); }
    let told = |k: &String| k.starts_with(HELD_KEY);
    if behind == 0 || state.owed_pages.keys().any(told) || state.standing_paged.iter().any(told) { return; }
    let who = match crate::releaselag::read_declared_pause(&[&s.lag.ledger], "release.follow.enabled") {
        Ok(Some(pause)) => pause.held_line(),
        Ok(None) => "the settings ledger names nobody who did it".to_owned(),
        Err(why) => format!("who did it does not read: {why}"),
    };
    owe_page(state, format!("{HELD_KEY}{now}"), format!("no release follows main: release.follow.enabled is off, {who}. Live release {} is {behind} commits behind main", short(live)), now);
}

/// A second clock covers the interval the follower cannot: `fab job wait` runs under follow.lock, and so does a tick or a hand
/// mint that hangs, behind which every later tick only holds.
/// Only the follower writes follow-state.json. Its completed decisions (including scheduled holds)
/// keep their original facts and page at tick end. A follower that left no record, or whose ticks stopped, is paged from here.
pub fn run_lag_tick(s: &ReleaseFollowerSettings, host: &mut dyn Host, now: u64) -> Result<String, String> {
    guard_estate(&s.estate_root)?;
    let mut state = load_state(&s.estate_root.join("follow-state.json"))?;
    // The follower's own longest wait and one tick: past it, a tick that has not ended is not working, whatever holds it.
    let bound = s.lag.settings(s, 0).stuck_after_secs();
    let stuck = match pending_activation(s) {
        Ok(a) => a.filter(|a| now.saturating_sub(a.at) > bound).map_or(Ok(()), |a| {
            let (key, body) = activation_page(&a);
            page_lead(s, host, &key, &body).map_err(|e| format!("page {key} reached nobody: {e}"))
        }),
        Err(e) => Err(e),
    };
    // An activation nobody was told of fails the tick, after the lag was asked.
    let line = lag_clock(s, host, &mut state, bound, now);
    match (stuck, line) {
        (Ok(()), line) => line,
        (Err(e), Ok(l) | Err(l)) => Err(format!("{e}; {l}")),
    }
}

fn lag_clock(s: &ReleaseFollowerSettings, host: &mut dyn Host, state: &mut FollowState, bound: u64, now: u64) -> Result<String, String> {
    let building = state.last.as_ref().is_some_and(|l| l["action"] == "build");
    let at = state.last.as_ref().and_then(|l| l["at"].as_u64());
    // A build is a wait while its job lives. Once the job ended, its holder is silent from that end.
    let ended = state.build_job.as_deref().filter(|_| building && at.is_some_and(|at| now.saturating_sub(at) > bound))
        .and_then(|job| crate::release_follower_build::ended_at(|w, d| host.run(w, d), &s.scratch, job));
    let from = ended.or(at);
    let since = from.map(|at| now.saturating_sub(at));
    // A follow started by name records no tick until it ends, and every scheduled tick holds behind it. While the process
    // that holds the lock lives, that is a wait for as long as a tick and the watch it may run beside can take.
    let holder = since.filter(|since| *since > bound).and_then(|_| lock_holder_words(s));
    let held_bound = bound.saturating_add(s.watch.window_s);
    let (line, fact) = match (&state.last, since) {
        (Some(last), _) if building && ended.is_none_or(|at| now.saturating_sub(at) <= bound) => {
            let job = state.build_job.as_deref().ok_or("build wait has no job")?;
            let line = format!("waiting for release build {job} of {}", last["candidate"].as_str().unwrap_or("unknown"));
            (line.clone(), FollowFact::Wait { why: Some(line) })
        }
        (_, Some(since)) if since <= held_bound && holder.is_some() => {
            let line = format!("{}; no tick has ended for {since} s", holder.unwrap_or_default());
            (line.clone(), FollowFact::Wait { why: Some(line) })
        }
        (_, Some(since)) if since > bound => {
            let line = format!("no follow tick has ended for {since} s{}", holder.map(|w| format!("; {w}")).unwrap_or_default());
            (line.clone(), FollowFact::Silent { since: from, why: line })
        }
        (None, _) => {
            let line = "the release follower has left no record of a tick".to_owned();
            (line.clone(), FollowFact::Silent { since: None, why: line })
        }
        _ => return Ok("no build wait".to_owned()),
    };
    let note = release_lag(s, host, state, fact, now, now);
    let lag = state.lag.as_ref().ok_or("no release-lag reading")?;
    if lag["state"] == "UNKNOWN" || lag["delivery"] == "undelivered" {
        return Err(format!("{line}: {}", lag["why"]));
    }
    Ok(format!("{line}: {}{note}", lag["state"]))
}

/// Both clocks take the same page lock here. Only the follower persists its end-of-tick reading;
/// the independent timer shares only arrival times and episode memory with the follower.
fn release_lag(s: &ReleaseFollowerSettings, host: &mut dyn Host, state: &mut FollowState, facts: FollowFact, now: u64, started: u64) -> String {
    use crate::releaselag::{evaluate_lag, plan_page, read_page_memory, LagInput, PageMemory, PageStep, Waiting};
    let now_i = i64::try_from(now).unwrap_or(i64::MAX);
    let (LagReading { live, tip, behind, oldest: arrival, newest, pending_lands, pending_unknown }, _page) = match lag_reading(s, host, state, now_i, i64::try_from(started).unwrap_or(i64::MAX)) {
        Ok(r) => r,
        Err(e) => {
            state.lag = Some(serde_json::json!({"state": "UNKNOWN", "why": e, "at": now}));
            return "; release lag deferred: reading unavailable".into();
        }
    };
    tell_held(s, state, &live, behind, now);
    let (bar, words) = lag_bar(s, state);
    let mut waiting = waiting_since(s, state, &live, arrival, now);
    // A wait that somebody asked for is no lag: its clock starts as the hold ends.
    if let Some(w) = waiting.as_mut().filter(|_| rows_hold(s, host, &live, &tip, now)) {
        w.since = now;
        state.lag_waiting = Some(w.clone());
    }
    let input = LagInput {
        live: live.clone(), arrival_at: arrival, newest_at: newest, now: now_i, facts,
        behind: Some(behind),
    };
    let lag = evaluate_lag(&input, &s.lag.settings(s, bar), Waiting {
        since: waiting.as_ref().map(|w| i64::try_from(w.since).unwrap_or(i64::MAX)),
        stood: waiting.as_ref().and_then(|w| w.stood.as_ref()).map(|(sha, _)| sha.as_str()), bar: &words,
    });
    let memory = s.estate_root.join(crate::releaselag::LAG_PAGE_NAME);
    let mut record = serde_json::to_value(&lag).unwrap_or_default();
    record["at"] = serde_json::json!(now);
    record["tip"] = serde_json::json!(tip);
    record["pending_count"] = serde_json::json!(pending_lands.len() + pending_unknown);
    record["pending_lands"] = pending_lands.values().map(|ms| serde_json::Value::from(*ms as f64 / 1000.0)).collect();
    state.pending_land_ms = pending_lands;
    record["pending_unknown"] = serde_json::json!(pending_unknown);
    let step = plan_page(&lag, read_page_memory(&memory).as_ref(), now_i, &s.lag.seat, crate::releaselag::escalate_after(bar));
    let note = match step {
        PageStep::Quiet => { record["delivery"] = "none".into(); String::new() }
        PageStep::NoRecipient => { record["delivery"] = "undelivered".into(); record["why"] = "release.lag_page_seat names no recipient".into(); String::new() }
        PageStep::Held(why) => { record["delivery"] = "held".into(); record["why"] = why.into(); String::new() }
        PageStep::Send { key, episode, escalated, first_at, retry_text } => {
            // A page not delivered to the seat that held this then is written again for the seat that holds it now.
            let text = retry_text.filter(|t| t.contains(&format!("of=\"{}\"", s.lag.seat.trim()))).unwrap_or_else(|| {
                let build = state.build_job.as_deref().map(|job| crate::release_follower_build::job_line(|w, d| host.run(w, d), &s.scratch, job)).unwrap_or_default();
                crate::releaselag::render_page(&key, &s.lag.seat, &s.lag.said(&page_body(&lag, &tip, &input.facts, &build, escalated)))
            });
            let posted = host.page_lag(s.lag.seat.trim(), &text, &key);
            let delivered = posted.is_ok();
            let reason = lag.reason.clone().unwrap_or_default();
            let remembered = save_json(&memory, &PageMemory {
                state: lag.state, reason, release: live, at: first_at, key: key.clone(),
                text: (!delivered).then_some(text), delivered, episode: Some(episode), escalated,
            }).err().map(|e| format!(" ({e}: it pages again next tick)")).unwrap_or_default();
            record["page_key"] = key.clone().into();
            record["delivery"] = if delivered { "sent" } else { "undelivered" }.into();
            match posted {
                Ok(()) => format!("; release lag {:?}: paged {} ({key}){remembered}", lag.state, s.lag.seat),
                Err(e) => { record["why"] = e.clone().into(); format!("; release lag {:?}: the page to {} did not post: {e}{remembered}", lag.state, s.lag.seat) }
            }
        }
    };
    state.lag = Some(record);
    note
}

/// The page carries the classified cause or hold, never the tick's raw command output (also persisted for retries).
fn page_body(lag: &crate::releaselag::LagRecord, tip: &str, facts: &FollowFact, build: &str, escalated: bool) -> String {
    let kind = if lag.state == crate::releaselag::LagState::Stuck { "stuck" } else { "lag" };
    let said = match facts {
        FollowFact::Wait { why: Some(why), .. } => format!("The follower is waiting: {why:.200}. "),
        _ => String::new(), // The cause is already in lag.reason.
    };
    let escalate = crate::releaselag::escalate_after(lag.page_after_s) / 60;
    format!("P0 fleet release {kind}{}: {}. Main has waited {} min for a release that stands, {} min is the bar. Live release {} is {} commits behind main {} (first-parent count); the oldest unreleased arrival on main is {}s old, the newest {}s. {said}{build}{} Cure the cause and restore a qualified release.",
        if escalated { " (escalated)" } else { "" }, lag.reason.as_deref().unwrap_or(""), lag.waiting_s / 60, lag.page_after_s / 60, short(&lag.release), lag.behind.unwrap_or(0), short(tip),
        lag.age_s, lag.newest_age_s,
        if escalated { "This is this episode's one escalation.".to_owned() } else { format!("This is this episode's one page until main has waited {escalate} min.") })
}

/// The release on trial: the one live still names, the one the front runs since when. Live moves to it when it passed.
pub fn on_trial(estate_root: &Path) -> Option<(String, String, u64)> {
    let held = fleetd_infra::fs::read_regular(&estate_root.join("follow-activation.json")).ok()?;
    let a: Option<Activation> = serde_json::from_slice(&held).ok()?;
    a.filter(|a| !a.reverts_breached_release).map(|a| (a.from, a.to, a.at))
}

pub fn status(s: &ReleaseFollowerSettings, now: u64) -> Result<serde_json::Value, String> {
    let state = load_state(&s.estate_root.join("follow-state.json"))?;
    let live = front_live_sha(s).ok();
    let (pinned_units, stale_daemons) = match live.as_deref() {
        Some(sha) => {
            let pinned = crate::route_unit_install::intentionally_pinned(&s.channel);
            let mut exempt: Vec<&str> = pinned.iter().map(String::as_str).collect();
            exempt.push(s.front_unit.as_str());
            (
                pinned_release_units(&s.unit_dir, &s.estate_root, sha, &exempt),
                stale_resident_daemons_in(Path::new("/proc"), &s.estate_root, sha),
            )
        }
        None => (Vec::new(), Vec::new()),
    };
    // The front's drop-in names the release on trial already; the live link, which the tools read, does not.
    let trial = on_trial(&s.estate_root);
    let zone = fleetd_infra::time::Zone::local();
    let clock = |at: u64| { let at = i64::try_from(at).unwrap_or(i64::MAX); format!("{} {}", zone.clock_12h(at), zone.abbr_at(at)) };
    let rows = release_follow_rows::standing(s);
    let held = rows.as_ref().is_ok_and(|rows| !rows.is_empty());
    let mut says = match &trial {
        Some((from, to, at)) => format!("live {}, on trial {} since {}", short(from), short(to), clock(*at)),
        None => live.as_deref().map_or("the live release does not read".to_owned(), |l| format!("live {}, none on trial", short(l))),
    };
    if let Some(words) = rehearsal_says(s, &state, held, now, &clock) { says.push_str(&format!("; {words}")); }
    Ok(serde_json::json!({
        "says": says, "on_trial": trial.as_ref().map(|(_, to, at)| serde_json::json!({"sha": to, "since": at})),
        "channel": s.channel, "estate": s.estate_root, "live": trial.map(|(from, ..)| from).or(live),
        "last_follow_decision": state.last_follow_decision,
        "not_without": rows.map_or_else(|e| serde_json::json!(e), |rows| serde_json::json!(rows)),
        "last": state.last, "last_flip_at": state.last_flip_at, "build_job": state.build_job, "prebuild": state.prebuild, "rehearsal": state.rehearsal, "wake_at": state.wake_at, "release_lag": state.lag, "release_proof": state.release_proof, "presses": state.presses, "watch_ends": state.watch_ends, "owed_pages": state.owed_pages, "page_seat": s.page_seat,
        "lag_page": crate::releaselag::read_page_memory(&s.estate_root.join(crate::releaselag::LAG_PAGE_NAME)),
        "lag_settings": s.lag,
        "pinned_release_units": pinned_units,
        "stale_resident_daemons": stale_daemons,
    }))
}

/// The rehearsal a standing row made of main's newest sound commit, in the status line's words: the commit, the release
/// it was rehearsed beside, whether its release is staged, when it started and what its staging proof answered. `None`
/// when no row holds the switch, when nothing was rehearsed, or when its start is older than
/// `release.follow.hold_rehearsal_s`: a stale rehearsal names nothing here, because a line that says the switch is being
/// watched when it is not is worse than one that says nothing.
fn rehearsal_says(s: &ReleaseFollowerSettings, state: &FollowState, held: bool, now: u64, clock: &dyn Fn(u64) -> String) -> Option<String> {
    let r = state.rehearsal.as_ref()?;
    if !held || !s.enabled || s.hold_rehearsal_s == 0 || now.saturating_sub(r.at) > s.hold_rehearsal_s { return None; }
    // The record, not the state's own `settled`: it is set for a proof that passed, one that went red and one that left
    // no result alike, and this is the word the owner reads before he moves the switch.
    let proof = if state.release_proof.release != r.sha { "proof not started".to_owned() } else {
        // Since the start of the run the state names, not 0: during the one retry of a "none" proof the first run's
        // row is still in the record, and reading it names the dead run while the retry is live.
        let end = release_follow_proof::outcome(&s.estate_root, &r.sha, state.release_proof.started);
        match end { Some(end) => format!("proof {end}"), None if state.release_proof.settled => "proof left no result".to_owned(), None => "proof running".to_owned() }
    };
    Some(format!("rehearsing {} beside {}, {}, started {} ({} ago), {proof}", short(&r.sha), short(&r.beside),
        if r.staged { "staged" } else { "not staged yet" }, clock(r.at), fleetd_infra::time::ago_words(now.saturating_sub(r.at))))
}

enum Flip<'a> {
    /// `judge_first`: a watch still open goes on judging while the build runs, so the tick never waits for it. `breached` is
    /// set when the live release breached before the flip: the answer is its revert's, and nothing was flipped to. An
    /// `ordinary` follow yields to a watch that holds it again.
    Follow { opening: Option<&'a Sample>, prior: Option<&'a Sample>, build_fact: &'a mut Option<FollowFact>, judge_first: bool, ordinary: bool, call_waits: bool, breached: &'a mut bool },
    /// Back to the release before: it waits for no other flip. `silent`: the front's process answers nobody.
    Revert { silent: bool },
}

/// Where a commit is checked out to be staged.
fn checkout(s: &ReleaseFollowerSettings, sha: &str) -> PathBuf { s.scratch.join(format!("current-rel-{}", sha.get(..8).unwrap_or(sha))) }

/// The release folder of a built commit, made by its own tree's script with its own client.
fn stage_release(host: &mut dyn Host, wt: &Path, bin: &Path, rel: &Path) -> Result<(), String> {
    let client = pinned_client(wt)?;
    ok(host, &["sh", "scripts/stage-fleetd", "--client", &client.display().to_string(), &bin.display().to_string(), &rel.display().to_string()], wt)?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn follow(s: &ReleaseFollowerSettings, host: &mut dyn Host, lock: &InheritedLock, state: &mut FollowState, live: &str, sha: &str, behind: u64, now: u64, clock: &TickClock, flip: Flip<'_>) -> Result<String, String> {
    let wt = checkout(s, sha);
    let said = follow_in(s, host, lock, state, live, sha, behind, now, clock, &wt, flip);
    // The candidate's checkout goes on every path, so a red or refused tick leaves no worktree behind.
    if wt.exists() {
        if let Err(e) = git(host, &s.repo, &["worktree", "remove", "--force", &wt.display().to_string()]) {
            return said.map(|l| format!("{l}; worktree left: {e}")).map_err(|l| format!("{l}; worktree left: {e}"));
        }
    }
    said
}

const NO_FRONT: &str = "MainPID 0: no front runs";

/// The front's main pid (> 0) and restart count, or why they did not read: an unread canary is a red one.
fn front_reading(host: &mut dyn Host, unit: &str, cwd: &Path) -> Result<(u32, u64), String> {
    let pid: u32 = unit_prop(host, unit, "MainPID", cwd).parse().map_err(|e| format!("MainPID unread: {e}"))?;
    if pid == 0 { return Err(NO_FRONT.to_owned()); }
    let restarts: u64 = unit_prop(host, unit, "NRestarts", cwd).parse().map_err(|e| format!("NRestarts unread: {e}"))?;
    Ok((pid, restarts))
}

/// One reading of the serving front for the watch: systemd's pid, restarts and unit CPU, and the front's own `ops.stats`
/// uptime and calls (only when the process that answered is the one systemd names). An unread pid or restart count fails.
fn front_sample(host: &mut dyn Host, s: &ReleaseFollowerSettings, cwd: &Path) -> Result<Sample, NoSample> {
    let (pid, restarts) = match front_reading(host, &s.front_unit, cwd) {
        Err(why) if why == NO_FRONT => return Err(NoSample::NoProcess(unit_prop(host, &s.front_unit, "ActiveState", cwd))),
        read => read?,
    };
    let cpu_ns = unit_prop(host, &s.front_unit, "CPUUsageNSec", cwd).parse().ok();
    let data = host.front_stats(&s.hook_sock).ok();
    let stats = data.as_ref().and_then(|d| release_follow_watch::stats_fields(d, pid));
    let answers = data.as_ref().and_then(|d| release_follow_watch::answers_fields(d, pid));
    Ok(Sample { pid, restarts, cpu_ns, up_s: stats.map(|(up, _)| up), calls: stats.and_then(|(_, calls)| calls), answers,
        board_at: s.watch.look_board.as_deref().and_then(release_follow_watch::board_at), health: data.as_ref().and_then(|d| release_follow_watch::health_fields(d, pid)), kinds: data.as_ref().and_then(|d| release_follow_watch::kinds_fields(d, pid, cpu_ns)).unwrap_or_default() })
}

/// Measure the serving process through staging, ending just before the flip. For a short build use the
/// prior tick's sample if it covers the minimum or wait out the rest; never mix process incarnations.
fn pre_flip_baseline(s: &ReleaseFollowerSettings, host: &mut dyn Host, opening: Option<&Sample>, prior: Option<&Sample>) -> Option<Baseline> {
    let last = front_sample(host, s, &s.scratch).ok()?;
    last.up_s?;
    let min = s.watch.baseline_s;
    let mut earliest = (&last, 0);
    for first in [opening, prior].into_iter().flatten() {
        let Some(base) = release_follow_watch::baseline(first, &last) else { continue; };
        if base.span_s >= min { return Some(base); }
        if base.span_s > earliest.1 { earliest = (first, base.span_s); }
    }
    host.sleep(min.saturating_sub(earliest.1));
    let end = front_sample(host, s, &s.scratch).ok()?;
    release_follow_watch::baseline(earliest.0, &end).filter(|b| b.span_s >= min)
}

/// The note a finalization that persisted a watch carries, including recovery.
fn armed_watch_note(s: &WatchSettings, watch: Option<&Watch>) -> String {
    let Some(watch) = watch else { return String::new(); };
    let rates = watch.baseline.as_ref().map_or("pre-flip rates unread".to_owned(), |b| format!("pre-flip {} cores, {} calls/s over {} s",
        b.cores.map_or("unread".to_owned(), |c| format!("{c:.2}")), b.calls_per_s.map_or("unread".to_owned(), |c| format!("{c:.1}")), b.span_s));
    format!("; watch armed for release.follow.watch_s {} ({rates})", s.window_s)
}

/// A release somebody asks to have taken back while its watch is open (`<estate>/take-back.json`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct TakeBackAsk { sha: String, actor: String, reason: String, at: u64 }

/// How long such an ask stands: past it the state its asker saw is gone.
const TAKE_BACK_S: u64 = 1800;

fn take_back_path(s: &ReleaseFollowerSettings) -> PathBuf { s.estate_root.join("take-back.json") }

fn take_back_asked(s: &ReleaseFollowerSettings, now: u64) -> Option<TakeBackAsk> {
    let ask: TakeBackAsk = serde_json::from_slice(&fleetd_infra::fs::read_regular(&take_back_path(s)).ok()?).ok()?;
    (now.saturating_sub(ask.at) < TAKE_BACK_S).then_some(ask)
}

/// Ask for the live release to be taken back (`fleetd tick release follow --take-back`): the follower's own unit
/// does it, by the revert a breach runs, and says who asked and why wherever a breach is said. Refused for any
/// release but the live one under its open watch.
pub fn ask_take_back(s: &ReleaseFollowerSettings, sha: &str, actor: &str, reason: &str, now: u64) -> Result<String, String> {
    let (actor, reason) = (actor.trim(), reason.trim());
    if actor.is_empty() || reason.is_empty() { return Err("say who asks (--actor) and in one line why (--reason)".to_owned()); }
    let live = front_live_sha(s)?;
    if sha.len() < 12 || !live.starts_with(sha) { return Err(format!("{sha} is not the live release, {live} is")); }
    let state = load_state(&s.estate_root.join("follow-state.json"))?;
    let Some(w) = state.watch.filter(|w| w.sha == live) else {
        return Err(format!("no watch is open on {}, so the release before it is no longer the proven way back: land the undo of what is wrong and ask for that commit with --break-glass", short(&live)));
    };
    save_json(&take_back_path(s), &TakeBackAsk { sha: live.clone(), actor: actor.to_owned(), reason: reason.to_owned(), at: now })?;
    Ok(format!("{} goes back to {} at the follower's next pass", short(&live), short(&w.previous)))
}

/// An ask no pass can take any more is told to its asker once and dropped: the watch it needs is closed, or a flip that did not
/// settle outlasted it. One whose release went back is done. An asker no page reaches is the land lead's to tell.
// writes: fleet's own
fn tell_lapsed(s: &ReleaseFollowerSettings, host: &mut dyn Host, state: &mut FollowState, now: u64) {
    let path = take_back_path(s);
    let Some(ask) = fleetd_infra::fs::read_regular(&path).ok().and_then(|raw| serde_json::from_slice::<TakeBackAsk>(&raw).ok()) else { return };
    if !state.taken_back.as_ref().is_some_and(|t| t.sha == ask.sha) {
        let why = if !state.watch.as_ref().is_some_and(|w| w.sha == ask.sha) { "no watch is open".to_owned() }
            else if now.saturating_sub(ask.at) >= TAKE_BACK_S { format!("no pass could take it within {} minutes", TAKE_BACK_S / 60) }
            else { return };
        let body = format!("the take-back asked for {} lapsed: {why}. Nothing was taken back; the reason given was: {}", short(&ask.sha), ask.reason);
        tell_asker(host, state, format!("take-back-lapsed/{}-{}", short(&ask.sha), ask.at), &ask.actor, &body, now);
    }
    let _ = std::fs::remove_file(path);
}

/// Tell the one who asked for something how it ended; the land lead, where no page reaches the asker.
pub(crate) fn tell_asker(host: &mut dyn Host, state: &mut FollowState, key: String, actor: &str, body: &str, now: u64) {
    if host.page_lag(actor, &crate::releaselag::render_page(&key, actor, body), &key).is_err() {
        owe_page(state, key, format!("{body} (asked by {actor})"), now);
    }
}

const BOARD_KEY: &str = "look-board/";
pub(crate) const ROWS_KEY: &str = "rows-unread/";

/// The front's look loop standing with nobody to say so: the front that stands cannot, so this tick does, a watch
/// open or not. A board that did not read says nothing and ends nothing.
fn tell_board(s: &ReleaseFollowerSettings, state: &mut FollowState, now: u64) {
    let bar = s.watch.board_page_s;
    let Some(at) = s.watch.look_board.as_deref().filter(|_| bar > 0).and_then(release_follow_watch::board_at) else { return };
    let age = now.saturating_sub(at);
    if age <= bar { standing_ended(state, BOARD_KEY); return; }
    if state.owed_pages.keys().chain(&state.standing_paged).any(|key| key.starts_with(BOARD_KEY)) { return; }
    let zone = fleetd_infra::time::Zone::local();
    let since = i64::try_from(at).unwrap_or(i64::MAX);
    owe_standing(state, format!("{BOARD_KEY}{at}"), format!("the front's look loop stands since {} {} ({} minutes): nothing it looks after is looked at, and landings may stand with it. \
        `fleet q clock --passes` and the journal of {} name the pass that runs long. A release still under its watch goes back by `fleetd tick release follow --take-back SHA --actor NAME --reason TEXT`",
        zone.clock_12h(since), zone.abbr_at(since), age / 60, s.front_unit), now);
}

/// Judge the armed watch on this tick's reading. -> a note for the tick's line, and the tick's whole answer when it breached.
#[allow(clippy::too_many_arguments)]
// writes: fleet's own
fn watch_tick(s: &ReleaseFollowerSettings, host: &mut dyn Host, lock: &InheritedLock, state: &mut FollowState, live: &str, reading: Option<Result<Sample, NoSample>>, units: Option<&std::collections::BTreeMap<String, Option<release_follow_watch::UnitReading>>>, clock: &TickClock) -> (String, Option<Result<String, String>>) {
    let Some(mut w) = state.watch.take() else { return (String::new(), None) };
    let now = clock.now();
    if w.sha != live {
        let never = cut_open_watch(s, state, &w, now, &format!("by another hand, to {},", short(live)));
        let said = never.map_or_else(String::new, |why| format!(" not judged ({why})"));
        return (format!("; the watch on {} closed{said}: the front runs {} (a later flip or a hand mint)", short(&w.sha), short(live)), None);
    }
    if let Some(ask) = take_back_asked(s, now).filter(|a| a.sha == live) {
        let why = format!("asked for by {}: {}", ask.actor, ask.reason);
        // Somebody's own word needs no revert arm.
        let mut s = s.clone();
        s.watch.revert = true;
        let line = revert(&s, host, lock, state, w, &why, Vec::new(), now, clock);
        let _ = std::fs::remove_file(take_back_path(&s));
        return (String::new(), Some(line));
    }
    let Some(read) = reading else {
        release_follow_watch::record_end(&mut state.watch_ends, &w, now, WatchOutcome::Cut);
        return (format!("; the watch on {} closed: release.follow.watch_s is 0", short(&w.sha)), None)
    };
    let (crash_breach, crash_note) = release_follow_watch::judge_unit_crashes(&mut w, units, now, &s.watch);
    let (cores_breach, cores_note) = release_follow_watch::judge_units(&mut w, units, now, &s.watch);
    let at_fault: Vec<String> = w.units.iter().filter(|u| [&crash_breach, &cores_breach].into_iter().flatten().any(|b| b.split_whitespace().any(|word| word == u.as_str()))).cloned().collect();
    let unit_breach = crash_breach.or(cores_breach);
    let unit_note = [crash_note, cores_note].into_iter().flatten().reduce(|a, b| format!("{a}; {b}"));
    let (answer_breach, answer_note) = match &read { Ok(r) => release_follow_watch::judge_answers(&mut w, r, &s.watch), Err(_) => (None, None) };
    let (health_breach, health_note) = match &read {
        Ok(r) => { let load = host.load_ratio(); release_follow_watch::judge_health(&mut w, r, load, now, &s.watch) }
        Err(_) => (None, None),
    };
    let callers = refused_since(s, &w.sha, w.armed_at.saturating_sub(s.canary_s));
    let (answer_breach, answer_note) = (answer_breach.or(health_breach).or(callers.breach), [answer_note, health_note, callers.note].into_iter().flatten().reduce(|a, b| format!("{a}; {b}")));
    let verdict = release_follow_watch::keep_open(release_follow_watch::judge(&mut w, read, now, &s.watch), &w, units, now, &s.watch);
    // The per-unit cores bar and the front-answer judge revert at any hub load and across any environment change; a
    // front crash or a dark front is judged first, then the fronts' own answers and health, then the release units.
    let verdict = match (&verdict, answer_breach, unit_breach) {
        (release_follow_watch::Verdict::Breach(_), _, _) => verdict,
        (_, Some(why), _) => release_follow_watch::Verdict::Breach(why),
        (_, _, Some(why)) => release_follow_watch::Verdict::Breach(why),
        _ => verdict,
    };
    let answer_note = [answer_note, owe_told(s, state, &mut w, now)].into_iter().flatten().reduce(|a, b| format!("{a}; {b}"));
    match verdict {
        Verdict::Open(line) => {
            let extra = answer_note.map(|n| format!("; {n}")).unwrap_or_default() + &unit_note.map(|n| format!("; {n}")).unwrap_or_default();
            let note = format!("; watch on {}: {line}{extra}", short(&w.sha));
            state.watch = Some(w);
            (note, None)
        }
        Verdict::Passed(line) => {
            let judged = release_follow_watch::health_judged(&w, &s.watch);
            release_follow_watch::record_end(&mut state.watch_ends, &w, now, if judged { WatchOutcome::Passed } else { WatchOutcome::NotJudged });
            // An unjudged window clears nothing: the next setback still counts as one more in a row.
            if judged { state.setback = None; }
            let extra = answer_note.map(|n| format!("; {n}")).unwrap_or_default() + &unit_note.map(|n| format!("; {n}")).unwrap_or_default();
            let blind = release_follow_watch::health_never_judged(&w, &s.watch);
            if let (false, Some(why)) = (judged, &blind) {
                owe_page(state, not_judged_key(&w), format!("Release {}: its post-flip watch ended and {why}. \
                    It stays live and the next release follows as usual, but this is no green window: the export does not take it. \
                    Read the hub's load and the pre-flip reading in the follow line.", short(&w.sha)), now);
            }
            let blind = blind.map(|n| format!("; {n}")).unwrap_or_default();
            (format!("; watch on {} {}: {line}{extra}{blind}", short(&w.sha), if judged { "passed" } else { "ended not judged" }), None)
        }
        Verdict::Breach(why) => {
            let why = state.kinds.dearest(&w.sha).map_or(why.clone(), |t| format!("{why}; the front's cores by kind of call: {t}"));
            (String::new(), Some(revert(s, host, lock, state, w, &why, at_fault, now, clock)))
        }
    }
}

/// Owe the land lead a page, once a watch, for each op whose refusals passed their limit and do not revert the release.
fn owe_told(s: &ReleaseFollowerSettings, state: &mut FollowState, w: &mut Watch, now: u64) -> Option<String> {
    let mut said = Vec::new();
    for (op, named) in w.health.named.iter_mut().filter(|(_, n)| !n.paged) {
        named.paged = true;
        said.push(format!("{op} goes to the land lead"));
        owe_page(state, format!("release-refusals/{}/{op}", short(&w.sha)), format!("Release {}: {}. It is not rolled back, because {op} is not one of the ops everybody needs (release.follow.health_revert_ops: {}). \
            If one caller made most of them, look at that caller first; if many did, at what the release changed for {op}.",
            short(&w.sha), named.said, s.watch.health.revert_ops.join(", ")), now);
    }
    (!said.is_empty()).then(|| said.join("; "))
}

fn owe_page(state: &mut FollowState, key: String, body: String, now: u64) {
    state.owed_pages.entry(key).or_insert(OwedPage { body, since: now, why: None });
    while state.owed_pages.len() > OWED_PAGES_KEPT {
        let Some(oldest) = state.owed_pages.iter().min_by_key(|(_, p)| p.since).map(|(k, _)| k.clone()) else { break };
        state.owed_pages.remove(&oldest);
    }
}

/// Owe a page for a condition every tick sees again: once, until [`standing_ended`] says it is over.
pub(crate) fn owe_standing(state: &mut FollowState, key: String, body: String, now: u64) {
    if !state.standing_paged.contains(&key) { owe_page(state, key, body, now); }
}

/// The condition under `prefix` is over: a page of it nobody got is no longer true, and the next one is news.
pub(crate) fn standing_ended(state: &mut FollowState, prefix: &str) {
    state.owed_pages.retain(|key, _| !key.starts_with(prefix));
    state.standing_paged.retain(|key| !key.starts_with(prefix));
}

/// Hand the land lead one page.
fn page_lead(s: &ReleaseFollowerSettings, host: &mut dyn Host, key: &str, body: &str) -> Result<(), String> {
    let seat = s.page_seat.trim();
    if seat.is_empty() { return Err("the project's roster names no active lead, and land.red_cap.lead and release.lag_page_seat name no seat".to_owned()); }
    let body = &s.lag.said(body);
    host.page_lag(seat, &crate::releaselag::render_page(key, seat, body), key)
}

/// A release that ships a timer nobody installed does without its work, and no unit fails to say so. The key is the
/// page's own words, so the lead gets each once.
fn tell_missing(s: &ReleaseFollowerSettings, host: &mut dyn Host, missing: &[String]) -> String {
    if missing.is_empty() { return String::new(); }
    let body = format!("the live release ships timers that are not installed here, so their work is not done: {}. A flip installs none by itself: \
        write each service and timer as routes.json names it and enable the timer, or say why not", missing.join(" "));
    let key = format!("release-timers/{}", &fleetd_infra::crypto::sha256_hex(s.lag.said(&body).as_bytes())[..12]);
    page_lead(s, host, &key, &body).map_or_else(|e| format!("; page {key} reached nobody: {e}"), |()| String::new())
}

/// Try every owed page. -> what this tick's line says of them; one that did not arrive stays owed with its reason.
fn deliver_owed(s: &ReleaseFollowerSettings, host: &mut dyn Host, state: &mut FollowState) -> String {
    let seat = s.page_seat.trim();
    let mut said = String::new();
    let standing = &mut state.standing_paged;
    state.owed_pages.retain(|key, page| {
        match page_lead(s, host, key, &page.body) {
            Ok(()) => {
                if [ACTIVATION_KEY, SPLIT_KEY, HELD_KEY, REFUSED_KEY, RED_KEY, BOARD_KEY, ROWS_KEY].iter().any(|p| key.starts_with(p)) { standing.insert(key.clone()); }
                said.push_str(&format!("; paged {seat} ({key})"));
                if let Some(of) = key.strip_prefix("release-proof:") {
                    if let Err(why) = release_follow_proof::record_paged(&s.estate_root, of) {
                        said.push_str(&format!("; {why}"));
                    }
                }
                false
            }
            Err(why) => { said.push_str(&format!("; page {key} reached nobody: {why}")); page.why = Some(why); true }
        }
    });
    said
}

/// The follower's pages that reached nobody, from its record, for the health page: a page nobody gets is a fault that only
/// a log would name. No record is no follower and no fault; one that does not read is said.
pub fn unpaged(estate_root: &Path) -> Vec<String> {
    let path = estate_root.join("follow-state.json");
    let bytes = match fleetd_infra::filecache::read_bounded(&path, STATE_MAX_BYTES) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(e) => return vec![format!("release follower record unread: {}: {e}", path.display())],
    };
    let state: FollowState = match serde_json::from_slice(&bytes) {
        Ok(s) => s,
        Err(e) => return vec![format!("release follower record unread: {}: {e}", path.display())],
    };
    let lag = state.lag.iter().filter(|l| l["delivery"] == "undelivered")
        .map(|l| format!("release lag page reached nobody: {}", l["why"].as_str().unwrap_or("no reason recorded")));
    state.owed_pages.iter().filter_map(|(key, p)| Some(format!("release page {key} reached nobody: {}", p.why.as_ref()?))).chain(lag).collect()
}

/// The most of follow-state.json the health page reads.
const STATE_MAX_BYTES: u64 = 16 << 20;

/// The watch's revert arm: the follower's own verified flip (activation journal, fenced front-swap, canary, certify, live,
/// hub entries, units) back onto the previous release; the watched commit is marked tried, so it is never deployed again,
/// and the why is posted to `release.follow.notice_room`. No release is deleted. With
/// `release.follow.watch_revert` off the breach is said and posted, and nothing moves.
#[allow(clippy::too_many_arguments)]
fn revert(s: &ReleaseFollowerSettings, host: &mut dyn Host, lock: &InheritedLock, state: &mut FollowState, w: Watch, why: &str, units: Vec<String>, now: u64, clock: &TickClock) -> Result<String, String> {
    let (cur, prev) = (short(&w.sha).to_owned(), short(&w.previous).to_owned());
    let line = if !s.watch.revert {
        release_follow_watch::record_end(&mut state.watch_ends, &w, now, WatchOutcome::Breached);
        owe_page(state, format!("release-setback/{cur}-kept"), format!("release {cur} breached its watch and still serves (release.follow.watch_revert is off): {why}"), now);
        Ok(format!("watch breach on {cur}, not reverted (release.follow.watch_revert off): {why}"))
    } else {
        state.tried.insert(w.sha.clone());
        state.taken_back = Some(TakenBack { sha: w.sha.clone(), relief: w.previous.clone(), units, at: now });
        // On disk before live moves, the watch still open: a pass of fabd-node beside the flip reads why it moved.
        state.watch = Some(w.clone());
        let unsaved = save_state(&s.estate_root.join("follow-state.json"), state).err();
        state.watch = None;
        if let Some(e) = unsaved { eprintln!("fleet release follow: why {cur} is taken back was not written before the flip ({e}): fabd may follow it"); }
        let flipped = follow(s, host, lock, state, &w.sha, &w.previous, 0, now, clock, Flip::Revert { silent: s.watch.unanswered_ticks > 0 && w.unanswered >= s.watch.unanswered_ticks });
        release_follow_watch::record_end(&mut state.watch_ends, &w, now, WatchOutcome::Breached);
        match flipped {
            Ok(l) => {
                owe_page(state, format!("release-setback/{cur}-reverted"), format!("release {cur} breached its watch and was taken back; {prev} serves again: {why}"), now);
                Ok(format!("reverted: {cur} -> {prev}: {why}; {l}"))
            }
            Err(e) => {
                owe_page(state, revert_failed_key(&w.sha), format!("release {cur} breached its watch and the flip back to {prev} FAILED, read the front: {why}"), now);
                Err(format!("reverted: REVERT FAILED, read the front: {cur} {why}; the flip back to {prev} said: {e}"))
            }
        }
    };
    let text = match &line { Ok(l) | Err(l) => format!("fleet release follow: {l}") };
    // A timer is no seat: the client signs the notice with the key enrolled for the unit this tick runs in. A refusal is
    // said on the line with that unit and, when it is not enrolled, the enrol command; it never fails the revert.
    let words = release_follow_watch::notice_argv(&s.watch, &w.sha, &text);
    let posted = match ok(host, &words.iter().map(String::as_str).collect::<Vec<_>>(), &s.scratch) {
        Ok(_) => format!("; posted to {}", s.watch.notice_room),
        Err(e) => format!("; the notice did not post: {e}{}", release_follow_watch::refusal_note(&s.watch, &s.channel)),
    };
    line.map(|l| format!("{l}{posted}")).map_err(|l| format!("{l}{posted}"))
}

pub fn read_release_units(host: &mut dyn Host, names: &[String], cwd: &Path) -> Option<std::collections::BTreeMap<String, Option<crate::release_follow_watch::UnitReading>>> {
    use std::collections::BTreeMap;
    if names.is_empty() { return Some(BTreeMap::new()); }
    let mut words: Vec<&str> = vec!["systemctl", "--user", "show", "-p", "Id,ActiveState,CPUUsageNSec,InactiveExitTimestampMonotonic,NRestarts,Type,Restart,RestartForceExitStatus,ExecStart", "--"];
    words.extend(names.iter().map(String::as_str));
    let (code, out) = host.run(&argv(&words), cwd);
    if code != 0 { return None; }
    let now_mon = fleetd_infra::time::monotonic_s().ok()?;
    let mut got = BTreeMap::new();
    for block in out.split("\n\n") {
        let fields: BTreeMap<&str, &str> = block.lines().filter_map(|l| l.split_once('=')).collect();
        let restarts = crash_restarts(&fields);
        let down = match fields.get("ActiveState").copied() {
            Some("active") => false,
            Some("activating" | "failed") if restarts.is_some_and(|n| n > 0) => true,
            _ => continue,
        };
        // Keep systemd's full unit id (`fleet-fabd.service`): release_unit_names keys the watch's list by unit file name.
        let unit = fields.get("Id").copied().unwrap_or("").trim().to_owned();
        if unit.is_empty() { continue; }
        // An ACTIVE unit whose CPU or start time did not parse is UNKNOWN (None), never a floor of 0: the read did not
        // name its CPU. A unit the show did not list at all is absent (it was not active), which is a unit new now.
        let release = fields.get("ExecStart").and_then(|e| release_of_exec(e));
        let parsed = match (
            fields.get("CPUUsageNSec").copied().unwrap_or("").trim().parse::<u64>(),
            fields.get("InactiveExitTimestampMonotonic").copied().unwrap_or("").trim().parse::<u64>(),
        ) {
            _ if down => Some(crate::release_follow_watch::UnitReading { restarts, release, ..Default::default() }),
            (Ok(cpu_ns), Ok(start_us)) if start_us > 0 => {
                let up_s = now_mon - start_us as f64 / 1e6;
                (up_s > 0.0).then_some(crate::release_follow_watch::UnitReading { cpu_s: cpu_ns as f64 / 1e9, up_s: up_s as u64, restarts, release })
            }
            _ => None,
        };
        got.insert(unit, parsed);
    }
    Some(got)
}

/// A unit's NRestarts when each one is a crash: a resident that systemd puts back only when it failed. A restart by a person
/// or a flip counts none and starts the count again; a clean exit is not put back. A one-shot, a unit put back whatever its
/// exit, and one whose exit code asks for another try (the busy-retry drop-in) restart on purpose: None.
fn crash_restarts(fields: &std::collections::BTreeMap<&str, &str>) -> Option<u64> {
    let is = |key: &str| fields.get(key).map(|v| v.trim());
    let crash_only = is("Type")? != "oneshot" && matches!(is("Restart")?, "on-failure" | "on-abnormal" | "on-abort" | "on-watchdog") && is("RestartForceExitStatus")?.is_empty();
    is("NRestarts")?.parse().ok().filter(|_| crash_only)
}

/// The release a systemd ExecStart's `path=` lies under: its 40 hex, or `live`.
fn release_of_exec(exec: &str) -> Option<String> {
    let parts: Vec<&str> = exec.split_once("path=")?.1.split_whitespace().next()?.split('/').collect();
    parts.windows(2).find_map(|w| match w {
        ["releases", sha] if sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit()) => Some((*sha).to_owned()),
        ["live", "bin"] => Some("live".to_owned()),
        _ => None,
    })
}

fn release_units_for_watch(s: &ReleaseFollowerSettings) -> Vec<String> {
    crate::release_follow_watch::release_unit_names(&s.unit_dir, &s.estate_root)
        .into_iter()
        .filter(|n| n != &s.front_unit)
        .collect()
}

fn sample_front(host: &mut dyn Host, s: &ReleaseFollowerSettings, exe: &Path, cwd: &Path) -> Result<FrontIdentity, String> {
    let (pid, restarts) = front_reading(host, &s.front_unit, cwd)?;
    let (start_ticks, boot_id) = host.front_ready(&s.front_state_root.join("serve-phase.json"), pid, exe)?;
    Ok(FrontIdentity { pid, start_ticks, boot_id, restarts })
}

/// The client the candidate builds its fleetc from: the candidate tree's own go/client. Missing is an error,
/// never a stage without the client.
fn pinned_client(wt: &Path) -> Result<PathBuf, String> {
    let client = wt.join("go/client");
    if !client.join("go.mod").is_file() {
        return Err(format!("{} holds no go/client/go.mod (fleet's client): the follower never stages a release without it", wt.display()));
    }
    Ok(client)
}

/// Reconcile `<rel>/artifact-manifest.json` after staging or before flipping a preexisting release:
/// - Missing manifest: write a verified `door::ArtifactManifest` (`fleet-artifact-content-v1`).
/// - Hand-minted `schema: 1` manifest (from `scripts/stage-fleetd`): verify `commit == sha`, preserve
///   `tree`, `package_version`, `staged_by`, `no_checks_program` and any explicit `home_repo`, and atomically upgrade to
///   `fleet-artifact-content-v1` with full `record_digests` and `tree_digest`.
/// - Any other manifest (a release that was installed before, packed as it stood): verify via `door::verify_artifact` and require `report.sha == sha`
///   (refusing tampered trees, symlinks, unknown schemas, and wrong-sha manifests).
fn reconcile_manifest(
    rel: &Path,
    sha: &str,
    default_repo: Option<&Path>,
    now: u64,
) -> Result<(), String> {
    let door_settings = crate::door::DoorSettings::default();
    let manifest_path = rel.join(&door_settings.manifest_filename);
    match fleetd_infra::fs::read_regular(&manifest_path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            crate::door::write_staged_manifest(
                rel,
                sha,
                crate::door::Channel::Prod,
                default_repo,
                BTreeMap::new(),
                &door_settings,
                now,
            )
            .map_err(|e| format!("artifact manifest for {}: {e}", rel.display()))?;
            Ok(())
        }
        Err(e) => Err(format!("artifact manifest check for {}: {e}", rel.display())),
        Ok(bytes) => {
            let doc: serde_json::Value = serde_json::from_slice(&bytes)
                .map_err(|e| format!("artifact manifest check for {}: {e}", rel.display()))?;
            if doc.get("schema").and_then(serde_json::Value::as_u64) == Some(1) {
                let commit = doc
                    .get("commit")
                    .and_then(serde_json::Value::as_str)
                    .ok_or_else(|| {
                        format!(
                            "artifact manifest for {} (schema 1) names no commit, expected {sha}",
                            rel.display()
                        )
                    })?;
                if commit != sha {
                    return Err(format!(
                        "artifact manifest for {} names commit {commit}, expected {sha}",
                        rel.display()
                    ));
                }
                let mut extra = BTreeMap::new();
                for key in ["tree", "package_version", "staged_by", "no_checks_program"] {
                    if let Some(val) = doc.get(key).filter(|v| v.as_bool() == Some(true) || v.as_str().is_some_and(|s| !s.is_empty())) {
                        extra.insert(key.to_owned(), val.clone());
                    }
                }
                let home_override = doc
                    .get("home_repo")
                    .and_then(serde_json::Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(PathBuf::from);
                let home_repo = home_override.as_deref().or(default_repo);
                crate::door::write_staged_manifest(
                    rel,
                    sha,
                    crate::door::Channel::Prod,
                    home_repo,
                    extra,
                    &door_settings,
                    now,
                )
                .map_err(|e| format!("artifact manifest for {}: {e}", rel.display()))?;
                Ok(())
            } else {
                let report = crate::door::verify_artifact(rel, None, &door_settings)
                    .map_err(|e| format!("artifact manifest check for {}: {e}", rel.display()))?;
                if report.sha != sha {
                    return Err(format!(
                        "artifact manifest for {} names sha {}, expected {sha}",
                        rel.display(),
                        report.sha
                    ));
                }
                Ok(())
            }
        }
    }
}

/// `fleetd release-manifest DIR`: what the follower does to a release it staged, for one scripts/install has just unpacked or
/// built. DIR is named after its commit.
pub fn manifest_cli(args: &[String]) -> i32 {
    let [dir] = args else {
        eprintln!("usage: fleetd release-manifest DIR");
        return 2;
    };
    let rel = Path::new(dir);
    let sha = rel.file_name().unwrap_or_default().to_string_lossy();
    match reconcile_manifest(rel, &sha, None, fleetd_infra::time::now_epoch() as u64) {
        Ok(()) => 0,
        Err(why) => {
            eprintln!("fleetd release-manifest: {why}");
            1
        }
    }
}

/// Seconds between two certifications of the release a revert puts back, inside release.follow.canary_s.
const REVERT_PROBE_S: u64 = 5;

#[allow(clippy::too_many_arguments)]
fn follow_in(s: &ReleaseFollowerSettings, host: &mut dyn Host, lock: &InheritedLock, state: &mut FollowState, live: &str, sha: &str, behind: u64, now: u64, clock: &TickClock, wt: &Path, mut flip: Flip<'_>) -> Result<String, String> {
    let rel = s.estate_root.join("releases").join(sha);
    let prev = s.estate_root.join("releases").join(live).join("bin/fleetd");
    if !wt.exists() {
        git(host, &s.repo, &["worktree", "add", "--detach", &wt.display().to_string(), sha])?;
    }
    if !rel.join("bin/fleetd").exists() {
        pinned_client(wt)?;
        use crate::release_follower_build::{build, BuildFailure};
        let generation = state.build_generation.get(sha).copied().unwrap_or_default();
        let state_path = s.estate_root.join("follow-state.json");
        let started = std::time::Instant::now();
        let mut press = !state.presses.get(sha).is_some_and(|p| p.job.is_some());
        // A wait inside an open watch is the next tick's.
        let watching = state.watch.is_some() && matches!(flip, Flip::Follow { judge_first: true, .. });
        let (waited, left_building) = (std::cell::Cell::new(false), std::cell::Cell::new(false));
        let before_wait = |job: &str| {
            if watching {
                left_building.set(true);
                return Err("still building".to_owned());
            }
            waited.set(true);
            state.build_job = Some(job.to_owned());
            state.last = Some(serde_json::json!({"action": "build", "at": now, "live": live, "candidate": sha}));
            state.lag = None;
            save_state(&state_path, state)
        };
        let ask = !matches!(flip, Flip::Revert { .. });
        let mut unwanted = None;
        let mut submitted = None;
        let run = |words: &[String], dir: &Path| {
            // The presses go right behind the build's own submit, before anything is waited on.
            if press && words.iter().any(|w| w == "test") {
                press = false;
                let answer = host.run(words, dir);
                submitted = Some(crate::release_follower_build::presses(|w, d| host.run(w, d), &s.repo, &s.scratch, sha));
                return answer;
            }
            if !(ask && words.starts_with(&argv(&["fab", "job", "wait"]))) { return host.run(words, dir); }
            let look = [words, &argv(&["--timeout", &BUILD_LOOK_S.to_string()])].concat();
            for _ in 0..BUILD_LOOKS {
                let (code, said) = host.run(&look, dir);
                // 124 is the look's end, or a job's own exit: that one comes with the job's document.
                if code != 124 || said.contains("\"terminal\"") { return (code, said); }
                unwanted = unwanted_since(s, host, live, sha).ok().flatten();
                if unwanted.is_some() { return (-1, "the commit is not wanted any more".to_owned()); }
            }
            (-2, "the build's wait ended".to_owned())
        };
        let built = build(run, before_wait, &s.repo, &s.scratch, sha, s.build_ask(), 1, generation);
        if let Some(submitted) = submitted { keep_press(state, sha, submitted, now); }
        let bin = match built {
            Ok(bin) => {
                // A watch prebuild can replay instantly, which is not a sample of a cold wait.
                let seconds = started.elapsed().as_secs();
                if seconds > 0 && waited.get() && !state.last_follow_decision.as_ref().is_some_and(|d| d["prebuild_selected"] == true) {
                    state.build_wait_s.push(seconds);
                    let excess = state.build_wait_s.len().saturating_sub(BUILD_HISTORY);
                    state.build_wait_s.drain(..excess);
                }
                // The deploy/canary is not an overdue build.
                state.last = Some(serde_json::json!({"action": "deploy", "at": clock.now(), "live": live, "candidate": sha}));
                save_state(&state_path, state)?;
                bin
            },
            Err(e) if unwanted.is_some() => {
                let why = unwanted.unwrap_or_default();
                if let Some(job) = e.job().filter(|_| why.contains(UNWANTED)) {
                    crate::release_follower_build::cancel_prebuild(|w, d| host.run(w, d), &s.scratch, job);
                }
                state.build_job = None;
                return Ok(why);
            }
            Err(e) if left_building.get() => {
                let job = e.job().map(str::to_owned);
                let mut said = format!("yield: {} builds ({}) while the watch on {} judges it; the first tick after the build flips", short(sha), job.as_deref().unwrap_or("job unread"), short(live));
                match job.as_deref().map(|j| host.wake_when_built(&s.channel, j)) {
                    Some(Ok(true)) => said.push_str(", woken when it ends"),
                    Some(Err(why)) => said.push_str(&format!(" (no wake at its end: {why})")),
                    Some(Ok(false)) | None => {}
                }
                state.prebuild = Some(Prebuild { sha: sha.to_owned(), job, at: now, watched: live.to_owned() });
                return Ok(said);
            }
            Err(e) => {
                // Keep typed evidence until the page fact is made. Never infer a failed job from a client exit
                // or forward command output, and never attach an older candidate's job to a failed submit.
                state.build_job = e.job().map(str::to_owned);
                if let Flip::Follow { build_fact, .. } = flip {
                    let (result, reason) = match &e {
                        BuildFailure::Confirmed { state: "CANCELLED", .. } => ("failed", "Fab cancelled the release build"),
                        BuildFailure::Confirmed { state: crate::release_follower_build::ARTIFACTS_GONE, .. } => ("failed", "Fab no longer holds the release build's files; the next tick builds again under a new key"),
                        BuildFailure::Confirmed { .. } => ("failed", "Fab confirmed the release build FAILED"),
                        BuildFailure::WaitTimedOut { .. } => ("timed out", "the build wait expired; the Fab job may still be running"),
                        BuildFailure::Retryable { .. } => ("unconfirmed", "no verified release build result and artifacts; retry the same key"),
                    };
                    *build_fact = Some(FollowFact::Follow { candidate: Some(sha.to_owned()), result: result.to_owned(),
                        step: Some("build".to_owned()), reason: Some(reason.to_owned()), why: None });
                }
                if matches!(e, BuildFailure::Confirmed { .. }) {
                    let next = generation.checked_add(1).ok_or("Fab build generation exhausted")?;
                    state.build_generation.insert(sha.to_owned(), next);
                    save_state(&state_path, state)?;
                }
                return Err(e.to_string());
            }
        };
        stage_release(host, wt, &bin, &rel)?;
    } else if !rel.join("bin/fleetc").exists() {
        return Err(format!("{} already exists without bin/fleetc (staged without --client)", rel.display()));
    }
    reconcile_manifest(&rel, sha, Some(s.repo.as_path()), now)?;
    // A way back is taken as it stands: nothing new may fail there.
    if !matches!(flip, Flip::Revert { .. }) {
        crate::door::strip_write_bits_recursive(&rel, crate::door::DoorSettings::default().write_bits_mask)
            .map_err(|e| format!("{} was not closed to writes, nothing flipped: {e}", rel.display()))?;
    }
    require_route_scheduler_guard(s, host, &rel)?;
    // No <release>/fleetd -> bin/fleetd link: a --client release's fleetd/ is its catalog directory, and the front runs
    // bin/fleetd by its full path.
    let kept = state.kept_reading(live, clock.now()).cloned();
    let baseline = match &flip {
        Flip::Follow { opening, prior, .. } if s.watch.window_s > 0 && kept.is_none() => pre_flip_baseline(s, host, *opening, *prior),
        _ => None,
    };
    // The fetch, the build, the stage and the baseline ran since this tick judged the live release, and its watch ends
    // with this flip. The candidate carries the live release, so a breach takes that back and stops the flip.
    let mut judged_note = String::new();
    if state.watch.is_some() {
        if let Flip::Follow { breached, ordinary, .. } = &mut flip {
            let (_, note, reverted) = judge_live(s, host, lock, state, live, clock, true);
            if let Some(line) = reverted { **breached = true; return line; }
            if let Some(why) = watch_holds(s, state, clock.now()).filter(|_| *ordinary) {
                state.prebuild = Some(Prebuild { sha: sha.to_owned(), job: None, at: now, watched: live.to_owned() });
                return Ok(format!("yield: the watch on {} holds {} again: {why}{note}", short(live), short(sha)));
            }
            judged_note = note;
        }
    }
    if matches!(flip, Flip::Follow { ordinary: true, .. }) {
        if let Some(why) = red_in(s, host, live, sha) { return Ok(why); }
    }
    if !matches!(flip, Flip::Revert { .. }) {
        if let Some(why) = newer_intent(host, s, sha, clock) { return Ok(why); }
    }
    if unit_prop(host, &s.front_unit, "KillMode", wt) != "control-group" {
        return Err("no verified rollback without KillMode=control-group; nothing flipped".to_owned());
    }
    let serving = sample_front(host, s, &prev, wt);
    // Only a way back replaces a front that is not there, or one that answers nobody.
    let cold = matches!(flip, Flip::Revert { silent } if silent || serving.is_err());
    let before = if cold { FrontIdentity::nobody() } else { serving.map_err(|e| format!("the serving front did not read before the flip, nothing flipped: {e}"))? };
    let (prior_drop_in, _, metadata) = fleetd_infra::fs::read_no_follow_meta(&front_drop_in_path(s), u64::MAX, false)
        .map_err(|e| format!("read prior drop-in: {e}"))?;
    let prior_drop_in_mode = metadata.permissions().mode() & 0o777;
    if drop_in_release(std::str::from_utf8(&prior_drop_in).map_err(|e| e.to_string())?).map(|p| p.join("bin/fleetd")).as_deref() != Some(prev.as_path()) {
        return Err("the previous drop-in does not name the verified serving release".to_owned());
    }
    let on_disk = fleetd_infra::crypto::sha256_file(&prev).map_err(|e| format!("{}: {e}", prev.display()))?;
    let prior_image = if cold { on_disk.clone() } else { host.running_image(before.pid)? };
    if prior_image != on_disk {
        return Err("the serving binary differs from its on-disk image; no verified rollback".to_owned());
    }
    if let Flip::Follow { call_waits, .. } = &flip {
        if let Some(why) = unwanted_since(s, host, live, sha)? { return Ok(why); }
        if let Some(why) = call_holds(s, state, clock.now()).filter(|_| *call_waits) {
            state.prebuild = Some(Prebuild { sha: sha.to_owned(), job: None, at: now, watched: live.to_owned() });
            return Ok(format!("yield: {}: {why}", short(sha)));
        }
    }
    state.call_since = None;
    let flip_at = clock.now();
    // The lock and journal cover the child even if the tick dies; recovery always precedes reconciliation.
    let mut activation = Activation {
        from: live.to_owned(), to: sha.to_owned(), at: flip_at, prior_drop_in, prior_drop_in_mode, prior_image, before,
        reverts_breached_release: matches!(flip, Flip::Revert { .. }), watch: None, row: None, phase: ActivationPhase::Prepared,
    };
    save_json(&activation_path(s), &activation)?;
    let opened_note = journal_flip(s, &activation, FlipStep::Opened, flip_at);
    let exe = rel.join("bin/fleetd");
    let swap = if cold { cold_start(s, host, lock, &activation, wt) } else {
        fenced(host, lock, &["sh", "scripts/front-swap", "--unit", &s.front_unit, "--state-root", &s.front_state_root.display().to_string(), &exe.display().to_string()], wt)
    };
    // front-swap's exit is not the verdict: it can exit nonzero while the candidate serves. The serving executable is.
    let serving = serves(host, s, sha, wt);
    let swap_note = match (&swap, &serving) {
        (_, Ok(true)) => match &swap {
            Err(e) => format!(" (front-swap said {e}, yet {} serves, so the canary judges it)", short(sha)),
            Ok(_) => String::new(),
        },
        (Ok(_), Ok(false)) => return Err(format!("flip to {} refused: front-swap returned but {} does not serve; rollback is pending", short(sha), short(sha))),
        (Err(e), Ok(false)) => return Err(format!("flip to {} did not prove drain; rollback is pending: {e}", short(sha))),
        // front-swap returned 0 only after it itself saw a front of the candidate serving (its own MainPID and
        // /proc/<pid>/exe check and the ready phase record), so an unread exe here is not proof the flip failed: the
        // canary, which re-proves the ready process against the release binary, judges it.
        (Ok(_), Err(e)) => format!(" (front-swap returned 0; which release serves did not read ({e}), so the canary judges it)"),
        (Err(e), Err(u)) => return Err(format!("flip to {} did not prove drain; rollback is pending: {e}; which release serves after the swap did not read ({u})", short(sha))),
    };
    // A new release sits out the canary before live and the units follow the front.
    let verdict = if matches!(flip, Flip::Revert { .. }) { finish_revert(s, host, lock, &activation) } else { (|| {
        let first = sample_front(host, s, &exe, wt)?;
        // The executable and process are proven now. Even a red trial can have served traffic.
        // Only carry the receipt here; walk history after the activation has finished.
        let accepted = accepted_at(&s.front_state_root.join("serve-phase.json"), &first, flip_at, clock.now());
        state.acceptance = Some((live.to_owned(), sha.to_owned(), flip_at, accepted));
        require_drained(host, &activation.before)?;
        if first.restarts != activation.before.restarts { return Err("the manager restarted the front during the swap".to_owned()); }
        judged_note.push_str(&trial(s, host, state, sha, Some(live), clock).inspect_err(|row| activation.row = Some(row.clone()))?);
        if let Some(why) = front_sample(host, s, wt).ok().and_then(|r| release_follow_watch::board_never_written(&r, clock.now(), &s.watch)) { return Err(why); }
        let callers = refused_since(s, sha, flip_at);
        if let Some(why) = callers.breach { return Err(why); }
        judged_note.push_str(&callers.note.map(|n| format!("; {n}")).unwrap_or_default());
        certify_release(host, &rel, &s.hub_bin_names, &s.hook_sock).map_err(|e| format!("release not certified: {e}"))?;
        if sample_front(host, s, &exe, wt)? != first || front_live_sha(s).ok().as_deref() != Some(sha) {
            return Err("the ready process or configured release changed during the canary".to_owned());
        }
        Ok((first, s.canary_s))
    })() };
    let (ready, waited) = match verdict {
        Ok(proven) => proven,
        Err(why) => {
            // On record before the way back, for the pass that finds it unfinished.
            if let Err(e) = activation.row.as_ref().map_or(Ok(()), |_| save_json(&activation_path(s), &activation)) { eprintln!("fleet release follow: that a row took {} back was not written: {e}", short(sha)); }
            let rollback = match resolve_pending(s, host, lock, state, &activation, now, clock) {
                Ok(rolled_back) => rolled_back,
                Err(e) => e,
            };
            return Err(format!("canary red ({why}); {rollback}"));
        }
    };
    if matches!(flip, Flip::Follow { .. }) && s.watch.window_s > 0 {
        let units = release_units_for_watch(s);
        let floor_read = read_release_units(host, &units, &s.scratch);
        let unit_floor_known = floor_read.is_some();
        let unit_restarts = floor_read.iter().flatten()
            .filter_map(|(u, v)| Some((u.clone(), release_follow_watch::UnitRestarts { at: v.as_ref()?.restarts?, ..Default::default() }))).collect();
        // A rate for an active unit the read named; None (UNKNOWN) for one it saw active but could not read.
        let unit_floor = floor_read
            .map(|r| r.into_iter().map(|(u, v)| (u, v.filter(|v| v.up_s > 0).map(|v| v.cpu_s / v.up_s as f64))).collect())
            .unwrap_or_default();
        let (baseline, from_note) = match kept {
            // The note judged_from gives for it, also where the watch judged since has passed live meanwhile.
            Some((at, kept)) => (Some(kept), format!("; {} passed no watch, so the pre-flip reading is the one from {} s ago", short(live), clock.now().saturating_sub(at))),
            None => state.judged_from(live, baseline, clock.now()),
        };
        judged_note.push_str(&from_note);
        activation.watch = Some(Watch {
            sha: sha.to_owned(), previous: live.to_owned(), armed_at: clock.now(),
            pid: ready.pid, restarts: ready.restarts, baseline, points: Vec::new(), unanswered: 0,
            units, unit_floor, unit_floor_known, unit_restarts, unit_points: std::collections::BTreeMap::new(),
            answer_mark: None, answer_mark_up: None, answer_mark_pid: 0, answer_streak: 0, health: Default::default(),
            over: None, board_since: None,
        });
    }
    activation.phase = ActivationPhase::Committing { ready: ready.clone() };
    save_json(&activation_path(s), &activation)?;
    let effects = complete_green(s, host, lock, state, &activation, &rel, wt, now, clock)?;
    Ok(format!("followed: {} -> {} ({behind} behind -> 0), canary green after {waited} s, pid {}{swap_note}{opened_note}{effects}{judged_note}", short(live), short(sha), ready.pid))
}

/// How long a pass the selected release runs over the seats may take.
pub fn render_timeout_s(_global: &Path) -> u64 {
    crate::door::DoorSettings::DEFAULT_RENDER_TIMEOUT_SECS
}

fn converge_homes(host: &mut dyn Host, lock: &InheritedLock, rel: &Path, global: &Path, channel: &str) -> String {
    let (bin, estate) = (rel.join("bin/fleetd").display().to_string(), global.display().to_string());
    let words = [bin.as_str(), "tick", "release", "follow", "seat-config", "--channel", channel, "--state-root", &estate];
    let limit_s = render_timeout_s(global);
    let said = command_result(&words, host.run_fenced_within(&argv(&words), rel, lock, limit_s));
    let line = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    match said {
        Ok(out) if out.trim().is_empty() => format!("; seat config NOT converged: {bin}: it answered nothing"),
        Ok(out) => format!("; {}", line(&out)),
        Err(why) => format!("; seat config NOT converged: {}", line(&why)),
    }
}

/// The unit render a green flip owes, run by the binary of the release `rel` just selected (`fleetd tick release
/// follow flip-units`; the seat-config door's reason: this process is the release flipped away from, and the units it
/// would write are its own code's). The child shares follow.lock through the inherited descriptor and is killed past
/// [`render_timeout_s`]. Ok is the child's own notes for the flip's line; Err names the child and why it did not
/// render, and the caller falls back to this process's render — a rollback's put-back release can predate the verb
/// (every release before this one answers a usage error), and the units are what runs the next pass, so they cannot
/// wait for the next flip.
fn converge_units(host: &mut dyn Host, lock: &InheritedLock, rel: &Path, global: &Path, channel: &str) -> Result<String, String> {
    let (bin, estate) = (rel.join("bin/fleetd").display().to_string(), global.display().to_string());
    let words = [bin.as_str(), "tick", "release", "follow", "flip-units", "--channel", channel, "--state-root", &estate];
    let limit_s = render_timeout_s(global);
    let said = command_result(&words, host.run_fenced_within(&argv(&words), rel, lock, limit_s));
    let line = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    match said {
        Ok(out) if out.trim().is_empty() => Err(format!("{bin}: it answered nothing")),
        // The child's answer is the render's own "; "-led notes; a bare answer still gets its separator.
        Ok(out) => {
            let body = line(&out);
            Ok(if body.starts_with(';') { body } else { format!("; {body}") })
        }
        Err(why) => Err(line(&why)),
    }
}

/// Move the commit and push guards onto the release `rel`, with its own binary: every guarded repository whose
/// hooks name another release's programs, or the link `live`, or are not the text the installer left there. The
/// repositories are the installer's record (fleetd-infra guardhooks.rs), the registered checkouts and those of the
/// lease book; one with a guard that stands in no record is recorded here. A hook names the release that wrote it,
/// so one that does not move goes on judging with that release, which the gc keeps; it is named here, and the next
/// tick tries again. A repository with no guard is never given one, and none changes its profile. "" when every one
/// is there.
pub fn converge_hooks(host: &mut dyn Host, lock: &InheritedLock, rel: &Path, global: &Path, estate_root: &Path) -> String {
    use fleetd_infra::guardhooks::{self, Guard};
    let (fleetd, live) = (rel.join("bin/fleetd"), estate_root.join(LIVE_LINK).join("bin/fleetd"));
    let all_name = |guards: &[Guard], program: &Path| guards.iter().all(|g| g.fleetd == program);
    let mut note = String::new();
    let mut repos = BTreeSet::new();
    for read in [guardhooks::recorded(estate_root).map_err(|e| format!("the guard record: {e}")),
        guardhooks::registered(global, &fleetd_infra::fabhome::for_global(global)),
        fleetd_infra::claimsbook::repositories(global).map_err(|e| format!("the lease book: {e}"))] {
        match read {
            // By its real path, the one the installer records it under.
            Ok(found) => repos.extend(found.into_iter().map(|repo| std::fs::canonicalize(&repo).unwrap_or(repo))),
            Err(e) => note.push_str(&format!("; hooks NOT all read ({e})")),
        }
    }
    let line = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    let (mut moved, mut healed, mut kept, mut why) = (0, 0, Vec::new(), String::new());
    let mut stale = [("leak", Vec::new()), ("rail", Vec::new())];
    // A deleted clone's frozen hooks folder is left behind, and no release can write into it.
    for repo in repos.into_iter().filter(|repo| !guardhooks::no_repository(repo)) {
        let guards = match guardhooks::armed(&repo) {
            Ok(guards) if guards.is_empty() => continue,
            Ok(guards) => guards,
            Err(e) => { why = e.to_string(); kept.push(repo); continue; }
        };
        if let Err(e) = guardhooks::record(estate_root, &repo) { note.push_str(&format!("; {} NOT recorded as guarded ({e})", repo.display())); }
        if !all_name(&guards, &fleetd) || !guardhooks::as_written(estate_root, &repo, &guards) {
            stale[usize::from(guards.iter().any(|g| g.rail))].1.push((repo, guards));
        }
    }
    for (profile, repos) in stale {
        if repos.is_empty() { continue; }
        let mut words = argv(&[&fleetd.display().to_string(), "commit-guard", "install", "--apply", "--profile", profile]);
        for (repo, _) in &repos { words.extend(["--repo".to_owned(), repo.display().to_string()]); }
        let (code, said) = host.run_fenced_within(&words, rel, lock, render_timeout_s(global));
        // Read back, never the exit code: a release from before the fixed path writes hooks that name live, and one from
        // before the record of what it wrote leaves none.
        for (repo, before) in repos {
            let now = guardhooks::armed(&repo).unwrap_or_default();
            let there = !now.is_empty() && all_name(&now, &fleetd);
            if there && now == before && guardhooks::as_written(estate_root, &repo, &now) {
                // The installer's text already, only not on record.
            } else if now != before && (there || (!now.is_empty() && all_name(&now, &live))) {
                *(if all_name(&before, &fleetd) { &mut healed } else { &mut moved }) += 1;
            } else {
                if why.is_empty() { why = line(said.lines().find(|l| l.contains("REFUSED")).or(said.lines().last()).unwrap_or(&format!("exit {code}, it said nothing"))); }
                kept.push(repo);
            }
        }
    }
    if moved > 0 { note.push_str(&format!("; hooks: {moved} repositor(ies) moved onto this release")); }
    if healed > 0 { note.push_str(&format!("; hooks: {healed} repositor(ies) held text this release did not write, put back (the found text is beside each, <hook>.{})", guardhooks::REPLACED)); }
    if let Some(first) = kept.first() {
        note.push_str(&format!("; hooks of {} repositor(ies) NOT moved, each still runs the release it names (first {}: {why})", kept.len(), first.display()));
    }
    note
}

fn not_judged_key(w: &Watch) -> String { format!("release-not-judged/{}-{}", short(&w.sha), w.armed_at) }

/// Why a watch that ends with no breach is no green one: what it never judged. None is a judged release.
fn never_judged(w: &Watch, s: &WatchSettings) -> Option<String> {
    if release_follow_watch::health_judged(w, s) { return None; }
    release_follow_watch::health_never_judged(w, s)
}

/// One more release taken back, at `now`.
fn note_setback(state: &mut FollowState, now: u64) {
    let count = state.setback.map_or(0, |b| b.count).saturating_add(1);
    state.setback = Some(Setback { count, at: now });
}

/// The tick that judged the breach died before it recorded the watch's end: it ends red, whether or not the relief release
/// held. Left open on a breached release that serves again, it could pass.
fn end_breached_watch(state: &mut FollowState, breached: &str, now: u64) {
    if let Some(open) = state.watch.take_if(|w| w.sha == breached) {
        release_follow_watch::record_end(&mut state.watch_ends, &open, now, WatchOutcome::Breached);
    }
}

/// A green flip arms its own watch (or none). A watch still open here was cut short by this flip (a cure inside it), and is
/// recorded so by [`cut_open_watch`]: its release was never live for a whole window.
fn arm_watch(s: &ReleaseFollowerSettings, state: &mut FollowState, next: Option<Watch>, now: u64) {
    // A recovery that replays this flip after its state was saved finds its own watch already armed: that is no cut.
    if let Some(open) = state.watch.take().filter(|o| next.as_ref().is_none_or(|n| n.sha != o.sha || n.armed_at != o.armed_at)) {
        cut_open_watch(s, state, &open, now, "");
    }
    state.watch = next;
}

/// A watch still open while its release stopped being the live one was cut short: its release was never live for a whole
/// window. One cut before it judged anything is recorded not judged and paged, as at a window's end, whether this follower's
/// own flip replaced it ([`arm_watch`]) or another hand did ([`watch_tick`]: a hand mint, a later flip it did not make).
/// `how` says what replaced it, empty for this follower's own flip. -> why it was never judged, when it was not.
fn cut_open_watch(s: &ReleaseFollowerSettings, state: &mut FollowState, open: &Watch, now: u64, how: &str) -> Option<String> {
    let blind = never_judged(open, &s.watch);
    let stood = blind.is_none() && release_follow_watch::holds(open, &s.watch, s.min_interval_s, now).is_none();
    if stood { state.setback = None; }
    release_follow_watch::record_end(&mut state.watch_ends, open, now, if blind.is_some() { WatchOutcome::NotJudged } else if stood { WatchOutcome::Stood } else { WatchOutcome::Cut });
    if let Some(why) = &blind {
        let after = now.saturating_sub(open.armed_at);
        let replaced = if how.is_empty() { format!("was replaced {after} s after") } else { format!("was replaced {how} {after} s after") };
        owe_page(state, not_judged_key(open), format!("Release {} {replaced} its flip, inside its post-flip watch, and {why}. \
            Nothing says whether it was good; its burn may be in the pre-flip reading the next release is judged against.",
            short(&open.sha)), now);
    }
    blind
}

#[allow(clippy::too_many_arguments)]
fn complete_green(s: &ReleaseFollowerSettings, host: &mut dyn Host, lock: &InheritedLock, state: &mut FollowState, a: &Activation, rel: &Path, cwd: &Path, now: u64, clock: &TickClock) -> Result<String, String> {
    point_live(&s.estate_root, &a.to)?;
    let skills_adopted = adopt_legacy_skills_hub(s)
        .map_err(|e| format!("skills hub adoption still pending: {e}"))?;
    let culture_links = link_live_culture_skills(s.hook_homes.as_deref(), &s.estate_root);
    let bins = adopt_hub_bin(&s.hub_bin_dir, &s.hub_bin_names, &s.estate_root)
        .map_err(|e| format!("hub bin adoption still pending: {e}"))?;
    let units = match s.hook_homes.as_deref() {
        Some(global) => match converge_units(host, lock, rel, global, &s.channel) {
            Ok(note) => note,
            // The child failed or answered nothing: render here, as before the door, so a rollback to a release
            // that predates the verb still moves the units back. The worst case is what we had; a failed render
            // fails the flip again.
            Err(why) => {
                let here = publish_units(s, host, lock, rel, cwd, now)
                    .map_err(|e| format!("units NOT rendered: {why}; the in-process render failed too: {e}"))?;
                format!("; units child render failed ({why}); rendered here instead{here}")
            }
        },
        // No fleet global named (a settings built without one; the tick always names it): the render stays in this
        // process, as it did before the door, and its failure still fails the flip.
        None => publish_units(s, host, lock, rel, cwd, now)?,
    };
    let homes = s.hook_homes.as_deref().map(|global| converge_homes(host, lock, rel, global, &s.channel)).unwrap_or_default();
    state.last_flip_at = Some(a.at);
    state.build_generation.remove(&a.to);
    state.build_job = None;
    // A new release is live (or a breached one gone): the next watch starts its own pre-build and wake.
    state.prebuild = None;
    state.wake_at = None;
    if a.reverts_breached_release {
        state.tried.insert(a.from.clone());
        note_setback(state, now);
        end_breached_watch(state, &a.from, now);
    }
    // The replaced release left the front at the swap, a canary before this.
    arm_watch(s, state, a.watch.clone().filter(|_| s.watch.window_s > 0), a.at);
    save_state(&s.estate_root.join("follow-state.json"), state)?;
    let journal = match &a.phase {
        ActivationPhase::Committing { ready } => journal_flip(s, a, FlipStep::Served(ready), clock.now()),
        ActivationPhase::Prepared => String::new(),
    };
    save_json(&activation_path(s), &Option::<Activation>::None)?;
    let watch = armed_watch_note(&s.watch, state.watch.as_ref());
    // Last, the flip on record: it starts git in every guarded repository, and one it does not reach keeps a guard that works.
    let hooks = s.hook_homes.as_deref().map(|global| converge_hooks(host, lock, rel, global, &s.estate_root)).unwrap_or_default();
    Ok(format!("; skills: live -> {}, {skills_adopted} hub entr(ies) adopted from the prior front{culture_links}; {bins} hub bin entr(ies) moved onto live/{ENTRY_POINTS_DIR}{units}{homes}{hooks}{journal}{watch}", short(&a.to)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static N: AtomicU64 = AtomicU64::new(0);
    const OLD: &str = "a5b2282dc9b43d55e33c5414a68383cec52fb483";
    const LIVE: &str = "bb5c95f30510b3544f290fd310cca6af4a9ce7c4";
    const MISSING: &str = "1111111111111111111111111111111111111111";
    const TIP: &str = "3c2e5d5fb1d7dbf0ceec1008f901187da4bde7aa";
    const NEXT: &str = "14ed566588aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const SKILL: &str = "contrib/cultures/arc/skills/best-practices/SKILL.md";

    struct HoldHost {
        main: &'static str,
        /// origin/main's tip; None reads as the candidate itself.
        tip: Option<&'static str>,
    }

    impl Host for HoldHost {
        fn run(&mut self, argv: &[String], _cwd: &Path) -> (i32, String) {
            let has = |w: &str| argv.iter().any(|a| a == w);
            if has("fetch") {
                return (0, String::new());
            }
            if has("merge-base") && has("--is-ancestor") { return (0, String::new()); }
            if has("rev-parse") {
                return (0, format!("{}\n", self.tip.unwrap_or(self.main)));
            }
            if has("rev-list") && has("--topo-order") { return (0, self.tip.unwrap_or(self.main).into()); }
            if has("rev-list") && has("--reverse") {
                return (0, format!("{NEXT}\n{}\n", self.tip.unwrap_or(self.main)));
            }
            if has("rev-list") && has("--first-parent") {
                return (0, format!("{}\n", self.main));
            }
            if has("rev-list") {
                return (0, if argv.iter().any(|a| a.ends_with(&format!("..{}", self.tip.unwrap_or("")))) { "18\n" } else { "0\n" }.to_owned());
            }
            if has("log") {
                return (0, if has(NEXT) { "5600\n" } else { "1000\n" }.to_owned());
            }
            if has("hook-certify") {
                let deny = argv.last().is_some_and(|e| e.contains("find /"));
                return (0, if deny { "{\"hookSpecificOutput\":{\"permissionDecision\":\"deny\"}}".to_owned() } else { String::new() });
            }
            (1, format!("unexpected {argv:?}"))
        }
        fn sleep(&mut self, _secs: u64) {}
        front_process!(none);
    }

    fn test_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "release-follower-reconcile-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create test dir");
        dir
    }

    /// A release whose commands are fit for seats: an executable client, its sidecar, and the three entry points.
    fn ready_release(rel: &Path) {
        write_file(&rel.join(CLIENT_REL), "elf");
        std::fs::set_permissions(rel.join(CLIENT_REL), std::fs::Permissions::from_mode(0o755)).expect("chmod");
        write_file(&rel.join(CLIENT_SIDECAR), "{}");
        for fab in FAB_CLIENT_RELS {
            write_file(&rel.join(fab), "elf");
            std::fs::set_permissions(rel.join(fab), std::fs::Permissions::from_mode(0o755)).expect("chmod");
        }
        std::fs::create_dir_all(rel.join(ENTRY_POINTS_DIR)).expect("entry-points");
        for name in ["fleet", "lab", "fab"] {
            let _ = std::os::unix::fs::symlink("../bin/fleetc", rel.join(ENTRY_POINTS_DIR).join(name));
        }
    }

    #[test]
    fn a_hold_tick_never_reconciles_live_onto_a_release_unfit_for_seats() {
        let root = test_dir();
        let s = make_settings(&root, LIVE);
        ready_release(&s.estate_root.join("releases").join(OLD));
        ready_release(&s.estate_root.join("releases").join(LIVE));
        std::fs::set_permissions(s.estate_root.join("releases").join(LIVE).join(CLIENT_REL), std::fs::Permissions::from_mode(0o644)).expect("chmod");
        std::os::unix::fs::symlink(format!("releases/{OLD}"), s.estate_root.join(LIVE_LINK)).expect("live");
        let mut host = HoldHost { main: LIVE, tip: None };
        let said = run_tick(&s, &mut host, 6000).expect("a hold that says why live stayed");
        assert!(said.starts_with("hold:") && said.contains("live not reconciled") && said.contains("not an executable file"), "{said}");
        assert_eq!(std::fs::read_link(s.estate_root.join(LIVE_LINK)).expect("live"), PathBuf::from(format!("releases/{OLD}")));
        let _ = std::fs::remove_dir_all(&root);
    }

    fn write_file(path: &Path, body: &str) {
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir parent");
        std::fs::write(path, body).expect("write file");
    }

    struct ProofUnits(Vec<Vec<String>>);
    impl Host for ProofUnits {
        front_process!(none);
        fn sleep(&mut self, _: u64) {}
        fn run(&mut self, argv: &[String], _: &Path) -> (i32, String) {
            if argv[0] != "systemd-run" { return (3, "inactive".to_owned()); }
            self.0.push(argv.to_vec());
            (0, String::new())
        }
    }

    fn proof_estate(tag: &str) -> (PathBuf, ReleaseFollowerSettings, [String; 3]) {
        let root = std::env::temp_dir().join(format!("release-proof-{tag}-{}", std::process::id()));
        let mut s = make_settings(&root, &"a".repeat(40));
        (s.enabled, s.release_proof_per_day) = (true, 2);
        (root, s, ["a", "b", "c"].map(|x| x.repeat(40)))
    }

    fn proof_row(root: &Path, release: &str, at: u64, end: &str) {
        use std::io::Write;
        let row = serde_json::json!({"release": release, "at": at, "exit": i32::from(end != "pass"), "job": "job_1", "end": end});
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(root.join(crate::release_follow_proof::RECORD)).unwrap();
        writeln!(f, "{row}").unwrap();
    }

    /// One staging proof per promoted release and at most the day's number: 41 publish builds in a day came from proving
    /// every landed commit. A release the limit passes over is said once.
    #[test]
    fn a_release_is_proven_once_and_only_so_many_start_a_day() {
        use crate::release_follow_proof::{converge, Of, ReleaseProof, RECORD};
        let (root, s, [a, b, c]) = proof_estate("limit");
        let (mut host, mut state) = (ProofUnits(Vec::new()), ReleaseProof::default());
        let mut step = |live: &str, now: u64| converge(&s, &mut host, &mut state, &root, Of::Live(live), now, &mut |_| Ok(()));
        assert!(step(&a, 1_000).0.contains("started"));
        proof_row(&root, &a, 1_500, "pass");
        assert_eq!(step(&a, 2_000), (String::new(), None), "one run a release");
        assert!(step(&b, 3_000).0.contains("started"));
        proof_row(&root, &b, 3_500, "pass");
        assert!(step(&c, 4_000).0.contains("release_proof_per_day 2"), "the day's two are spent");
        assert_eq!(step(&c, 5_000), (String::new(), None), "passed over is said once");
        assert_eq!(std::fs::read_to_string(root.join(RECORD)).unwrap().matches("passed_over").count(), 1);
        assert!(step(&c, 1_000 + 86_400).0.contains("started"));
        assert_eq!(host.0.len(), 3);
        assert!(host.0[2].iter().any(|w| w.contains("launch.sh live")) && host.0[2].iter().any(|w| w.ends_with(&c)), "{:?}", host.0[2]);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A red that comes after the next switch is still its release's red.
    #[test]
    fn a_release_proof_red_after_the_next_switch_is_paged() {
        use crate::release_follow_proof::{converge, Of, ReleaseProof, RECORD};
        let (root, s, [a, b, _]) = proof_estate("late");
        let (mut host, mut state) = (ProofUnits(Vec::new()), ReleaseProof::default());
        let mut step = |live: &str, now: u64| converge(&s, &mut host, &mut state, &root, Of::Live(live), now, &mut |_| Ok(()));
        step(&a, 1_000);
        proof_row(&root, &a, 1_500, "red");
        std::fs::write(root.join(RECORD).with_extension("log"), "FAIL reach\nWHOSE a.rs: ada, 0123abc a change\n").unwrap();
        let page = step(&b, 2_000).1.expect("the red of a, with b live");
        assert!(page.0 == a && page.1.contains("went red") && page.1.contains("job_1"), "{page:?}");
        assert!(page.1.ends_with("; whose: a.rs: ada, 0123abc a change"), "{page:?}");
        assert!(step(&b, 3_000).0.contains("started"));
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A unit that died (12 h limit, reboot, stop) leaves no row: one retry, then one page that blames no release.
    #[test]
    fn a_release_proof_with_no_row_is_retried_once_then_paged() {
        use crate::release_follow_proof::{converge, Of, ReleaseProof};
        let (root, s, [a, ..]) = proof_estate("lost");
        let (mut host, mut state) = (ProofUnits(Vec::new()), ReleaseProof::default());
        let mut step = |live: &str, now: u64| converge(&s, &mut host, &mut state, &root, Of::Live(live), now, &mut |_| Ok(()));
        step(&a, 1_000);
        assert!(step(&a, 2_000).0.contains("once more"));
        let page = step(&a, 3_000).1.expect("no result, after the retry");
        assert!(page.1.contains("no result") && !page.1.contains("went red"), "{page:?}");
        assert_eq!(step(&a, 4_000), (String::new(), None));
        assert_eq!(host.0.len(), 2);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// The board reads "somebody was paged" from this row alone: it is written when the page arrives, never before.
    #[test]
    fn a_release_proof_page_that_arrives_is_recorded() {
        use crate::release_follow_proof::RECORD;
        struct Pager(Result<(), String>);
        impl Host for Pager {
            front_process!(none);
            fn sleep(&mut self, _: u64) {}
            fn run(&mut self, _: &[String], _: &Path) -> (i32, String) { (0, String::new()) }
            fn page_lag(&mut self, _: &str, _: &str, _: &str) -> Result<(), String> { self.0.clone() }
        }
        let (root, mut s, [a, ..]) = proof_estate("paged");
        s.page_seat = "lead".into();
        let mut state = FollowState::default();
        owe_page(&mut state, format!("release-proof:{a}"), "red".into(), 1);
        deliver_owed(&s, &mut Pager(Err("nobody".into())), &mut state);
        assert!(!s.estate_root.join(RECORD).exists(), "a page nobody got is no page");
        deliver_owed(&s, &mut Pager(Ok(())), &mut state);
        let row: serde_json::Value = serde_json::from_str(std::fs::read_to_string(s.estate_root.join(RECORD)).unwrap().trim()).unwrap();
        assert_eq!((row["release"].as_str(), row["end"].as_str()), (Some(a.as_str()), Some("paged")));
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A lost run with the day's starts spent is paged at once, never left to block the next release in silence.
    #[test]
    fn a_release_proof_lost_with_the_day_spent_is_paged_at_once() {
        use crate::release_follow_proof::{converge, Of, ReleaseProof};
        let (root, s, [a, b, c]) = proof_estate("spent");
        let (mut host, mut state) = (ProofUnits(Vec::new()), ReleaseProof::default());
        let mut step = |live: &str, now: u64| converge(&s, &mut host, &mut state, &root, Of::Live(live), now, &mut |_| Ok(()));
        step(&a, 1_000);
        proof_row(&root, &a, 1_500, "pass");
        assert!(step(&b, 2_000).0.contains("started"));
        let page = step(&c, 3_000).1.expect("b left no row and no start is left for a retry");
        assert!(page.0 == b && page.1.contains("no result"), "{page:?}");
        assert!(step(&c, 4_000).0.contains("passed over"));
        assert_eq!(host.0.len(), 2);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_release_proof_row_blames_the_release_only_on_its_own_verdict() {
        use crate::release_follow_proof::{start_argv, RECORD};
        let (root, s, [a, ..]) = proof_estate("row");
        let record = root.join(RECORD);
        let argv = start_argv(&s, &a, &record);
        let sh = &argv[argv.iter().position(|w| w == "--").unwrap() + 1..];
        for (body, end) in [
            ("echo 'fab: job job_0123456789abcdef01234567 ACCEPTED'; echo 'proof: release red'; exit 1", "red"),
            ("echo 'proof: release passed'", "pass"),
            ("echo 'proof: release passed'; exit 1", "none"),
            ("echo 'launch: refused'; exit 2", "none"),
        ] {
            write_file(&s.repo.join("go/staging/launch.sh"), body);
            std::process::Command::new(&sh[0]).args(&sh[1..]).current_dir(&s.repo).output().unwrap();
            let rows = std::fs::read_to_string(&record).unwrap();
            let row: serde_json::Value = serde_json::from_str(rows.lines().last().unwrap()).unwrap();
            assert_eq!(row["end"], end, "{body}: {row}");
            assert_eq!(row["job"] == "job_0123456789abcdef01234567", end == "red", "{row}");
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    fn make_settings(root: &Path, front_sha: &str) -> ReleaseFollowerSettings {
        let estate = root.join("estate/runtime");
        let units = root.join("units");
        let hub = root.join("skills-hub");
        let scratch = root.join("scratch");
        let repo = root.join("repo");
        for dir in [&estate, &units, &hub, &scratch, &repo] {
            std::fs::create_dir_all(dir).expect("mkdir");
        }
        write_file(
            &units.join("fleet-fleetd-current.service.d/30-front.conf"),
            &format!(
                "[Service]\nExecStart=\nExecStart=/usr/bin/env -u FLEET_RULES_DIR {}/releases/{front_sha}/bin/fleetd\n",
                estate.display()
            ),
        );
        ReleaseFollowerSettings {
            enabled: true,
            estate_root: estate,
            repo,
            front_unit: "fleet-fleetd-current.service".to_owned(),
            channel: CHANNEL_DEFAULT.to_owned(),
            unit_dir: units,
            route_unit_global: None,
            scratch,
            min_behind: 1,
            quiet_s: 1100,
            min_interval_s: 1800,
            flip_at_behind: 50,
            quiet_start: String::new(),
            quiet_end: String::new(),
            canary_s: 300,
            land_settings: root.join("land/fleet.json"),
            breakglass_ttl_s: 7200,
            client_root: root.join("clients"),
            hub_bin_dir: root.join("bin"),
            hub_bin_names: vec!["fleet".to_owned(), "lab".to_owned(), "fab".to_owned()],
            hook_sock: root.join("front.sock"),
            front_state_root: root.join("front-state"),
            watch: WatchSettings::off(),
            prebuild_during_watch: true,
            listed_reach_s: 1200,
            stop_reds: 5,
            stop_new_reds: 1,
            stop_reds_heads: 40,
            build_min_cores: BUILD_MIN_CORES_DEFAULT,
            build_strict: BUILD_STRICT_DEFAULT.to_owned(),
            build_priority: BUILD_PRIORITY_DEFAULT.to_owned(),
            build_avoid_hosts: String::new(),
            build_min_core_speed: BUILD_MIN_CORE_SPEED_DEFAULT,
            lag: LagPage::default(),
            hook_homes: None,
            page_seat: String::new(),
            project_room: String::new(),
            cost_cleanroom: false,
            hold_rehearsal_s: 0,
            outputs: OutputsSettings::off(),
            release_proof_per_day: 0,
            fab_home: None,
        }
    }

    /// The bound is the setting's, and a pass past it is killed while its parent still holds the lock it lent.
    #[test]
    fn the_seat_config_pass_is_killed_past_the_render_setting() {
        let root = test_dir();
        let (global, rel) = (root.join("_global"), root.join("release"));
        let lock = InheritedLock::try_exclusive(&root.join("follow.lock")).expect("lock");
        std::fs::create_dir_all(rel.join("bin")).expect("mkdir");
        // Written so that a sibling test's fork never holds the script open for writing when it is run.
        fleetd_infra::fs::replace_unsynced(&rel.join("bin/fleetd"), b"#!/bin/sh\necho half\nexec sleep 60\n", fleetd_infra::fs::ReplaceOptions { mode: 0o755 }).expect("script");
        struct Bounded<'a> { real: RealHost<'a>, asked: Vec<u64> }
        impl Host for Bounded<'_> {
            fn run(&mut self, argv: &[String], cwd: &Path) -> (i32, String) { self.real.run(argv, cwd) }
            fn run_fenced_within(&mut self, argv: &[String], cwd: &Path, lock: &InheritedLock, limit_s: u64) -> (i32, String) {
                self.asked.push(limit_s);
                self.real.run_fenced_within(argv, cwd, lock, limit_s.min(1))
            }
            fn sleep(&mut self, _secs: u64) {}
            front_process!(none);
        }
        let mut host = Bounded { real: RealHost { timeout_s: 600, lag_page: &|_, _, _| Ok(()) }, asked: Vec::new() };
        let said = converge_homes(&mut host, &lock, &rel, &global, CHANNEL_DEFAULT);
        assert!(said.starts_with("; seat config NOT converged: ") && said.contains("killed past its 1 s bound; said: half"), "{said}");
        assert_eq!(host.asked, vec![450], "the shipped render timeout");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The units door is bounded by the same render setting and names a killed or empty pass in the flip's line.
    #[test]
    fn the_units_pass_is_killed_past_the_render_setting() {
        let root = test_dir();
        let (global, rel) = (root.join("_global"), root.join("release"));
        let lock = InheritedLock::try_exclusive(&root.join("follow.lock")).expect("lock");
        std::fs::create_dir_all(rel.join("bin")).expect("mkdir");
        // Written so that a sibling test's fork never holds the script open for writing when it is run.
        fleetd_infra::fs::replace_unsynced(&rel.join("bin/fleetd"), b"#!/bin/sh\necho half\nexec sleep 60\n", fleetd_infra::fs::ReplaceOptions { mode: 0o755 }).expect("script");
        struct Bounded<'a> { real: RealHost<'a>, asked: Vec<u64> }
        impl Host for Bounded<'_> {
            fn run(&mut self, argv: &[String], cwd: &Path) -> (i32, String) { self.real.run(argv, cwd) }
            fn run_fenced_within(&mut self, argv: &[String], cwd: &Path, lock: &InheritedLock, limit_s: u64) -> (i32, String) {
                self.asked.push(limit_s);
                self.real.run_fenced_within(argv, cwd, lock, limit_s.min(1))
            }
            fn sleep(&mut self, _secs: u64) {}
            front_process!(none);
        }
        let mut host = Bounded { real: RealHost { timeout_s: 600, lag_page: &|_, _, _| Ok(()) }, asked: Vec::new() };
        let why = converge_units(&mut host, &lock, &rel, &global, CHANNEL_DEFAULT).expect_err("a killed child is a failure the flip line names");
        assert!(why.contains("killed past its 1 s bound; said: half"), "{why}");
        assert_eq!(host.asked, vec![450], "the shipped render timeout");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A rollback's put-back release can predate `flip-units` — every release before this one answers a usage
    /// error — so the child fails and the flip renders the units in this process instead: they name the release
    /// put back, the flip line still says the child failed and why, and the flip stands.
    #[test]
    fn a_put_back_release_without_the_verb_still_renders_the_units() {
        let root = test_dir();
        let mut s = make_settings(&root, LIVE);
        s.hook_homes = Some(root.join("_global"));
        // The release the rollback puts back: its binary knows `tick release follow` but not `flip-units`.
        let rel = s.estate_root.join("releases").join(OLD);
        std::fs::create_dir_all(&rel).expect("mkdir");
        let lock = InheritedLock::try_exclusive(&root.join("follow.lock")).expect("lock");
        struct PutBack;
        impl Host for PutBack {
            fn run(&mut self, _argv: &[String], _cwd: &Path) -> (i32, String) { (0, String::new()) }
            fn run_fenced(&mut self, _argv: &[String], _cwd: &Path, _lock: &InheritedLock) -> (i32, String) { (0, String::new()) }
            fn run_fenced_within(&mut self, argv: &[String], _cwd: &Path, _lock: &InheritedLock, _limit_s: u64) -> (i32, String) {
                if argv.iter().any(|a| a == "flip-units") {
                    (2, "usage: fleetd tick release follow flip-units --channel current --state-root DIR".to_owned())
                } else {
                    (0, String::new())
                }
            }
            fn sleep(&mut self, _secs: u64) {}
            front_process!(none);
        }
        let mut host = PutBack;
        let mut state = FollowState::default();
        let activation = Activation {
            from: LIVE.to_owned(), to: OLD.to_owned(), at: 1,
            prior_drop_in: Vec::new(), prior_drop_in_mode: 0o644, prior_image: String::new(),
            before: FrontIdentity { pid: 0, start_ticks: 0, boot_id: String::new(), restarts: 0 },
            reverts_breached_release: true, watch: None, row: None, phase: ActivationPhase::Prepared,
        };
        let said = complete_green(&s, &mut host, &lock, &mut state, &activation, &rel, &s.estate_root, 1, &TickClock::new(1)).expect("the flip stands");
        assert!(said.contains("units child render failed") && said.contains("exit 2"), "{said}");
        let unit = std::fs::read_to_string(s.unit_dir.join(format!("{}.service", unit_base(&s.channel)))).expect("the follower's unit");
        assert!(unit.contains(&format!("{}/bin/fleetd", rel.display())), "the units name the put-back release: {unit}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn hold_tick_reconciles_stale_live_symlink_after_hand_mint() {
        let root = test_dir();
        let s = make_settings(&root, LIVE);
        write_file(&s.estate_root.join("releases").join(OLD).join(SKILL), "old skill");
        write_file(&s.estate_root.join("releases").join(LIVE).join(SKILL), "hand-mint skill");
        ready_release(&s.estate_root.join("releases").join(LIVE));
        std::os::unix::fs::symlink(format!("releases/{OLD}"), s.estate_root.join(LIVE_LINK))
            .expect("seed stale live symlink");
        std::os::unix::fs::symlink(
            s.estate_root.join(LIVE_LINK).join("contrib/cultures/arc/skills/best-practices"),
            root.join("skills-hub/best-practices"),
        )
        .expect("seed hub link");

        let mut host = HoldHost { main: LIVE, tip: None };
        let said = run_tick(&s, &mut host, 6000).expect("hold tick");
        assert!(said.starts_with("hold:"), "{said}");
        assert_eq!(
            std::fs::read_link(s.estate_root.join(LIVE_LINK)).expect("live symlink"),
            PathBuf::from(format!("releases/{LIVE}")),
            "hold tick must reconcile drifted <estate>/live to match 30-front.conf"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("skills-hub/best-practices/SKILL.md")).expect("hub skill"),
            "hand-mint skill"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn hold_tick_keeps_existing_live_symlink_when_target_release_dir_is_absent() {
        let root = test_dir();
        let s = make_settings(&root, MISSING);
        write_file(&s.estate_root.join("releases").join(OLD).join(SKILL), "old skill");
        std::os::unix::fs::symlink(format!("releases/{OLD}"), s.estate_root.join(LIVE_LINK))
            .expect("seed existing live symlink");

        let mut host = HoldHost { main: MISSING, tip: None };
        let said = run_tick(&s, &mut host, 6000).expect("hold tick");
        assert!(said.starts_with("hold:"), "{said}");
        assert_eq!(
            std::fs::read_link(s.estate_root.join(LIVE_LINK)).expect("live symlink"),
            PathBuf::from(format!("releases/{OLD}")),
            "must not replace working <estate>/live with a dangling link when target release dir is absent"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
    #[test]
    fn a_quiet_window_hold_names_main_tip_and_when_the_next_commit_settles() {
        let root = test_dir();
        let s = make_settings(&root, LIVE);
        ready_release(&s.estate_root.join("releases").join(LIVE));
        let mut host = HoldHost { main: LIVE, tip: Some(TIP) };
        let said = run_tick(&s, &mut host, 6000).expect("hold tick");
        assert!(said.starts_with("hold: live bb5c95f30510 is the candidate (release bb5c95f30510 behind 0)"), "{said}");
        assert!(said.contains("main tip 3c2e5d5fb1d7 is 18 ahead of the candidate"), "{said}");
        assert!(said.contains("release.follow.quiet_s 1100") && said.contains("the next, 14ed566588aa, settles in 700 s"), "{said}");
        assert!(!said.contains("is main"), "{said}");
        let _ = std::fs::remove_dir_all(&root);
    }


    const P0: &str = "4e0c03e00e8e4f16c3e956109884a5fd2de98b61";
    const SETTLED: &str = "e5f6872e42d50acbb88ac19582e07c5aecdc5465";
    const NOW: u64 = 1_796_989_251;

    fn flipped_recently() -> FollowState {
        FollowState { last_flip_at: Some(NOW - 1527), ..FollowState::default() }
    }

    fn bare_settings() -> ReleaseFollowerSettings { make_settings(&std::env::temp_dir().join(format!("release-follower-decide-{}", std::process::id())), LIVE) }

    #[test]
    fn a_break_glass_intent_flips_inside_both_waits() {
        let s = bare_settings();
        let urgent = Urgency::BreakGlass { actor: "meta".to_owned() };
        match decide(LIVE, P0, 1, 0, NOW, &flipped_recently(), &s, Some(&urgent)) {
            Decision::Follow { sha, why } => { assert_eq!(sha, P0); assert!(why.starts_with("break glass by meta"), "{why}"); }
            held => panic!("break glass must not wait, got {held:?}"),
        }
        // A tried commit is never deployed twice, a cure or not.
        let tried = FollowState { tried: [P0.to_owned()].into(), ..flipped_recently() };
        assert!(matches!(decide(LIVE, P0, 91, 60, NOW, &tried, &s, Some(&urgent)), Decision::Hold(_)));
    }

    #[test]
    fn an_ordinary_range_still_holds_on_the_interval_and_the_quiet() {
        let s = bare_settings();
        match decide(LIVE, P0, 12, 5000, NOW, &flipped_recently(), &s, None) {
            Decision::Hold(why) => assert!(why.contains("under release.follow.min_interval_s 1800") && why.contains("flip_at_behind 50"), "{why}"),
            f => panic!("an ordinary range waits on the clock, got {f:?}"),
        }
        assert!(matches!(decide(LIVE, P0, 12, 60, NOW, &FollowState::default(), &s, None), Decision::Hold(w) if w.contains("quiet_s")));
        assert!(matches!(decide(LIVE, P0, 12, 5000, NOW, &FollowState::default(), &s, None), Decision::Follow { .. }));
        // A head that is built waits for no quiet, and still for the interval; another head is as young as it was.
        let built = |sha: &str, last_flip_at| FollowState { prebuild: Some(Prebuild { sha: sha.to_owned(), job: None, at: NOW, watched: LIVE.to_owned() }), last_flip_at, ..FollowState::default() };
        assert!(matches!(decide(LIVE, P0, 12, 60, NOW, &built(P0, None), &s, None), Decision::Follow { sha, .. } if sha == P0));
        assert!(matches!(decide(LIVE, P0, 12, 60, NOW, &built(P0, Some(NOW - 1527)), &s, None), Decision::Hold(w) if w.contains("min_interval_s")));
        assert!(matches!(decide(LIVE, P0, 12, 60, NOW, &built(SETTLED, None), &s, None), Decision::Hold(w) if w.contains("quiet_s")));
    }

    #[test]
    fn the_backlog_trigger_flips_at_flip_at_behind_and_keeps_the_quiet() {
        let s = bare_settings();
        assert!(matches!(decide(LIVE, P0, 50, 5000, NOW, &flipped_recently(), &s, None), Decision::Follow { why, .. } if why.contains("flip_at_behind 50")));
        assert!(matches!(decide(LIVE, P0, 49, 5000, NOW, &flipped_recently(), &s, None), Decision::Hold(_)));
        assert!(matches!(decide(LIVE, P0, 500, 60, NOW, &flipped_recently(), &s, None), Decision::Hold(w) if w.contains("quiet_s")));
        let off = ReleaseFollowerSettings { flip_at_behind: 0, ..bare_settings() };
        assert!(matches!(decide(LIVE, P0, 500, 5000, NOW, &flipped_recently(), &off, None), Decision::Hold(_)));
    }

    /// The unix second of a host-local wall time (in the zone time.localtime reads, as choose() reads it), so the
    /// quiet-window tests place `now` inside and outside the window on whatever zone the host runs.
    fn now_at_wall(hh: u32, mm: u32) -> u64 {
        let zone = fleetd_infra::time::Zone::local();
        let local = 20000 * 86400 + i64::from(hh) * 3600 + i64::from(mm) * 60;
        u64::try_from(zone.wall_to_utc(local)).expect("a 2024 wall time")
    }

    fn quiet_windowed() -> ReleaseFollowerSettings {
        ReleaseFollowerSettings { quiet_start: "03:00".to_owned(), quiet_end: "04:40".to_owned(), ..bare_settings() }
    }

    /// The project lead's ask: a pair of quiet hours choose() respects and break glass passes, off by default.
    /// Well past quiet_s and with no flip before, only the window can hold the ordinary follow.
    #[test]
    fn an_ordinary_flip_holds_inside_the_quiet_window() {
        let s = quiet_windowed();
        let now = now_at_wall(3, 30);
        match decide(LIVE, P0, 12, 5000, now, &FollowState::default(), &s, None) {
            Decision::Hold(why) => assert!(why.contains("release.follow.quiet_start"), "{why}"),
            f => panic!("inside the window no ordinary flip starts, got {f:?}"),
        }
        // At the start edge the window is open, at the end edge it has closed.
        assert!(matches!(decide(LIVE, P0, 12, 5000, now_at_wall(3, 0), &FollowState::default(), &s, None), Decision::Hold(_)));
        assert!(matches!(decide(LIVE, P0, 12, 5000, now_at_wall(4, 40), &FollowState::default(), &s, None), Decision::Follow { .. }));
        // The backlog trigger is ordinary pacing, not a cure: the window holds it too.
        assert!(matches!(decide(LIVE, P0, 500, 5000, now, &flipped_recently(), &s, None), Decision::Hold(_)));
    }

    #[test]
    fn a_cure_passes_the_quiet_window() {
        let s = quiet_windowed();
        let now = now_at_wall(3, 30);
        let glass = Urgency::BreakGlass { actor: "meta".to_owned() };
        match decide(LIVE, P0, 12, 5000, now, &FollowState::default(), &s, Some(&glass)) {
            Decision::Follow { sha, .. } => assert_eq!(sha, P0),
            held => panic!("break glass passes the window as it passes the waits, got {held:?}"),
        }
    }

    #[test]
    fn the_quiet_window_is_off_unset_or_outside_it() {
        let now = now_at_wall(3, 30);
        // Unset (the default): the choice is unchanged.
        assert!(matches!(decide(LIVE, P0, 12, 5000, now, &FollowState::default(), &bare_settings(), None), Decision::Follow { .. }));
        // Set, but the clock is outside it.
        assert!(matches!(decide(LIVE, P0, 12, 5000, now_at_wall(5, 0), &FollowState::default(), &quiet_windowed(), None), Decision::Follow { .. }));
        // Equal ends are no window.
        let equal = ReleaseFollowerSettings { quiet_start: "03:00".to_owned(), quiet_end: "03:00".to_owned(), ..bare_settings() };
        assert!(matches!(decide(LIVE, P0, 12, 5000, now, &FollowState::default(), &equal, None), Decision::Follow { .. }));
        // An unparseable end is no window, never midnight.
        let bad = ReleaseFollowerSettings { quiet_start: "3am".to_owned(), quiet_end: "04:40".to_owned(), ..bare_settings() };
        assert!(matches!(decide(LIVE, P0, 12, 5000, now, &FollowState::default(), &bad, None), Decision::Follow { .. }));
    }

    #[test]
    fn the_quiet_window_wraps_overnight() {
        let s = ReleaseFollowerSettings { quiet_start: "23:00".to_owned(), quiet_end: "02:00".to_owned(), ..bare_settings() };
        assert!(matches!(decide(LIVE, P0, 12, 5000, now_at_wall(23, 30), &FollowState::default(), &s, None), Decision::Hold(_)));
        assert!(matches!(decide(LIVE, P0, 12, 5000, now_at_wall(1, 0), &FollowState::default(), &s, None), Decision::Hold(_)));
        assert!(matches!(decide(LIVE, P0, 12, 5000, now_at_wall(2, 30), &FollowState::default(), &s, None), Decision::Follow { .. }));
        assert!(matches!(decide(LIVE, P0, 12, 5000, now_at_wall(22, 59), &FollowState::default(), &s, None), Decision::Follow { .. }));
    }

    /// A tick's git, answered: tip TIP, the quiet pick SETTLED, main's first-parent line live..tip = [TIP, P0, SETTLED],
    /// each commit's time, and a worktree add that is refused (it names the sha the tick chose to follow).
    struct RangeHost { added: Vec<String> }

    impl Host for RangeHost {
        fn run(&mut self, argv: &[String], _cwd: &Path) -> (i32, String) {
            let has = |w: &str| argv.iter().any(|a| a == w);
            if has("fetch") { return (0, String::new()); }
            if has("merge-base") && has("--is-ancestor") { return (0, String::new()); }
            if has("rev-parse") { return (0, format!("{TIP}\n")); }
            if has("worktree") && has("add") { self.added.push(argv.last().cloned().unwrap_or_default()); return (1, "refused in test".to_owned()); }
            if has("rev-list") && has("--topo-order") { return (0, TIP.into()); }
            if has("rev-list") && has("--count") { return (0, "91\n".to_owned()); }
            if has("rev-list") && has("-1") { return (0, format!("{SETTLED}\n")); }
            if has("rev-list") && has("--reverse") { return (0, format!("{P0}\n{TIP}\n")); }
            if has("rev-list") && has("--first-parent") { return (0, format!("{TIP}\n{P0}\n{SETTLED}\n")); }
            if has("log") {
                let t = if has(SETTLED) { NOW - 4000 } else if has(P0) { NOW - 600 } else { NOW - 60 };
                return (0, format!("{t}\n"));
            }
            (1, format!("unexpected {argv:?}"))
        }
        fn sleep(&mut self, _secs: u64) {}
        front_process!(none);
    }

    #[test]
    fn a_quiet_hold_cannot_resurrect_the_reverted_prebuild() {
        /// Main, whose tip reverts SETTLED.
        struct Reverted { range: RangeHost }
        impl Host for Reverted {
            fn run(&mut self, args: &[String], cwd: &Path) -> (i32, String) {
                if args.iter().any(|a| a.starts_with("--grep=")) { return (0, format!("revert: a land\n\nThis reverts commit {SETTLED}.\n")); }
                if args.last().is_some_and(|a| *a == format!("{LIVE}..{SETTLED}")) { return (0, format!("{SETTLED}\n")); }
                self.range.run(args, cwd)
            }
            fn sleep(&mut self, _: u64) {}
            front_process!(range);
        }
        let root = test_dir();
        let s = ReleaseFollowerSettings { quiet_s: 120, ..make_settings(&root, LIVE) };
        let prebuild = Prebuild { sha: SETTLED.into(), job: Some(JOB.into()), at: NOW - 90, watched: LIVE.into() };
        save_state(&s.estate_root.join("follow-state.json"), &FollowState { prebuild: Some(prebuild), ..FollowState::default() }).unwrap();
        let mut host = Reverted { range: RangeHost { added: vec![] } };
        // TIP reverted SETTLED 60s ago. SETTLED is still the quiet pick on both ticks.
        for now in [NOW, NOW + 30] {
            let result = run_tick(&s, &mut host, now);
            assert!(host.range.added.is_empty(), "a second tick revived the stale build: {:?} {result:?}", host.range.added);
            assert!(result.unwrap().contains("under release.follow.quiet_s"));
        }
        let _ = run_tick(&s, &mut host, NOW + 61);
        assert_eq!(host.range.added, [TIP]);
        let _ = std::fs::remove_dir_all(root);
    }

    /// TIP contains LIVE through its second parent, but its quiet first parent SETTLED (and a pre-build of that branch)
    /// lost 37 commits.
    #[test]
    fn side_branch_first_parent_never_replaces_live() {
        struct Side { range: RangeHost, tip_result: i32 }
        impl Host for Side {
            fn run(&mut self, args: &[String], cwd: &Path) -> (i32, String) {
                if args.iter().any(|s| s == "--is-ancestor") {
                    assert_eq!(args[args.len() - 2], LIVE);
                    let candidate = args.last().unwrap();
                    return (if candidate == TIP { self.tip_result } else { 1 }, String::new());
                }
                self.range.run(args, cwd)
            }
            fn sleep(&mut self, _: u64) {}
            front_process!(range);
        }
        for (prebuilt, tip_result) in [(false, 0), (true, 0), (true, 1), (false, 128)] {
            let root = test_dir();
            let s = ReleaseFollowerSettings { quiet_s: 120, ..make_settings(&root, LIVE) };
            let path = s.estate_root.join("follow-state.json");
            let prebuild = prebuilt.then(|| Prebuild { sha: P0.into(), job: None, at: NOW - 90, watched: LIVE.into() });
            save_state(&path, &FollowState { prebuild, ..FollowState::default() }).unwrap();
            let mut host = Side { range: RangeHost { added: vec![] }, tip_result };
            let said = run_tick(&s, &mut host, NOW);
            assert!(host.range.added.is_empty(), "no side-branch build or early tip: {:?} {said:?}", host.range.added);
            if tip_result == 0 {
                assert!(said.unwrap().contains("under release.follow.quiet_s"));
                let state = load_state(&path).unwrap();
                assert_eq!(state.last.unwrap()["main"], TIP);
                assert!(state.prebuild.is_none());
                let _ = run_tick(&s, &mut host, NOW + 121);
                assert_eq!(host.range.added, [TIP]);
            } else {
                assert!(said.is_err(), "a divergent or unreadable main cannot be deployed: {said:?}");
            }
            let _ = std::fs::remove_dir_all(root);
        }
    }

    fn tick_with(s: &ReleaseFollowerSettings) -> (Result<String, String>, Vec<String>, FollowState) {
        save_state(&s.estate_root.join("follow-state.json"), &flipped_recently()).expect("seed state");
        let mut host = RangeHost { added: Vec::new() };
        let said = run_tick(s, &mut host, NOW);
        let state = load_state(&s.estate_root.join("follow-state.json")).expect("state");
        (said, host.added, state)
    }

    /// The bound is on the command, not on its first process: a member it left behind held the pipes, and the tick kept
    /// follow.lock for as long as that member lived.
    #[test]
    fn a_command_is_bounded_even_when_a_member_it_left_holds_its_pipes() {
        let host = RealHost { timeout_s: 600, lag_page: &|_, _, _| Ok(()) };
        for (tail, code) in [("exec sleep 12", -2), ("exit 0", 0)] {
            let root = test_dir();
            let script = format!("echo half; (sleep 12; echo > outlived) & {tail}");
            let (got, text) = host.run_command(&argv(&["sh", "-c", &script]), &root, None, 2);
            assert!(!root.join("outlived").exists(), "{tail}: the call returned only after the member it left had ended");
            assert!(got == code && text.contains("half"), "{tail}: {got} {text}");
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    /// A command that ended normally can leave a member behind with follow.lock, with or without its pipes: no later tick got
    /// the lock while that member lived.
    #[test]
    fn a_member_a_fenced_command_left_does_not_keep_the_lock() {
        let host = RealHost { timeout_s: 600, lag_page: &|_, _, _| Ok(()) };
        for output in ["", ">/dev/null 2>&1"] {
            let root = test_dir();
            let path = root.join("follow.lock");
            let lock = InheritedLock::try_exclusive(&path).expect("the tick's lock");
            let (code, text) = host.run_command(&argv(&["sh", "-c", &format!("echo said; sleep 30 {output} & exit 0")]), &root, Some(&lock), 1);
            assert!(code == 0 && text.contains("said"), "{output:?}: {code} {text}");
            drop(lock);
            let next = fleetd_infra::fs::LockGuard::exclusive_until(&path, std::time::Instant::now() + std::time::Duration::from_secs(5), std::time::Duration::from_millis(5));
            assert!(next.is_ok(), "{output:?}: the next tick finds the lock taken");
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    /// The front and `live` on two releases, and live cannot move: a note on a hold line was all that said so.
    #[test]
    fn a_split_between_the_front_and_live_that_cannot_heal_pages_once() {
        struct Paged { inner: HoldHost, pages: Vec<(String, String)> }
        impl Host for Paged {
            fn run(&mut self, argv: &[String], cwd: &Path) -> (i32, String) { self.inner.run(argv, cwd) }
            fn sleep(&mut self, _secs: u64) {}
            fn page_lag(&mut self, _: &str, text: &str, key: &str) -> Result<(), String> { self.pages.push((key.to_owned(), text.to_owned())); Ok(()) }
            front_process!(none);
        }
        // A release directory that is gone, and one that is there but not fit for seats.
        for (front, present) in [(MISSING, false), (LIVE, true)] {
            let root = test_dir();
            let mut s = make_settings(&root, front);
            s.page_seat = "release-owner".to_owned();
            if present { write_file(&s.estate_root.join("releases").join(front).join(SKILL), "unfit"); }
            write_file(&s.estate_root.join("releases").join(OLD).join(SKILL), "old skill");
            std::os::unix::fs::symlink(format!("releases/{OLD}"), s.estate_root.join(LIVE_LINK)).expect("seed live");
            let mut host = Paged { inner: HoldHost { main: front, tip: None }, pages: vec![] };
            for now in [6000, 6300] { run_tick(&s, &mut host, now).expect("a hold"); }
            let split: Vec<_> = host.pages.iter().filter(|(key, _)| key.starts_with("release-split/")).collect();
            assert_eq!(split.len(), 1, "{:?}", host.pages);
            assert!(split[0].1.contains(short(front)) && split[0].1.contains(short(OLD)), "{split:?}");
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    /// Through the verb's ledger: an intent for a commit ahead of live deploys inside both waits, and its outcome row closes it.
    #[test]
    fn a_recorded_break_glass_intent_is_deployed_by_the_next_tick_and_closed() {
        let root = test_dir();
        let s = ReleaseFollowerSettings { flip_at_behind: 100, ..make_settings(&root, LIVE) };
        let req = crate::follow::BreakGlassRequest { sha: TIP.to_owned(), actor: "meta".to_owned(), reason: "crash cure".to_owned(), ttl_secs: None, now: false, proof: None };
        record_break_glass(&s, &req, NOW - 30).expect("intent");
        assert!(record_break_glass(&s, &crate::follow::BreakGlassRequest { actor: String::new(), ..req.clone() }, NOW).is_err());
        assert_eq!(open_intents(&s, NOW).expect("ledger").first().map(|i| i.sha.as_str()), Some(TIP));
        let (said, added, state) = tick_with(&s);
        assert_eq!(state.last_follow_decision.unwrap()["trigger"], serde_json::json!({
            "kind":"break_glass", "actor":"meta", "sha":TIP, "at":NOW - 30
        }));
        assert_eq!(added, vec![TIP.to_owned()], "{said:?}");
        assert!(said.expect_err("refused worktree").contains("break glass by meta"));
        assert_eq!(open_intents(&s, NOW).expect("ledger"), [], "the outcome row closes the intent");
        // An expired intent is owed to nobody.
        assert!(record_break_glass(&s, &crate::follow::BreakGlassRequest { ttl_secs: Some(2 * TICK_S - 1), ..req.clone() }, NOW).is_err(), "it could run out before a tick saw it");
        record_break_glass(&s, &crate::follow::BreakGlassRequest { ttl_secs: Some(2 * TICK_S), ..req }, NOW - 2 * TICK_S).expect("intent");
        assert_eq!(open_intents(&s, NOW).expect("ledger"), []);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A repeat of an ask whose commit went live meanwhile stays open until it runs out. It hides no ask that still waits,
    /// and live, which carries its commit, never goes back to it. Of two that wait, one flip serves both.
    #[test]
    fn a_stale_repeat_of_an_ask_hides_no_other_and_never_takes_live_back() {
        // A commit live already carries, live itself, and main's line ahead of live: [TIP, P0, SETTLED].
        let old = OLD;
        for (asks, flips_to) in [
            (vec![(SETTLED, 90), (LIVE, 30)], Some(SETTLED)),
            (vec![(old, 60), (LIVE, 30)], None),
            (vec![(TIP, 90), (SETTLED, 30)], Some(TIP)),
        ] {
            let root = test_dir();
            let s = ReleaseFollowerSettings { flip_at_behind: 100, ..make_settings(&root, LIVE) };
            for (sha, ago) in &asks {
                let req = crate::follow::BreakGlassRequest { sha: (*sha).to_owned(), actor: "meta".to_owned(), reason: "a cure".to_owned(), ttl_secs: None, now: false, proof: None };
                record_break_glass(&s, &req, NOW - ago).expect("intent");
            }
            let (said, added, _) = tick_with(&s);
            assert_eq!(added, flips_to.into_iter().collect::<Vec<_>>(), "{asks:?}: {said:?}");
            assert_eq!(said.is_ok_and(|l| l.starts_with("hold: ")), flips_to.is_none(), "{asks:?}");
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    /// A request nothing deployed in its time was dropped, and no row ever said so. The tick after it ran out answers it, once,
    /// and answers no request made since.
    /// danger: release: a cure somebody asked for by name is lost and nobody hears of it.
    #[test]
    fn a_request_that_ran_out_gets_its_outcome_row() {
        /// Live carries none of the commits asked for.
        struct Ahead(RangeHost);
        impl Host for Ahead {
            fn run(&mut self, argv: &[String], cwd: &Path) -> (i32, String) {
                if argv.iter().any(|a| a == "--is-ancestor") && argv.last().is_some_and(|a| a == LIVE) { return (1, String::new()); }
                self.0.run(argv, cwd)
            }
            fn sleep(&mut self, _: u64) {}
            front_process!(none);
        }
        let root = test_dir();
        let s = ReleaseFollowerSettings { flip_at_behind: 100, ..make_settings(&root, LIVE) };
        let ask = |sha: &str, at: u64| record_break_glass(&s, &crate::follow::BreakGlassRequest { sha: sha.to_owned(), actor: "meta".to_owned(), reason: "a cure".to_owned(), ttl_secs: Some(2 * TICK_S), now: false, proof: None }, at).expect("intent");
        let rows = || -> Vec<crate::follow::BreakGlassLedgerEntry> { std::fs::read_to_string(breakglass_ledger(&s)).expect("ledger").lines().map(|l| serde_json::from_str(l).expect("row")).collect() };
        let lost = ask(P0, NOW - 700);
        for _ in 0..2 {
            save_state(&s.estate_root.join("follow-state.json"), &flipped_recently()).expect("seed state");
            let said = run_tick(&s, &mut Ahead(RangeHost { added: Vec::new() }), NOW).expect("a hold");
            assert_eq!(rows().len(), 2, "one outcome, however many ticks: {said}");
        }
        let row = rows().pop().expect("outcome");
        assert_eq!((row.succeeded, row.sha.as_str(), row.ts), (Some(false), P0, lost.expires_at));
        assert!(row.detail.is_some_and(|d| d.starts_with(RAN_OUT)));
        ask(P0, NOW);
        assert_eq!(open_intents(&s, NOW).expect("ledger").len(), 1, "asked again, it waits again");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// One release is judged at a time: with the watch on live still open, an ordinary candidate past every wait holds.
    #[test]
    fn an_open_watch_holds_an_ordinary_follow() {
        let root = test_dir();
        let s = ReleaseFollowerSettings { watch: WatchSettings { window_s: 1200, unanswered_ticks: 2, ..WatchSettings::off() }, ..make_settings(&root, LIVE) };
        let watch = Watch { sha: LIVE.to_owned(), previous: OLD.to_owned(), armed_at: NOW - 100, pid: 7, restarts: 0, baseline: None, points: vec![], unanswered: 0, units: vec![], unit_floor: std::collections::BTreeMap::new(), unit_floor_known: true, unit_restarts: Default::default(), unit_points: std::collections::BTreeMap::new(), answer_mark: None, answer_mark_up: None, answer_mark_pid: 0, answer_streak: 0, health: Default::default(), over: None, board_since: None };
        save_state(&s.estate_root.join("follow-state.json"), &FollowState { watch: Some(watch), ..FollowState::default() }).expect("seed state");
        let mut host = RangeHost { added: Vec::new() };
        let said = run_tick(&s, &mut host, NOW).expect("a hold");
        assert!(said.starts_with("hold: the watch on bb5c95f30510 is open") && said.contains("held UNKNOWN"), "{said}");
        assert!(host.added.is_empty(), "{:?}", host.added);
        let state = load_state(&s.estate_root.join("follow-state.json")).expect("state");
        assert_eq!(state.watch.map(|w| w.sha), Some(LIVE.to_owned()), "an unread front keeps the watch armed");
        let _ = std::fs::remove_dir_all(&root);
    }

    fn watch_on(sha: &str, previous: &str, armed_at: u64) -> Watch {
        Watch { sha: sha.to_owned(), previous: previous.to_owned(), armed_at, pid: 7, restarts: 0, baseline: None, points: vec![], unanswered: 0, units: vec![], unit_floor: std::collections::BTreeMap::new(), unit_floor_known: true, unit_restarts: Default::default(), unit_points: std::collections::BTreeMap::new(), answer_mark: None, answer_mark_up: None, answer_mark_pid: 0, answer_streak: 0, health: Default::default(), over: None, board_since: None }
    }

    // danger: release: with every watch ended early by the next version, the public export never finds a release to take
    #[test]
    fn a_watch_runs_whole_when_none_did_for_whole_every_s() {
        let s = WatchSettings { window_s: 1500, whole_every_s: 21_600, ..WatchSettings::off() };
        let due = |ended: u64, outcome, armed: u64| {
            let ends = [release_follow_watch::WatchEnd { sha: OLD.to_owned(), armed_at: ended - 1500, ended_at: ended, outcome }];
            release_follow_watch::whole_due(&ends, &watch_on(LIVE, OLD, armed), &s, NOW).is_some()
        };
        assert!(!due(NOW - 3600, WatchOutcome::Passed, NOW - 700), "one ran whole an hour ago");
        assert!(due(NOW - 21_600, WatchOutcome::Passed, NOW - 700), "the last whole one is six hours old");
        assert!(due(NOW - 3600, WatchOutcome::Stood, NOW - 700), "one replaced early is no whole one");
        assert!(!due(NOW - 21_600, WatchOutcome::Passed, NOW - 1500), "the window is over");
    }

    /// The record of ended watches outlives the flips after them (the proofs pass reads it). A flip inside an open watch
    /// records that watch cut.
    #[test]
    fn a_passed_watch_outlives_the_next_flip_and_a_flip_inside_an_open_watch_cuts_it() {
        let mut state = FollowState { last_flip_at: Some(NOW - 2000), ..FollowState::default() };
        let w = watch_on(OLD, MISSING, NOW - 1900);
        release_follow_watch::record_end(&mut state.watch_ends, &w, NOW - 600, WatchOutcome::Passed);
        // An ordinary flip OLD -> LIVE: no watch was open, so nothing is cut, and OLD's pass stays recorded.
        state.last_flip_at = Some(NOW - 500);
        let off = bare_settings();
        arm_watch(&off, &mut state, Some(watch_on(LIVE, OLD, NOW - 400)), NOW - 400);
        assert_eq!(state.watch_ends.len(), 1, "{:?}", state.watch_ends);
        // A cure flips LIVE -> TIP inside LIVE's open watch: LIVE was never live for its whole window.
        state.last_flip_at = Some(NOW - 100);
        arm_watch(&off, &mut state, Some(watch_on(TIP, LIVE, NOW - 50)), NOW - 50);
        let ends: Vec<_> = state.watch_ends.iter().map(|e| (e.sha.as_str(), e.outcome)).collect();
        assert_eq!(ends, vec![(OLD, WatchOutcome::Passed), (LIVE, WatchOutcome::Cut)]);
        assert_eq!(state.watch.as_ref().map(|w| w.sha.as_str()), Some(TIP));
        // A recovery replaying that flip re-arms the same watch: nothing is cut.
        arm_watch(&off, &mut state, Some(watch_on(TIP, LIVE, NOW - 50)), NOW);
        assert_eq!(state.watch_ends.len(), 2, "{:?}", state.watch_ends);
        // The record is bounded.
        for i in 0..(release_follow_watch::WATCH_ENDS_KEPT as u64 + 5) {
            release_follow_watch::record_end(&mut state.watch_ends, &w, NOW + i, WatchOutcome::Cut);
        }
        assert_eq!(state.watch_ends.len(), release_follow_watch::WATCH_ENDS_KEPT);
        assert_eq!(state.watch_ends.last().map(|e| e.ended_at), Some(NOW + release_follow_watch::WATCH_ENDS_KEPT as u64 + 4));
    }

    /// The one-slot record before `watch_ends` is read as the live release's pass, and never written again; what a follower wrote
    /// of the landing engine's steps is passed over.
    #[test]
    fn a_legacy_passed_watch_reads_as_the_live_releases_pass() {
        let root = test_dir();
        let path = root.join("follow-state.json");
        write_file(&path, &serde_json::json!({"last_flip_at": NOW - 900, "passed_watch": [LIVE, NOW - 800], "named": [{"sha": LIVE, "of": LIVE, "until": NOW}]}).to_string());
        let state = load_state(&path).expect("state");
        assert_eq!(state.watch_ends.last().map(|e| (e.sha.as_str(), e.armed_at)), Some((LIVE, NOW - 800)));
        let written = serde_json::to_value(&state).expect("json");
        assert!(written.get("passed_watch").is_none() && written["watch_ends"][0]["outcome"] == "passed", "{written}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The watch's pre-build, through the tick: tip TIP, the quiet pick `settled` (it moves between ticks), every range 91
    /// commits, every commit old enough, the front's pid 7 with `restarts` restarts, a keyed fab submit answered with JOB under
    /// the key it was asked (fab's replay: one key, one job), that job SUCCEEDED, and no artifact tree (the follow ends there).
    /// A worktree add makes the candidate's go/client unless `refuse_worktree`. `undone`: the commit main has reverted since,
    /// itself the head of every range that ends on it.
    struct PrebuildHost { tip: &'static str, settled: &'static str, job: &'static str, undone: Option<&'static str>, restarts: u64, refuse_worktree: bool, calls: Vec<Vec<String>> }

    const JOB: &str = "job_0123456789abcdef01234567";
    const JOB2: &str = "job_fedcba9876543210fedcba98";

    impl PrebuildHost {
        fn new(settled: &'static str) -> Self { Self { tip: settled, settled, job: JOB, undone: None, restarts: 0, refuse_worktree: false, calls: Vec::new() } }
        fn submits(&self) -> Vec<String> {
            self.calls.iter().filter(|a| a.first().is_some_and(|w| w == "fab") && a.get(1).is_some_and(|w| w == "test"))
                .map(|a| a.windows(2).find(|w| w[0] == "--key").map(|w| w[1].clone()).unwrap_or_default())
                .filter(|key| !key.starts_with("presses-")).collect()
        }
        fn added(&self) -> Vec<String> {
            self.calls.iter().filter(|a| a.iter().any(|w| w == "worktree") && a.iter().any(|w| w == "add")).filter_map(|a| a.last().cloned()).collect()
        }
        fn cancelled(&self) -> Vec<String> {
            self.calls.iter().filter(|a| a.len() > 3 && a[0] == "fab" && a[1] == "job" && a[2] == "cancel").map(|a| a[3].clone()).collect()
        }
        fn swapped_or_waited(&self) -> bool {
            self.calls.iter().any(|a| a.iter().any(|w| w == "scripts/front-swap" || w == "scripts/stage-fleetd")
                || (a.first().is_some_and(|w| w == "fab") && a.get(2).is_some_and(|w| w == "wait")))
        }
    }

    impl Host for PrebuildHost {
        fn run(&mut self, argv: &[String], _cwd: &Path) -> (i32, String) {
            self.calls.push(argv.to_vec());
            let has = |w: &str| argv.iter().any(|a| a == w);
            if has("systemctl") {
                if has("MainPID") { return (0, "7\n".to_owned()); }
                if has("NRestarts") { return (0, format!("{}\n", self.restarts)); }
                return (1, "unread in test".to_owned());
            }
            if argv.first().is_some_and(|w| w == "fab") {
                if has("test") {
                    let key = argv.windows(2).find(|w| w[0] == "--key").map(|w| w[1].clone()).unwrap_or_default();
                    return (0, format!("{}\n", serde_json::json!({"job": self.job, "project": "release", "key": key,
                        "receipt": {"outcome": "ACCEPTED", "receipt_id": "rcpt", "commit_seq": 3, "job_id": self.job}})));
                }
                if has("get") { return (0, format!("{}\n", serde_json::json!({"job_id": self.job, "project_id": "release", "terminal": true, "state": "SUCCEEDED"}))); }
                return (1, "no artifact tree in test".to_owned());
            }
            if argv.iter().any(|a| a.starts_with("FAB_ARTIFACT_DIR")) { return (1, "no artifact tree in test".to_owned()); }
            if has("fetch") { return (0, String::new()); }
            if has("merge-base") && has("--is-ancestor") { return (0, String::new()); }
            if has("--git-common-dir") { return (0, format!("{}/.git\n", argv[4])); }
            if has("rev-parse") { return (0, format!("{}\n", self.tip)); }
            if has("worktree") && has("remove") {
                // As git does: a checkout left behind would be taken for the next tick's own.
                let _ = std::fs::remove_dir_all(argv.last().expect("a path"));
                return (0, String::new());
            }
            if has("worktree") && has("add") {
                if self.refuse_worktree { return (1, "refused in test".to_owned()); }
                let wt = PathBuf::from(&argv[argv.len() - 2]);
                write_file(&wt.join("go/client/go.mod"), "module client\n");
                return (0, String::new());
            }
            if let Some(undone) = self.undone {
                if argv.iter().any(|a| a.starts_with("--grep=")) { return (0, format!("Revert \"a land\"\n\nThis reverts commit {}.\n", &undone[..10])); }
                if has("rev-list") && !has("--count") && argv.last().is_some_and(|a| a.ends_with(&format!("..{undone}"))) { return (0, format!("{undone}\n")); }
            }
            if has("rev-list") && has("--topo-order") { return (0, self.tip.into()); }
            if has("rev-list") && has("--count") { return (0, "91\n".to_owned()); }
            if has("rev-list") && has("-1") { return (0, format!("{}\n", self.settled)); }
            if has("rev-list") && has("--reverse") { return (0, format!("{TIP}\n")); }
            if has("log") { return (0, format!("{}\n", NOW - 4000)); }
            (1, format!("unexpected {argv:?}"))
        }
        fn sleep(&mut self, _secs: u64) {}
        front_process!(none);
    }

    /// An open watch on live (armed 100 s ago, window 1200 s, ops.stats unjudged), its flip 400 s ago: inside min_interval_s.
    fn watched(root: &Path) -> ReleaseFollowerSettings {
        let s = ReleaseFollowerSettings { min_interval_s: 900, flip_at_behind: 0, watch: WatchSettings { window_s: 1200, revert: true, unanswered_ticks: 0, ..WatchSettings::off() }, ..make_settings(root, LIVE) };
        let watch = Watch { sha: LIVE.to_owned(), previous: OLD.to_owned(), armed_at: NOW - 100, pid: 7, restarts: 0, baseline: None, points: vec![], unanswered: 0, units: vec![], unit_floor: std::collections::BTreeMap::new(), unit_floor_known: true, unit_restarts: Default::default(), unit_points: std::collections::BTreeMap::new(), answer_mark: None, answer_mark_up: None, answer_mark_pid: 0, answer_streak: 0, health: Default::default(), over: None, board_since: None };
        // The steady state: the flip that armed the watch started its tick 400 s ago (a pre-built flip is its stage and
        // canary), so min_interval_s 900 still runs when the watch's first ticks come.
        save_state(&s.estate_root.join("follow-state.json"), &FollowState { watch: Some(watch), last_flip_at: Some(NOW - 400), ..FollowState::default() }).expect("seed state");
        s
    }

    /// A version's console_presses runs beside its build; a red one is one line to fleet-demotb-claude, once, and nothing waits.
    #[test]
    fn a_dead_button_is_told_once_and_holds_nothing() {
        struct Presses { inner: PrebuildHost, ended: bool, submits: usize, lines: Vec<(String, String)> }
        impl Host for Presses {
            fn run(&mut self, argv: &[String], cwd: &Path) -> (i32, String) {
                if argv.iter().any(|a| a.starts_with("presses-")) {
                    self.submits += 1;
                    let key = format!("presses-{SETTLED}");
                    return (0, serde_json::json!({"job": JOB2, "project": "release", "key": key,
                        "receipt": {"outcome": "ACCEPTED", "receipt_id": "r", "commit_seq": 1, "job_id": JOB2}}).to_string());
                }
                if argv.iter().any(|a| a == JOB2) && argv[2] == "log" {
                    return (0, "PRESS idle | Relaunch | done: ok | process | as said: yes\nPRESS resting | Resume | done: Resumed | nothing changed | as said: NO\n".to_owned());
                }
                if argv.iter().any(|a| a == JOB2) {
                    let state = if self.ended { "FAILED" } else { "RUNNING" };
                    return (0, serde_json::json!({"job_id": JOB2, "project_id": "release", "terminal": self.ended, "state": state}).to_string());
                }
                self.inner.run(argv, cwd)
            }
            fn page_lag(&mut self, seat: &str, text: &str, _: &str) -> Result<(), String> { self.lines.push((seat.to_owned(), text.to_owned())); Ok(()) }
            fn sleep(&mut self, _: u64) {}
            front_process!(none);
        }
        let root = test_dir();
        let s = watched(&root);
        let mut host = Presses { inner: PrebuildHost::new(SETTLED), ended: false, submits: 0, lines: Vec::new() };
        let said = run_tick(&s, &mut host, NOW).expect("a hold");
        assert!(said.contains("pre-building"), "{said}");
        assert_eq!((host.submits, host.lines.len(), host.inner.submits().len()), (1, 0, 1), "started beside the build, nothing waited on");
        assert!(!host.inner.swapped_or_waited());
        host.ended = true;
        for at in [NOW + 300, NOW + 600] { run_tick(&s, &mut host, at).expect("a hold"); }
        let told: Vec<_> = host.lines.iter().filter(|(_, text)| text.contains("console button")).collect();
        assert_eq!((host.submits, told.len()), (1, 1), "{:?}", host.lines);
        let (seat, text) = told[0];
        println!("LINE to {seat}: {text}");
        assert!(seat == "fleet-demotb-claude" && text.contains("PRESS resting | Resume |") && text.contains(short(SETTLED)), "{text}");
        assert!(status(&s, NOW).unwrap()["presses"][SETTLED]["said"].as_str().is_some_and(|w| w.starts_with("red: PRESS resting")));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// What took a release back is on disk before live moves: the units that breached, and none when only the front did.
    /// fabd-node reads it to leave fabd on a release taken back for another fault than fabd's.
    #[test]
    fn a_release_taken_back_says_which_units_were_at_fault() {
        use release_follow_watch::UnitReading;
        for (front, fabd, want) in [(true, false, vec![]), (true, true, vec!["fleet-fabd.service".to_owned()]), (false, true, vec!["fleet-fabd.service".to_owned()])] {
            let root = test_dir();
            let mut s = watched(&root);
            s.watch.unit_crashes = 1;
            let mut host = PrebuildHost::new(SETTLED);
            host.refuse_worktree = true;
            let lock = InheritedLock::try_exclusive(&root.join("follow.lock")).expect("lock");
            let mut watch = watch_on(LIVE, OLD, NOW - 100);
            watch.units = vec!["fleet-other.service".to_owned(), "fleet-fabd.service".to_owned()];
            let mut state = FollowState { watch: Some(watch), ..FollowState::default() };
            let unit = |restarts| Some(UnitReading { cpu_s: 1.0, up_s: 50, restarts: Some(restarts), release: Some(LIVE.to_owned()) });
            let units = std::collections::BTreeMap::from([("fleet-other.service".to_owned(), unit(0)), ("fleet-fabd.service".to_owned(), unit(u64::from(fabd)))]);
            let read = Sample { pid: 7, restarts: u64::from(front), ..Sample::default() };
            let (_, ended) = watch_tick(&s, &mut host, &lock, &mut state, LIVE, Some(Ok(read)), Some(&units), &TickClock::new(NOW));
            assert!(ended.is_some(), "front {front} fabd {fabd}: the watch breaches");
            let on_disk = load_state(&s.estate_root.join("follow-state.json")).expect("the state written before the flip");
            for back in [state.taken_back, on_disk.taken_back] {
                assert_eq!(back, Some(TakenBack { sha: LIVE.to_owned(), relief: OLD.to_owned(), units: want.clone(), at: NOW }), "front {front} fabd {fabd}");
            }
            assert!(on_disk.watch.is_some_and(|w| w.sha == LIVE), "a tick that dies in the flip judges again");
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    /// Release lag from serialized waits: the follow held for the whole watch and only then started its 610-1057 s
    /// build, so flips sat ~35-40 min apart. With the watch open and a candidate past every wait, the tick submits that
    /// candidate's release build and moves nothing; when the watch passes and the tip is unchanged, the follow replays
    /// the submitted job (one key, no wait) rather than starting a second build.
    #[test]
    fn an_open_watch_prebuilds_its_held_candidate_and_the_flip_after_it_replays_that_build() {
        let root = test_dir();
        let s = ReleaseFollowerSettings { build_min_cores: 12, ..watched(&root) };
        let mut host = PrebuildHost::new(SETTLED);
        let said = run_tick(&s, &mut host, NOW).expect("a hold");
        assert!(said.starts_with("hold: last flip 400 s ago"), "{said}");
        let built = host.submits();
        assert_eq!(built.len(), 1, "the held candidate's build is submitted during the watch: {said}");
        assert!(host.calls.iter().any(|a| a.windows(2).any(|w| w == ["--cores", "12:64"])));
        assert!(built[0].starts_with(&format!("current-follow-{SETTLED}-")), "{built:?}");
        assert!(host.added().is_empty() && !host.swapped_or_waited(), "nothing staged, swapped or waited on while the watch is open: {:?}", host.calls);

        // Another tick inside the watch: the same candidate, no second submit, while main is unchanged.
        let mut host = PrebuildHost::new(SETTLED);
        let said = run_tick(&s, &mut host, NOW + 600).expect("a hold");
        assert!(said.starts_with("hold: the watch on bb5c95f30510 is open") && said.contains("pre-built meanwhile"), "{said}");
        assert!(host.submits().is_empty(), "one pre-build per watch: {:?}", host.submits());

        // The watch passes: the tick flips the pre-built candidate, still the tip, and its build replays the key.
        let mut host = PrebuildHost::new(SETTLED);
        let said = run_tick(&s, &mut host, NOW + 1200);
        assert_eq!(host.added(), vec![SETTLED.to_owned()], "{said:?}");
        let pick = &status(&s, NOW).unwrap()["last_follow_decision"];
        assert_eq!(pick["trigger"]["kind"], "ordinary");
        assert_eq!(pick["prebuild_selected"], true);
        assert_eq!(pick["candidate"], SETTLED);
        assert_eq!(pick["settled"], SETTLED);
        assert_eq!(host.submits(), built, "the flip replays the pre-build's key: fab answers with the same job, no second build");
        assert!(!host.calls.iter().any(|a| a.first().is_some_and(|w| w == "fab") && a.iter().any(|w| w == "wait")), "a finished pre-build is never waited on");
        let said = said.expect_err("the test host publishes no artifact tree");
        assert!(said.contains("pre-built during the watch on bb5c95f30510"), "{said}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_reverted_prebuild_never_goes_ahead_of_the_tip_even_when_still_an_ancestor() {
        // Both ancestry checks succeed, as on 8ab30e0084..7ba1bc6e51. Also cover a quiet pick that has not
        // caught up to the revert yet. The tip still passes through the ordinary quiet and ancestry guards:
        // (1) if the revert arrives after the watch (so prebuild is still SETTLED), SETTLED is skipped and TIP deploys;
        // (2) if the revert lands during the watch, SETTLED's build is cancelled and TIP's takes its place.
        for settled in [SETTLED, TIP] {
            let root = test_dir();
            let s = watched(&root);
            let mut initial = PrebuildHost::new(SETTLED);
            run_tick(&s, &mut initial, NOW).unwrap();
            assert_eq!(initial.submits().len(), 1);
            // Case 1: revert lands right as the watch closes; the pre-built SETTLED must be skipped for TIP.
            let mut late = PrebuildHost { tip: TIP, undone: Some(SETTLED), ..PrebuildHost::new(settled) };
            run_tick(&s, &mut late, NOW + 1200).expect_err("fixture publishes no artifacts");
            assert_eq!(late.added(), [TIP]);
            let pick = &status(&s, NOW).unwrap()["last_follow_decision"];
            assert_eq!(pick["prebuild_selected"], false);
            assert_eq!(pick["prebuild"]["sha"], SETTLED);
            assert_eq!(pick["candidate"], TIP);
            let _ = std::fs::remove_dir_all(root);

            // Case 2: the revert lands during the open watch; TIP is pre-built instead (SETTLED never deploys).
            let root = test_dir();
            let s = watched(&root);
            let mut initial = PrebuildHost::new(SETTLED);
            run_tick(&s, &mut initial, NOW).unwrap();
            let mut host = PrebuildHost { tip: TIP, undone: Some(SETTLED), ..PrebuildHost::new(settled) };
            run_tick(&s, &mut host, NOW + 600).unwrap();
            assert_eq!(host.cancelled(), [JOB]);
            assert_eq!(host.submits().len(), 1);
            assert!(host.submits()[0].starts_with(&format!("current-follow-{TIP}-")));
            assert!(host.added().is_empty());
            run_tick(&s, &mut host, NOW + 1200).expect_err("fixture publishes no artifacts");
            assert_eq!(host.added(), [TIP]);
            let pick = &status(&s, NOW).unwrap()["last_follow_decision"];
            assert_eq!(pick["prebuild_selected"], true);
            assert_eq!(pick["prebuild"]["sha"], TIP);
            assert_eq!(pick["candidate"], TIP);
            let _ = std::fs::remove_dir_all(root);
        }
    }

    /// A breach drops the pre-build: after the revert, the next ordinary follow takes main's quiet pick, not the commit the
    /// watch was building.
    #[test]
    fn a_breach_drops_the_prebuilt_candidate() {
        let root = test_dir();
        let s = watched(&root);
        let mut host = PrebuildHost::new(SETTLED);
        run_tick(&s, &mut host, NOW).expect("a hold");
        assert_eq!(host.submits().len(), 1);

        let mut host = PrebuildHost { restarts: 1, refuse_worktree: true, ..PrebuildHost::new(P0) };
        let said = run_tick(&s, &mut host, NOW + 300);
        assert!(said.as_ref().is_err_and(|l| l.contains("the front crashed")), "{said:?}");
        assert_eq!(host.added(), vec![OLD.to_owned()], "the breach flips back to the previous release: {said:?}");

        let mut host = PrebuildHost { refuse_worktree: true, ..PrebuildHost::new(P0) };
        let said = run_tick(&s, &mut host, NOW + 600);
        assert_eq!(host.added(), vec![P0.to_owned()], "the dropped pre-build is no longer the candidate: {said:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    struct RealGit;
    impl Host for RealGit {
        fn run(&mut self, argv: &[String], cwd: &Path) -> (i32, String) {
            let out = std::process::Command::new(&argv[0]).args(&argv[1..]).current_dir(cwd).output().expect("git runs");
            (out.status.code().unwrap_or(-1), String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr))
        }
        fn sleep(&mut self, _: u64) {}
        front_process!(none);
    }

    /// danger: release: a commit known to be bad goes to everybody, or nothing goes at all.
    #[test]
    fn one_bad_commit_holds_back_only_the_versions_that_carry_it() {
        use release_follow_rows::{drop_row, record, refuses, settle, standing, Ask};
        let root = test_dir();
        let repo = root.join("main");
        std::fs::create_dir_all(&repo).unwrap();
        let git_ = |words: &[&str]| git(&mut RealGit, &repo, words).unwrap();
        git_(&["init", "-q", "."]);
        let commit = |message: &str| { git_(&["-c", "user.name=t", "-c", "user.email=t@example.invalid", "commit", "-q", "--allow-empty", "-m", message]); git_(&["rev-parse", "HEAD"]) };
        let [live, good, bad, later, cure, last] = ["live", "good", "bad", "later", "the cure of bad", "last"].map(commit);
        let main_at = |sha: &str| git_(&["update-ref", "refs/remotes/origin/main", sha]);
        main_at(&last);
        let mut s = make_settings(&root, &live);
        (s.repo, s.stop_reds, s.stop_new_reds) = (repo.clone(), 0, 0);
        s.hook_homes = Some(root.join("_global"));
        write_file(&root.join("_global/settings.json"), "{\"release.watch\": \"none\"}");
        std::fs::create_dir_all(&s.estate_root).unwrap();
        let (mut host, mut state) = (RealGit, FollowState::default());
        let pick = |host: &mut RealGit, state: &FollowState, sha: &str| older_head(&s, host, state, &live, sha, &last);
        assert_eq!(pick(&mut host, &state, &last), None, "no row, no change");

        // The cure is not known yet: the newest commit before the bad one goes, whichever head is asked.
        let ask = |bad: Option<&str>, cure: Option<&str>| record(&s, &mut RealGit, &Ask { bad: bad.map(|b| &b[..12]), cure, actor: "a-seat", reason: "it refuses wildcards", ttl_s: Some(3600) }, NOW);
        let said = ask(Some(&bad), None).expect("recorded");
        assert!(said.contains("without a cure") && said.contains(&format!("{}, 4 behind its tip", short(&good))), "{said}");
        for head in [&bad, &later, &last] {
            let (why, older) = pick(&mut host, &state, head).expect("kept back");
            assert!(why.contains("a-seat") && why.contains("it refuses wildcards"), "{why}");
            assert_eq!(older.as_deref(), Some(good.as_str()));
        }
        // An ask by name obeys, and is told the row and what goes.
        let named = taken_since(&s, &mut host, &live, &later, &last).unwrap().expect("refused");
        assert!(named.contains("a-seat") && named.contains(&format!("{} is the newest that fits", short(&good))), "{named}");
        // Its cure is named: a head with both goes, one between them does not.
        ask(Some(&bad), Some(&cure)).expect("the same row, with its cure");
        assert_eq!(standing(&s).unwrap().len(), 1);
        assert_eq!((pick(&mut host, &state, &last), pick(&mut host, &state, &cure)), (None, None));
        assert_eq!(pick(&mut host, &state, &later).and_then(|(_, c)| c).as_deref(), Some(good.as_str()));
        // Live without the bad commit is not past the row; live with the cure is.
        assert_eq!(settle(&s, &mut host, &mut state, &good, NOW), "");
        assert!(settle(&s, &mut host, &mut state, &last, NOW).contains("live is past it") && standing(&s).unwrap().is_empty());

        // "needs": nothing goes before it.
        ask(None, Some(&cure)).expect("recorded");
        assert_eq!((pick(&mut host, &state, &later).map(|(_, c)| c), pick(&mut host, &state, &cure)), (Some(None), None));
        assert!(drop_row(&s, &cure[..12], "a-seat", "not needed", NOW).is_ok() && standing(&s).unwrap().is_empty());

        // Main takes the bad one out: the undo is the cure, with nobody to name it.
        ask(Some(&bad), None).expect("recorded");
        let undo = commit(&format!("Revert \"bad\"\n\nThis reverts commit {bad}.\n"));
        main_at(&undo);
        let rows = standing(&s);
        assert!(refuses(&rows, &mut host, &repo, &last).is_some() && refuses(&rows, &mut host, &repo, &undo).is_none());
        // An undo that was undone took nothing out, by git's words, and where a merge had landed it: the bad one is back.
        let again = commit(&format!("Revert \"Revert bad\"\n\nThis reverts commit {undo}.\n"));
        assert!(refuses(&rows, &mut host, &repo, &again).is_some(), "undone in a line");
        git_(&["reset", "-q", "--hard", &last]);
        git_(&["checkout", "-q", "-b", "side"]);
        commit(&format!("Revert \"bad\"\n\nThis reverts commit {bad}.\n"));
        git_(&["checkout", "-q", "-"]);
        git_(&["-c", "user.name=t", "-c", "user.email=t@example.invalid", "merge", "-q", "--no-ff", "-m", "land the undo", "side"]);
        let landed = git_(&["rev-parse", "HEAD"]);
        assert!(refuses(&rows, &mut host, &repo, &landed).is_none(), "the merge brought the undo");
        let back = commit(&format!("Revert \"land the undo\"\n\nThis reverts commit {landed}, reversing changes made to {last}.\n"));
        assert!(refuses(&rows, &mut host, &repo, &back).is_some(), "the merge that brought the undo is undone");
        assert_eq!(reverted_since(&mut host, &repo, &live, &last, &back).unwrap(), None, "main carries the bad one again: nothing was taken back");
        git_(&["reset", "-q", "--hard", &last]);
        let gone = commit(&format!("Revert \"the cure of bad\"\n\nThis reverts commit {cure}.\n"));
        ask(Some(&bad), Some(&cure)).expect("recorded");
        let rows = standing(&s);
        assert!(refuses(&rows, &mut host, &repo, &last).is_none() && refuses(&rows, &mut host, &repo, &gone).is_some());
        // A cure that is named later goes into the row that waits for one, also by a commit that the bad landing brought.
        let named = |bad: &str| release_follow_rows::name_cure(&s, &mut RealGit, bad, &cure, "a-reader", NOW).unwrap();
        assert_eq!(named(&bad), None, "no row waits");
        git_(&["reset", "-q", "--hard", &good]);
        git_(&["checkout", "-q", "-b", "lane"]);
        let part = commit("a part of a lane");
        git_(&["checkout", "-q", "-"]);
        git_(&["-c", "user.name=t", "-c", "user.email=t@example.invalid", "merge", "-q", "--no-ff", "-m", "land lane/x\n\nLand-Record: {}", "lane"]);
        let brought = git_(&["rev-parse", "HEAD"]);
        ask(Some(&brought), None).expect("recorded");
        assert!(named(&later).is_none() && named(&part).is_some_and(|row| row.contains(&format!("{} without {}", short(&brought), short(&cure)))));
        drop_row(&s, &brought[..12], "a-seat", "done", NOW).unwrap();
        // At its end the row lapses and says so, once.
        // A row whose end let go in the pass that said so gave its asker no time: he hears of it a quarter of its life ahead.
        let mut look = |now: u64| {
            let said = settle(&s, &mut host, &mut state, &live, now);
            (said, state.owed_pages.values().filter(|p| p.body.contains("asked by a-seat")).count(), refuses(&standing(&s), &mut host, &repo, &later).is_some())
        };
        assert_eq!(look(NOW + 2600), (String::new(), 0, true));
        for (at, told) in [(2701, 1), (3000, 1), (3601, 2)] { let (said, pages, held) = look(NOW + at); assert!(pages == told && held, "{at}: {said}"); }
        let (said, pages, held) = look(NOW + 3901);
        assert!(said.contains("its time is over") && pages == 2 && !held, "{said}");
        assert_eq!(look(NOW + 4200).0, "");
        // A row that does not read holds everything back, for it may be about any commit, and the land lead hears of it once.
        let bad_row = s.estate_root.join("not-without/x.json");
        write_file(&bad_row, "{");
        let unread = |state: &FollowState| state.owed_pages.iter().filter(|(k, p)| k.starts_with(ROWS_KEY) && p.body.contains("x.json")).count();
        for _ in 0..2 { assert!(settle(&s, &mut host, &mut state, &live, NOW + 4300).contains("nothing new goes live")); assert_eq!(unread(&state), 1); }
        assert!(refuses(&standing(&s), &mut host, &repo, &good).is_some());
        std::fs::remove_file(&bad_row).unwrap();
        assert_eq!((settle(&s, &mut host, &mut state, &live, NOW + 4400).as_str(), unread(&state)), ("", 0));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// danger: revert: a release that is not the live one, or whose way back is no longer proven, is taken back by
    /// hand.
    #[test]
    fn a_release_asked_back_by_hand_goes_by_the_same_revert_and_only_the_live_one_under_its_watch() {
        let root = test_dir();
        let mut s = watched(&root);
        s.watch.revert = false;
        let ask = |sha: &str, reason: &str| ask_take_back(&s, sha, "a-seat", reason, NOW);
        assert!(ask(OLD, "the clock stands").is_err_and(|e| e.contains("is not the live release")));
        assert!(ask(LIVE, " ").is_err_and(|e| e.contains("--reason")));
        assert!(!take_back_path(&s).exists(), "a refused ask leaves nothing behind");
        ask(LIVE, "the clock stands").expect("recorded");
        let mut host = PrebuildHost { refuse_worktree: true, ..PrebuildHost::new(P0) };
        let said = run_tick(&s, &mut host, NOW);
        assert!(said.as_ref().is_err_and(|l| l.contains("asked for by a-seat: the clock stands")), "{said:?}");
        assert_eq!(host.added(), vec![OLD.to_owned()], "the way back is the revert's own: {said:?}");
        assert!(!take_back_path(&s).exists() && ask(LIVE, "again").is_err_and(|e| e.contains("no watch is open")));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// An ask whose watch closed before the next pass, or that a stuck flip outlasted, ended in silence.
    /// danger: revert: its asker believes the release went back, and it still serves.
    #[test]
    fn a_take_back_that_no_pass_can_take_any_more_is_told_once() {
        for (open, asked_at, why) in [(false, NOW, "no watch is open"), (true, NOW - TAKE_BACK_S, "within 30 minutes")] {
            let root = test_dir();
            let s = watched(&root);
            ask_take_back(&s, LIVE, "a-seat", "the clock stands", asked_at).expect("recorded");
            if !open { save_state(&s.estate_root.join("follow-state.json"), &FollowState { last_flip_at: Some(NOW - 400), ..FollowState::default() }).expect("the watch closed"); }
            let mut host = PrebuildHost { refuse_worktree: true, ..PrebuildHost::new(SETTLED) };
            for now in [NOW, NOW + 60] { let _ = run_tick(&s, &mut host, now); }
            let state = load_state(&s.estate_root.join("follow-state.json")).expect("state");
            let told: Vec<_> = state.owed_pages.iter().filter(|(k, _)| k.starts_with("take-back-lapsed/")).collect();
            assert!(told.len() == 1 && told[0].1.body.contains(why) && told[0].1.body.contains("asked by a-seat"), "{told:?}");
            assert!(!take_back_path(&s).exists() && !host.added().contains(&OLD.to_owned()), "dropped, and nothing went back");
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    /// The front that stands cannot. danger: stuck: landings and every timed duty stop, and nobody hears of it.
    #[test]
    fn a_standing_look_loop_is_told_to_the_land_lead_once_until_it_moves_again() {
        let root = test_dir();
        let board = root.join("board.json");
        let mut s = make_settings(&root, LIVE);
        s.watch.look_board = Some(board.clone());
        s.watch.board_page_s = 300;
        let mut state = FollowState::default();
        let mut look = |wrote: Option<u64>, now: u64| {
            write_file(&board, &wrote.map_or("{".to_owned(), |at| serde_json::json!({"at": at as f64 + 0.5}).to_string()));
            tell_board(&s, &mut state, now);
            (state.owed_pages.len(), state.owed_pages.values().next().map(|p| p.body.clone()).unwrap_or_default())
        };
        assert_eq!(look(Some(NOW - 290), NOW).0, 0);
        let (n, said) = look(Some(NOW - 301), NOW);
        assert!(n == 1 && said.contains("look loop stands since") && said.contains("(5 minutes)"), "{said}");
        assert_eq!((look(Some(NOW - 200), NOW + 300).0, look(None, NOW + 600).0), (1, 1), "still standing, then unread: neither a second page nor its end");
        assert_eq!(look(Some(NOW + 880), NOW + 900).0, 0);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The rollback: with release.follow.prebuild_during_watch off the open watch only holds, as before.
    #[test]
    fn prebuild_during_watch_off_holds_without_a_build() {
        let root = test_dir();
        let s = ReleaseFollowerSettings { prebuild_during_watch: false, ..watched(&root) };
        let mut host = PrebuildHost::new(SETTLED);
        let said = run_tick(&s, &mut host, NOW).expect("a hold");
        assert!(said.starts_with("hold: last flip 400 s ago") && !said.contains("pre-build"), "{said}");
        assert!(host.submits().is_empty() && host.added().is_empty(), "{:?}", host.calls);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 12:54:47 incident + immediate-tip prebuild: when main tip is ahead of the quiet pick and still inside
    /// quiet_s during a watch, never pre-build the dead-on-arrival ancestor behind it — pre-build TIP immediately
    /// as a cache instead, and do not submit a second time once TIP settles.
    #[test]
    fn prebuild_skips_dead_on_arrival_ancestor_behind_unquiet_tip() {
        struct UnquietTipHost { tip_at: u64, inner: PrebuildHost }
        impl Host for UnquietTipHost {
            fn run(&mut self, argv: &[String], cwd: &Path) -> (i32, String) {
                let has = |w: &str| argv.iter().any(|a| a == w);
                if has("log") && has(TIP) {
                    self.inner.calls.push(argv.to_vec());
                    return (0, format!("{}\n", self.tip_at));
                }
                self.inner.run(argv, cwd)
            }
            fn sleep(&mut self, secs: u64) { self.inner.sleep(secs); }
            front_process!(inner);
        }
        let root = test_dir();
        let s = ReleaseFollowerSettings { quiet_s: 120, ..watched(&root) };
        let mut host = UnquietTipHost {
            tip_at: NOW - 60,
            inner: PrebuildHost { tip: TIP, ..PrebuildHost::new(SETTLED) },
        };
        let said1 = run_tick(&s, &mut host, NOW).expect("hold with immediate tip prebuild");
        let submits1 = host.inner.submits();
        assert_eq!(submits1.len(), 1, "must pre-build unquiet tip immediately, not skip it: {said1}");
        assert!(submits1[0].starts_with(&format!("current-follow-{TIP}-")), "must pre-build TIP, never dead-on-arrival ancestor SETTLED: {submits1:?}");
        assert!(host.inner.added().is_empty() && !host.inner.swapped_or_waited());
        assert_eq!(load_state(&s.estate_root.join("follow-state.json")).unwrap().prebuild.as_ref().map(|p| p.sha.as_str()), Some(TIP));

        // Once TIP settles past quiet_s during the same watch, do not submit a duplicate build.
        host.inner.settled = TIP;
        let said2 = run_tick(&s, &mut host, NOW + 61).expect("hold with cached tip prebuild");
        assert_eq!(host.inner.submits().len(), 1, "must not double-submit already pre-built TIP: {said2}");
        assert!(said2.contains("pre-built meanwhile"), "{said2}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Follow-up cure: a build is only a cache, so pre-building an unquiet tip during an open watch starts
    /// immediately (saving quiet_s = 300 s and preventing empty pre-builds on a busy main), and quiet_s does not hold
    /// the flip of what is built once the watch closes.
    #[test]
    fn unquiet_tip_prebuilds_immediately_during_watch_and_flips_as_the_watch_ends() {
        struct TimedTipHost { tip_at: u64, inner: PrebuildHost }
        impl Host for TimedTipHost {
            fn run(&mut self, argv: &[String], cwd: &Path) -> (i32, String) {
                let has = |w: &str| argv.iter().any(|a| a == w);
                if has("log") && has(self.inner.tip) {
                    self.inner.calls.push(argv.to_vec());
                    return (0, format!("{}\n", self.tip_at));
                }
                self.inner.run(argv, cwd)
            }
            fn sleep(&mut self, secs: u64) { self.inner.sleep(secs); }
            front_process!(inner);
        }
        let root = test_dir();
        // watched() arms at NOW - 100 with window_s = 1200 => watch ends at NOW + 1100.
        let s = ReleaseFollowerSettings { quiet_s: 300, ..watched(&root) };
        let tip_at = NOW + 980; // 20 s old at NOW + 1000; settles at NOW + 1280.
        let mut host = TimedTipHost {
            tip_at,
            inner: PrebuildHost { tip: TIP, ..PrebuildHost::new(LIVE) },
        };

        // Tick at NOW + 1000 (watch open, TIP is only 20 s old < quiet_s 300): pre-build TIP immediately, no flip.
        let said1 = run_tick(&s, &mut host, NOW + 1000).expect("hold with immediate prebuild");
        let built = host.inner.submits();
        assert_eq!(built.len(), 1, "unquiet tip (20 s < quiet_s 300) must pre-build immediately: {said1}");
        assert!(built[0].starts_with(&format!("current-follow-{TIP}-")), "{built:?}");
        assert!(host.inner.added().is_empty() && !host.inner.swapped_or_waited());
        assert_eq!(load_state(&s.estate_root.join("follow-state.json")).unwrap().prebuild.as_ref().map(|p| p.sha.as_str()), Some(TIP));

        // Tick at NOW + 1101: the watch passes, TIP is only 121 s old, and its build is replayed without waiting.
        let said3 = run_tick(&s, &mut host, NOW + 1101).expect_err("fixture publishes no artifacts");
        assert_eq!(host.inner.added(), vec![TIP.to_owned()], "{said3}");
        assert_eq!(host.inner.submits().last(), Some(&built[0]), "flip must replay the pre-built key");
        assert!(
            !host.inner.calls.iter().any(|a| a.first().is_some_and(|w| w == "fab") && a.iter().any(|w| w == "wait")),
            "finished pre-build must never call fab job wait: {:?}",
            host.inner.calls
        );
        let pick = &status(&s, NOW).unwrap()["last_follow_decision"];
        assert_eq!(pick["prebuild_selected"], true);
        assert_eq!(pick["candidate"], TIP);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// An hour of that main: every watch ends in a flip of the one head built during it, and nothing is cancelled.
    #[test]
    fn a_main_that_moves_every_minute_still_flips_after_each_watch_with_one_build_each() {
        /// Main's newest commit is named by its minute, and so is as old as the seconds past it.
        struct BusyHost { now: u64, inner: PrebuildHost }
        fn head(minute: u64) -> String { format!("{minute:040x}") }
        impl Host for BusyHost {
            fn run(&mut self, argv: &[String], cwd: &Path) -> (i32, String) {
                let has = |w: &str| argv.iter().any(|a| a == w);
                let said = if has("rev-parse") || (has("rev-list") && has("--topo-order")) { head(self.now / 60) }
                    else if has("rev-list") && has("-1") { head((self.now - 300) / 60) }
                    else if has("log") && has("--format=%ct") { u64::from_str_radix(argv.last().unwrap(), 16).map_or(NOW - 4000, |minute| minute * 60).to_string() }
                    else { return self.inner.run(argv, cwd) };
                (0, said)
            }
            fn sleep(&mut self, _: u64) {}
            front_process!(inner);
        }
        let root = test_dir();
        let mut s = ReleaseFollowerSettings { quiet_s: 300, ..watched(&root) };
        let path = s.estate_root.join("follow-state.json");
        let start = NOW - 100;
        let mut host = BusyHost { now: start, inner: PrebuildHost::new(LIVE) };
        let (mut flips, mut submits) = (Vec::new(), 0);
        for now in (start..=start + 3600).step_by(TICK_S as usize) {
            host.now = now;
            let said = run_tick(&s, &mut host, now);
            let Some(flipped) = host.inner.added().get(flips.len()).cloned() else {
                assert!(said.as_ref().is_ok_and(|l| l.starts_with("hold:")), "{said:?}");
                // One build while the watch is open, whatever has landed since.
                assert_eq!(host.inner.submits().len(), submits + 1, "{said:?}");
                continue;
            };
            // The flip replays the key of the build that ran, and is the head that was main's when it began.
            let built = host.inner.submits();
            assert_eq!(built.len(), submits + 2, "{said:?}");
            assert_eq!(built[submits], built[submits + 1]);
            assert!(built[submits].contains(&flipped), "{built:?} {flipped}");
            submits += 2;
            flips.push(flipped.clone());
            // The fixture publishes no artifacts: say what a green flip leaves.
            s = ReleaseFollowerSettings { quiet_s: s.quiet_s, min_interval_s: s.min_interval_s, watch: s.watch.clone(), ..make_settings(&root, &flipped) };
            let mut state = load_state(&path).unwrap();
            assert!(state.prebuild.is_none());
            state.watch = Some(watch_on(&flipped, LIVE, now));
            state.last_flip_at = Some(now);
            save_state(&path, &state).unwrap();
        }
        assert_eq!(flips.len(), 3, "a watch of 1200 s ends three times in the hour: {flips:?}");
        assert!(host.inner.cancelled().is_empty(), "{:?}", host.inner.cancelled());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The land engine takes a change out of main in a commit that says so only in its own record, not in git's words. The two
    /// take-outs below are what the engine wrote through its own door (Door::undo) in a store of its own, with the commits
    /// named {gone}: a change taken out for a red test, and that take-out taken out by a word.
    #[test]
    fn a_take_out_of_the_land_engine_keeps_the_head_it_was_in_from_going_live() {
        const LANDED: &str = r#"land lane/bad-1223

Land-Record: {"change":"lane/bad-1223","author":"ann","asked_at_ms":12,"undoes":null,"because":null}"#;
        const OUT: &str = r#"take out lane/bad-1223: lib suite works is red

Land-Record: {"change":"undo {gone} of lane/bad-1223","author":"ann","asked_at_ms":34,"undoes":"lane/bad-1223","because":{"test":["lib","suite","works"]}}"#;
        const BACK: &str = r#"take out undo {landed} of lane/bad-1223: ann said so

Land-Record: {"change":"undo {gone} of undo {landed} of lane/bad-1223","author":"ann","asked_at_ms":48,"undoes":"undo {landed} of lane/bad-1223","because":{"word":{"by":"ann","why":"it is slow"}}}"#;
        let repo = test_dir().join("main");
        std::fs::create_dir_all(&repo).unwrap();
        git(&mut RealGit, &repo, &["init", "-q", "."]).unwrap();
        let commit = |message: &str| {
            git(&mut RealGit, &repo, &["-c", "user.name=t", "-c", "user.email=t@example.invalid", "commit", "-q", "--allow-empty", "-m", message]).unwrap();
            git(&mut RealGit, &repo, &["rev-parse", "HEAD"]).unwrap()
        };
        let [live, landed, head] = ["live", LANDED, "land another"].map(commit);
        let out = commit(&OUT.replace("{gone}", &landed));
        let after = commit("land a third");
        let back = commit(&BACK.replace("{gone}", &out).replace("{landed}", &landed));
        let since = |live: &str, head: &str, tip: &str| reverted_since(&mut RealGit, &repo, live, head, tip).unwrap();
        let took_back = |sha: &str| Some(format!("main took {} back since", short(sha)));
        for tip in [&out, &after] { assert_eq!(since(&live, &head, tip), took_back(&landed)); }
        assert_eq!(since(&landed, &head, &after), None, "live runs the change already: this head does not bring it");
        assert_eq!(since(&live, &live, &head), None, "a landing takes nothing back");
        assert_eq!(since(&live, &head, &back), None, "the take-out was taken out: main carries the change");
        // It lacks the change, and brings nothing.
        assert_eq!(since(&live, &after, &back), None, "a take-out adds nothing that could be taken back");
        let again = commit(&format!("Revert \"take out lane/bad-1223\"\n\nThis reverts commit {out}.\n"));
        assert_eq!(since(&live, &after, &again), None, "nor when git's words undo it");
        // The taken-out lane comes back cured, and its landing names the take-out it brings back, or the lane reverted it itself:
        // the first landing stays out. danger: release: a head with the broken first landing reads as sound.
        git(&mut RealGit, &repo, &["reset", "-q", "--hard", &after]).unwrap();
        let named = format!("land lane/bad-1223\n\nThis reverts commit {out}.\n\nLand-Record: {}", LANDED.split_once("Land-Record: ").unwrap().1);
        git(&mut RealGit, &repo, &["checkout", "-q", "-b", "returns"]).unwrap();
        let own = commit(&format!("Revert \"take out lane/bad-1223\"\n\nThis reverts commit {out}.\n"));
        git(&mut RealGit, &repo, &["checkout", "-q", "-"]).unwrap();
        for by_lane in [false, true] {
            let returned = if by_lane {
                git(&mut RealGit, &repo, &["-c", "user.name=t", "-c", "user.email=t@example.invalid", "merge", "-q", "--no-ff", "-m", LANDED, &own]).unwrap();
                git(&mut RealGit, &repo, &["rev-parse", "HEAD"]).unwrap()
            } else { commit(&named) };
            let last = commit("land one more");
            for sha in [&landed, &head] { assert_eq!(since(&live, sha, &last), took_back(&landed), "by_lane {by_lane}: it holds the first landing and not the return"); }
            for sha in [&out, &after, &returned, &last] { assert_eq!(since(&live, sha, &last), None, "by_lane {by_lane}: out, or back and cured"); }
            // A row about the change holds on: the return brought it back, and only the row's cure says that it is sound.
            let row = |cure: Option<&String>| Ok(vec![release_follow_rows::Row { bad: Some(landed.clone()), cure: cure.cloned(), actor: "a".into(), reason: "b".into(), at: 1, until: 2 }]);
            assert!(release_follow_rows::refuses(&row(None), &mut RealGit, &repo, &after).is_none() && release_follow_rows::refuses(&row(None), &mut RealGit, &repo, &last).is_some());
            assert!(release_follow_rows::refuses(&row(Some(&returned)), &mut RealGit, &repo, &last).is_none());
            git(&mut RealGit, &repo, &["reset", "-q", "--hard", &after]).unwrap();
        }
        git(&mut RealGit, &repo, &["reset", "-q", "--hard", &back]).unwrap();
        // A record that does not read may be a take-out of anything: the head waits, whatever it carries.
        let whole = OUT.replace("{gone}", &landed);
        for unread in [whole[..whole.len() - 9].to_owned(), whole.replace(&landed, "abc"), whole.replace(r#""undoes":"lane/bad"#, r#""undoes":"lane/other"#)] {
            let tip = commit(&unread);
            let said = since(&live, &back, &tip).expect("held");
            assert!(said.contains(short(&tip)) && said.contains("does not read"), "{said}");
            git(&mut RealGit, &repo, &["reset", "-q", "--hard", &back]).unwrap();
        }
        let _ = std::fs::remove_dir_all(repo.parent().unwrap());
    }

    /// A pre-build that ended red does not hold the rest of its watch: main's newer tip is built instead.
    #[test]
    fn a_red_prebuild_gives_way_to_the_newer_tip() {
        struct RedHost { inner: PrebuildHost }
        impl Host for RedHost {
            fn run(&mut self, argv: &[String], cwd: &Path) -> (i32, String) {
                let (code, said) = self.inner.run(argv, cwd);
                (code, if argv.iter().any(|a| a == "get") { said.replace("SUCCEEDED", "FAILED") } else { said })
            }
            fn sleep(&mut self, _: u64) {}
            front_process!(inner);
        }
        let root = test_dir();
        let s = watched(&root);
        run_tick(&s, &mut PrebuildHost::new(SETTLED), NOW).unwrap();
        let mut host = RedHost { inner: PrebuildHost { tip: TIP, ..PrebuildHost::new(SETTLED) } };
        let said = run_tick(&s, &mut host, NOW + 600).unwrap();
        assert!(said.contains("its build ended red"), "{said}");
        assert_eq!(load_state(&s.estate_root.join("follow-state.json")).unwrap().prebuild.unwrap().sha, TIP);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Hard invariants: dropping quiet_s from watch pre-build must NEVER bypass state.tried, carries_live,
    /// or enabled — a rolled-back tip or one not carrying live is never pre-built.
    #[test]
    fn unquiet_tip_prebuild_still_refuses_tried_and_non_ancestor_tips() {
        struct GuardHost { tip_at: u64, tip_ancestor_rc: i32, inner: PrebuildHost }
        impl Host for GuardHost {
            fn run(&mut self, argv: &[String], cwd: &Path) -> (i32, String) {
                let has = |w: &str| argv.iter().any(|a| a == w);
                if has("merge-base") && has("--is-ancestor") && argv.last().is_some_and(|a| a == self.inner.tip) {
                    self.inner.calls.push(argv.to_vec());
                    return (self.tip_ancestor_rc, String::new());
                }
                if has("log") && has(self.inner.tip) {
                    self.inner.calls.push(argv.to_vec());
                    return (0, format!("{}\n", self.tip_at));
                }
                self.inner.run(argv, cwd)
            }
            fn sleep(&mut self, secs: u64) { self.inner.sleep(secs); }
            front_process!(inner);
        }

        // 1. Tip in state.tried must NEVER be pre-built.
        let root_tried = test_dir();
        let s_tried = ReleaseFollowerSettings { quiet_s: 300, ..watched(&root_tried) };
        let path_tried = s_tried.estate_root.join("follow-state.json");
        let mut st = load_state(&path_tried).unwrap();
        st.tried.insert(TIP.to_owned());
        save_state(&path_tried, &st).unwrap();
        let mut host_tried = GuardHost {
            tip_at: NOW - 20,
            tip_ancestor_rc: 0,
            inner: PrebuildHost { tip: TIP, ..PrebuildHost::new(SETTLED) },
        };
        let said_tried = run_tick(&s_tried, &mut host_tried, NOW).expect("hold");
        assert!(host_tried.inner.submits().is_empty(), "tried tip must never pre-build: {said_tried}");
        assert!(load_state(&path_tried).unwrap().prebuild.is_none());

        // 2. Tip that does NOT carry live (exit 1) or whose ancestry check errors (exit 128) must NEVER be pre-built.
        for rc in [1, 128] {
            let root_anc = test_dir();
            let s_anc = ReleaseFollowerSettings { quiet_s: 300, ..watched(&root_anc) };
            let mut host_anc = GuardHost {
                tip_at: NOW - 20,
                tip_ancestor_rc: rc,
                inner: PrebuildHost { tip: TIP, ..PrebuildHost::new(SETTLED) },
            };
            let said_anc = run_tick(&s_anc, &mut host_anc, NOW).expect("hold");
            assert!(host_anc.inner.submits().is_empty(), "tip with merge-base rc={rc} must never pre-build: {said_anc}");
            assert!(load_state(&s_anc.estate_root.join("follow-state.json")).unwrap().prebuild.is_none());
            let _ = std::fs::remove_dir_all(&root_anc);
        }

        // 3. Follower disabled (enabled: false) must NEVER pre-build.
        let root_off = test_dir();
        let s_off = ReleaseFollowerSettings { enabled: false, quiet_s: 300, ..watched(&root_off) };
        let mut host_off = GuardHost {
            tip_at: NOW - 20,
            tip_ancestor_rc: 0,
            inner: PrebuildHost { tip: TIP, ..PrebuildHost::new(SETTLED) },
        };
        let said_off = run_tick(&s_off, &mut host_off, NOW).expect("hold");
        assert!(host_off.inner.submits().is_empty(), "disabled follower must never pre-build: {said_off}");
        assert!(load_state(&s_off.estate_root.join("follow-state.json")).unwrap().prebuild.is_none());

        for d in [root_tried, root_off] {
            let _ = std::fs::remove_dir_all(&d);
        }
    }

    struct UrgentPrebuildHost {
        inner: PrebuildHost,
        cancel_rc: i32,
    }

    impl UrgentPrebuildHost {
        fn new(tip: &'static str, settled: &'static str, job: &'static str) -> Self {
            Self {
                inner: PrebuildHost { tip, job, ..PrebuildHost::new(settled) },
                cancel_rc: 0,
            }
        }
        fn cancel_pos(&self, job: &str) -> Option<usize> {
            self.inner.calls.iter().position(|a| {
                a.first().is_some_and(|w| w == "fab")
                    && a.get(1).is_some_and(|w| w == "job")
                    && a.get(2).is_some_and(|w| w == "cancel")
                    && a.get(3).is_some_and(|w| w == job)
            })
        }
        fn submit_pos(&self, sha: &str) -> Option<usize> {
            let prefix = format!("current-follow-{sha}-");
            self.inner.calls.iter().position(|a| {
                a.first().is_some_and(|w| w == "fab")
                    && a.get(1).is_some_and(|w| w == "test")
                    && a.windows(2).any(|w| w[0] == "--key" && w[1].starts_with(&prefix))
            })
        }
    }

    impl Host for UrgentPrebuildHost {
        fn run(&mut self, argv: &[String], cwd: &Path) -> (i32, String) {
            let has = |w: &str| argv.iter().any(|a| a == w);
            if argv.first().is_some_and(|w| w == "fab") && has("cancel") {
                self.inner.calls.push(argv.to_vec());
                return (self.cancel_rc, String::new());
            }
            if has("rev-list") && has("--first-parent") && !has("-1") && !has("--reverse") && !has("--topo-order") && !has("--count") {
                self.inner.calls.push(argv.to_vec());
                return (0, format!("{TIP}\n{P0}\n{SETTLED}\n"));
            }
            self.inner.run(argv, cwd)
        }
        fn sleep(&mut self, secs: u64) { self.inner.sleep(secs); }
        fn front_stats(&mut self, _: &Path) -> Result<serde_json::Value, String> { Ok(serde_json::json!({"pid": 7, "uptime_s": 400})) }
        front_process!(inner);
    }

    /// [`UrgentPrebuildHost`] whose release build still runs.
    struct Building { inner: UrgentPrebuildHost }

    impl Host for Building {
        fn run(&mut self, argv: &[String], cwd: &Path) -> (i32, String) {
            let said = self.inner.run(argv, cwd);
            if argv.first().is_some_and(|w| w == "fab") && argv.iter().any(|w| w == "get") {
                return (0, said.1.replace("\"terminal\":true", "\"terminal\":false").replace("SUCCEEDED", "RUNNING"));
            }
            said
        }
        fn sleep(&mut self, secs: u64) { self.inner.sleep(secs); }
        fn front_stats(&mut self, sock: &Path) -> Result<serde_json::Value, String> { self.inner.front_stats(sock) }
        front_process!(inner);
    }

    /// [`watched`], and that release has stood: every bar judged it and min_interval_s is over, so the next one may build.
    fn stood(root: &Path) -> ReleaseFollowerSettings {
        let mut s = watched(root);
        s.min_interval_s = 0;
        s.watch.health = release_follow_watch::HealthBars { samples: 1, p95_ms: 1e9, ..Default::default() };
        let path = s.estate_root.join("follow-state.json");
        let mut state = load_state(&path).expect("state");
        state.watch.as_mut().expect("a watch").health.latency_judged = true;
        state.watch.as_mut().expect("a watch").health.errors_judged = true;
        save_state(&path, &state).expect("seed state");
        s
    }

    /// The build runs beside the watch: a breach meanwhile takes the release back, and with none the first tick after
    /// the build flips without a wait.
    #[test]
    fn a_build_runs_while_the_watch_goes_on_judging_the_live_release() {
        for breach in [true, false] {
            let root = test_dir();
            let s = stood(&root);
            let path = s.estate_root.join("follow-state.json");
            let mut host = Building { inner: UrgentPrebuildHost::new(TIP, SETTLED, JOB) };
            for at in [NOW, NOW + 300] {
                let said = run_tick(&s, &mut host, at);
                assert!(!host.inner.inner.swapped_or_waited(), "the tick must not wait for the build: {said:?}");
                assert!(said.as_ref().is_ok_and(|l| l.starts_with("yield: ") && l.contains(JOB)), "{said:?}");
                let state = load_state(&path).unwrap();
                assert!(state.watch.is_some_and(|w| w.sha == LIVE) && state.build_wait_s.is_empty());
                assert_eq!(state.prebuild.map(|p| p.sha).as_deref(), Some(SETTLED), "a cure can cancel it");
            }
            let mut host = UrgentPrebuildHost::new(TIP, SETTLED, JOB);
            (host.inner.restarts, host.inner.refuse_worktree) = (u64::from(breach), breach);
            let said = run_tick(&s, &mut host, NOW + 600).expect_err("the fixture completes neither flip");
            assert_eq!(said.contains("the front crashed"), breach, "{said}");
            assert_eq!(host.inner.added(), [if breach { OLD } else { SETTLED }], "{said}");
            assert!(!host.inner.swapped_or_waited(), "{said}");
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    /// The next release pays no wait for the timer: the tick that leaves its build running asks to be woken when that very job ends.
    #[test]
    fn a_tick_that_leaves_a_build_running_is_woken_when_it_ends() {
        struct Woken { inner: Building, asked: Vec<String> }
        impl Host for Woken {
            fn run(&mut self, argv: &[String], cwd: &Path) -> (i32, String) { self.inner.run(argv, cwd) }
            fn sleep(&mut self, secs: u64) { self.inner.sleep(secs); }
            fn front_stats(&mut self, sock: &Path) -> Result<serde_json::Value, String> { self.inner.front_stats(sock) }
            fn wake_when_built(&mut self, _: &str, job: &str) -> Result<bool, String> { self.asked.push(job.to_owned()); Ok(true) }
            front_process!(inner);
        }
        let root = test_dir();
        let s = stood(&root);
        let mut host = Woken { inner: Building { inner: UrgentPrebuildHost::new(TIP, SETTLED, JOB) }, asked: Vec::new() };
        let said = run_tick(&s, &mut host, NOW).expect("the build runs on");
        assert_eq!(host.asked, [JOB], "{said}");
        assert!(said.contains("woken when it ends"), "{said}");
        let words = wake_when_built_argv(CHANNEL_DEFAULT, JOB);
        assert!(words.contains(&format!("--unit={}-{JOB}", wake_unit_prefix(CHANNEL_DEFAULT))), "one unit a job: {words:?}");
        assert_eq!(words[words.len() - 2..], [JOB.to_owned(), format!("{}.service", unit_base(CHANNEL_DEFAULT))], "{words:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A cure that replaces a release its watch never judged says so on the record and to the land lead; one that was judged
    /// so far is only cut.
    #[test]
    fn a_cure_that_cuts_a_watch_which_judged_nothing_pages() {
        let root = test_dir();
        let mut s = watched(&root);
        s.watch = WatchSettings { health: release_follow_watch::HealthBars::default(), ..WatchSettings::off() };
        for judged in [false, true] {
            let pages = !judged;
            let mut open = watch_on(LIVE, OLD, NOW - 1300);
            open.health.latency_judged = judged;
            let mut state = FollowState { watch: Some(open), ..FollowState::default() };
            arm_watch(&s, &mut state, Some(watch_on(TIP, LIVE, NOW)), NOW);
            let end = state.watch_ends.last().expect("an end");
            assert_eq!((end.outcome == WatchOutcome::NotJudged, end.ended_at), (pages, NOW), "judged {judged}");
            let page = state.owed_pages.get(&format!("release-not-judged/{}-{}", short(LIVE), NOW - 1300));
            assert_eq!(page.is_some_and(|p| p.body.contains("1300 s after its flip")), pages, "{:?}", state.owed_pages);
        }
    }

    /// The same guarantee when another hand flips the front under an open watch (a hand mint, a later flip this follower did
    /// not make): the tick finds the watched release no longer live and closes the watch; one that judged nothing is recorded
    /// not judged and pages, and one already judged is only cut.
    #[test]
    fn a_flip_of_another_hand_that_cuts_a_watch_which_judged_nothing_pages_too() {
        let root = test_dir();
        let mut s = watched(&root);
        s.watch = WatchSettings { health: release_follow_watch::HealthBars::default(), ..WatchSettings::off() };
        let lock = InheritedLock::try_exclusive(&root.join("follow.lock")).expect("lock");
        struct NoHost;
        impl Host for NoHost {
            fn run(&mut self, _argv: &[String], _cwd: &Path) -> (i32, String) { (0, String::new()) }
            fn run_fenced(&mut self, _argv: &[String], _cwd: &Path, _lock: &InheritedLock) -> (i32, String) { (0, String::new()) }
            fn run_fenced_within(&mut self, _argv: &[String], _cwd: &Path, _lock: &InheritedLock, _limit_s: u64) -> (i32, String) { (0, String::new()) }
            fn sleep(&mut self, _secs: u64) {}
            front_process!(none);
        }
        for judged in [false, true] {
            let pages = !judged;
            let mut open = watch_on(LIVE, OLD, NOW - 1300);
            open.health.latency_judged = judged;
            let mut state = FollowState { watch: Some(open), ..FollowState::default() };
            let (note, reverted) = watch_tick(&s, &mut NoHost, &lock, &mut state, TIP, None, None, &TickClock::new(NOW));
            assert!(reverted.is_none(), "{reverted:?}");
            let end = state.watch_ends.last().expect("an end");
            assert_eq!((end.outcome == WatchOutcome::NotJudged, end.ended_at), (pages, NOW), "judged {judged}");
            let page = state.owed_pages.get(&format!("release-not-judged/{}-{}", short(LIVE), NOW - 1300));
            assert_eq!(page.is_some_and(|p| p.body.contains("1300 s after") && p.body.contains(short(TIP))), pages, "{:?}", state.owed_pages);
            assert!(note.contains("the front runs") && note.contains(short(TIP)), "{note}");
            assert_eq!(note.contains("not judged"), pages, "{note}");
        }
    }

    /// A break-glass cure targeting C while a watch pre-build for another commit B is recorded cancels B's job best-effort (a
    /// non-zero cancel exit still lets the cure proceed) and clears state.prebuild before starting C's build.
    #[test]
    fn urgent_break_glass_cancels_superseded_prebuild_before_building_cure() {
        for cancel_rc in [0, 1] {
            let root = test_dir();
            let s = watched(&root);
            let mut tick1 = UrgentPrebuildHost::new(SETTLED, SETTLED, JOB);
            run_tick(&s, &mut tick1, NOW).expect("watch hold with prebuild");
            assert_eq!(tick1.inner.submits().len(), 1);

            let req = crate::follow::BreakGlassRequest {
                sha: TIP.to_owned(),
                actor: "meta".to_owned(),
                reason: "cure while prebuild runs".to_owned(),
                ttl_secs: None,
                now: false,
                proof: None,
            };
            record_break_glass(&s, &req, NOW + 250).expect("intent");

            let mut tick2 = UrgentPrebuildHost { cancel_rc, ..UrgentPrebuildHost::new(TIP, SETTLED, JOB2) };
            let said2 = run_tick(&s, &mut tick2, NOW + 300).expect_err("fixture publishes no artifacts");
            let cancel_idx = tick2.cancel_pos(JOB).expect("must cancel superseded pre-build JOB on break-glass cure");
            let submit_idx = tick2.submit_pos(TIP).expect("must submit break-glass cure build");
            assert!(cancel_idx < submit_idx, "cancel ({cancel_idx}) must run before break-glass build submit ({submit_idx}): {:?}", tick2.inner.calls);
            assert_eq!(tick2.inner.added(), vec![TIP.to_owned()], "{said2}");
            assert!(load_state(&s.estate_root.join("follow-state.json")).unwrap().prebuild.is_none(), "stale prebuild must be cleared");
            let pick = &status(&s, NOW).unwrap()["last_follow_decision"];
            assert_eq!(pick["prebuild_selected"], false);
            assert_eq!(pick["prebuild"]["sha"], SETTLED);
            assert_eq!(pick["trigger"]["kind"], "break_glass");
            assert_eq!(pick["candidate"], TIP);
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    /// When a cure targets the SAME commit already in state.prebuild,
    /// it must NOT cancel that pre-build and must reuse it (same replay key, no fab job wait).
    #[test]
    fn urgent_targeting_same_prebuild_commit_reuses_it_without_cancelling() {
        let root = test_dir();
        let s = watched(&root);
        let mut tick1 = UrgentPrebuildHost::new(SETTLED, SETTLED, JOB);
        run_tick(&s, &mut tick1, NOW).expect("watch hold with prebuild");
        let built = tick1.inner.submits();
        assert_eq!(built.len(), 1);

        let req = crate::follow::BreakGlassRequest {
            sha: SETTLED.to_owned(),
            actor: "meta".to_owned(),
            reason: "cure matches prebuild".to_owned(),
            ttl_secs: None,
            now: false,
            proof: None,
        };
        record_break_glass(&s, &req, NOW + 250).expect("intent");

        let mut tick2 = UrgentPrebuildHost::new(SETTLED, SETTLED, JOB);
        let said2 = run_tick(&s, &mut tick2, NOW + 300).expect_err("fixture publishes no artifacts");
        assert_eq!(tick2.cancel_pos(JOB), None, "matching pre-build must never be cancelled: {:?}", tick2.inner.calls);
        assert_eq!(tick2.inner.added(), vec![SETTLED.to_owned()], "{said2}");
        assert_eq!(tick2.inner.submits(), built, "cure must replay the matching pre-build key");
        assert!(
            !tick2.inner.calls.iter().any(|a| a.first().is_some_and(|w| w == "fab") && a.iter().any(|w| w == "wait")),
            "reused finished pre-build must never wait: {:?}",
            tick2.inner.calls
        );
        assert!(said2.contains("pre-built during the watch on"), "{said2}");
        assert!(load_state(&s.estate_root.join("follow-state.json")).unwrap().prebuild.is_none());
        let pick = &status(&s, NOW).unwrap()["last_follow_decision"];
        assert_eq!(pick["prebuild_selected"], true);
        assert_eq!(pick["candidate"], SETTLED);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn watch_end_schedules_one_shot_wake_without_300s_tick_wait_and_backs_off_when_idle_or_past_deadline() {
        struct WakeHost {
            inner: PrebuildHost,
            wakes: Vec<(u64, String)>,
            tip_at: Option<u64>,
            fetch_fail: bool,
        }
        impl Host for WakeHost {
            fn run(&mut self, argv: &[String], cwd: &Path) -> (i32, String) {
                let has = |w: &str| argv.iter().any(|a| a == w);
                if self.fetch_fail && has("fetch") {
                    return (128, "fatal: network error".to_owned());
                }
                if let Some(at) = self.tip_at {
                    if has("log") && has(TIP) {
                        self.inner.calls.push(argv.to_vec());
                        return (0, format!("{at}\n"));
                    }
                }
                self.inner.run(argv, cwd)
            }
            fn sleep(&mut self, secs: u64) { self.inner.sleep(secs); }
            fn schedule_wake(&mut self, delay_s: u64, unit: &str) -> Result<bool, String> {
                self.wakes.push((delay_s, unit.to_owned()));
                Ok(true)
            }
            front_process!(inner);
        }

        let root = test_dir();
        let s = ReleaseFollowerSettings { quiet_s: 120, min_interval_s: 0, ..watched(&root) };
        // watched() armed at NOW - 100 with window_s = 1200 => watch_end = NOW + 1100.
        let watch_end = NOW + 1100;
        let mut host = WakeHost { inner: PrebuildHost::new(TIP), wakes: Vec::new(), tip_at: None, fetch_fail: false };

        // 500 s left (> TICK_S 300): regular 300 s timer will fire before watch_end, so no one-shot wake yet.
        run_tick(&s, &mut host, NOW + 600).expect("hold");
        assert!(host.wakes.is_empty(), "must not schedule wake more than TICK_S before watch_end: {:?}", host.wakes);

        // 200 s left (<= TICK_S 300) with newer tip waiting: schedule one-shot wake at watch_end + 1 (delay 201 s).
        let said = run_tick(&s, &mut host, NOW + 900).expect("hold with wake");
        assert_eq!(host.wakes, vec![(201, format!("{}-{}", wake_unit_prefix(CHANNEL_DEFAULT), watch_end + 1))], "{said}");
        assert_eq!(load_state(&s.estate_root.join("follow-state.json")).unwrap().wake_at, Some(watch_end + 1));

        // Another tick 100 s later (e.g. land kick mid-window): same wake_at already scheduled => no duplicate!
        run_tick(&s, &mut host, NOW + 1000).expect("hold");
        assert_eq!(host.wakes.len(), 1, "must not double-schedule wake for the same watch_end: {:?}", host.wakes);

        // Wake fires right at watch_end + 1 (NOW + 1101, NOT NOW + 1200!): watch passes and deploys TIP immediately!
        let _ = run_tick(&s, &mut host, watch_end + 1).expect_err("fixture publishes no artifacts");
        assert_eq!(host.inner.added(), vec![TIP.to_owned()], "must flip immediately at watch_end + 1");
        assert_eq!(host.wakes.len(), 1, "no wake scheduled when deploying");

        // Idle (tip == LIVE) inside final 300 s of watch: back off cleanly, zero wake scheduled.
        let root_idle = test_dir();
        let s_idle = watched(&root_idle);
        let mut idle_host = WakeHost { inner: PrebuildHost::new(LIVE), wakes: Vec::new(), tip_at: None, fetch_fail: false };
        run_tick(&s_idle, &mut idle_host, NOW + 950).expect("idle hold");
        assert!(idle_host.wakes.is_empty(), "idle watch must not schedule wake: {:?}", idle_host.wakes);

        // Fetch error inside final 300 s of watch: back off cleanly to periodic timer, zero wake scheduled.
        let root_err = test_dir();
        let s_err = watched(&root_err);
        let mut err_host = WakeHost { inner: PrebuildHost::new(TIP), wakes: Vec::new(), tip_at: None, fetch_fail: true };
        assert!(run_tick(&s_err, &mut err_host, NOW + 950).is_err());
        assert!(err_host.wakes.is_empty(), "error tick must not schedule fast wake: {:?}", err_host.wakes);

        // Watch breach/revert inside final 300 s: back off cleanly, zero wake scheduled.
        let root_rev = test_dir();
        let s_rev = watched(&root_rev);
        let mut rev_host = WakeHost {
            inner: PrebuildHost { restarts: 1, refuse_worktree: true, ..PrebuildHost::new(TIP) },
            wakes: Vec::new(),
            tip_at: None,
            fetch_fail: false,
        };
        assert!(run_tick(&s_rev, &mut rev_host, NOW + 950).is_err());
        assert!(rev_host.wakes.is_empty(), "revert tick must not schedule wake: {:?}", rev_host.wakes);

        // Watch closed, short quiet_s hold (50 s left <= TICK_S) with newer tip waiting: schedule wake in 51 s.
        let root_q = test_dir();
        let s_q = ReleaseFollowerSettings { quiet_s: 120, ..make_settings(&root_q, LIVE) };
        let mut q_host = WakeHost {
            inner: PrebuildHost { tip: TIP, ..PrebuildHost::new(TIP) },
            wakes: Vec::new(),
            tip_at: Some(NOW - 70),
            fetch_fail: false,
        };
        let said_q = run_tick(&s_q, &mut q_host, NOW).expect("quiet hold");
        assert_eq!(q_host.wakes, vec![(51, format!("{}-{}", wake_unit_prefix(CHANNEL_DEFAULT), NOW + 51))], "{said_q}");

        // Tried/rolled-back tip and keep_open past watch_end (now >= watch_end): zero wake (no spin-loop).
        let tried_state = FollowState {
            watch: Some(Watch { sha: LIVE.to_owned(), previous: OLD.to_owned(), armed_at: NOW - 100, pid: 7, restarts: 0, baseline: None, points: vec![], unanswered: 0, units: vec![], unit_floor: Default::default(), unit_floor_known: true, unit_restarts: Default::default(), unit_points: Default::default(), answer_mark: None, answer_mark_up: None, answer_mark_pid: 0, answer_streak: 0, health: Default::default(), over: None, board_since: None }),
            tried: [TIP.to_owned()].into(),
            ..FollowState::default()
        };
        assert_eq!(next_wake_deadline(&s, &tried_state, LIVE, TIP, Some(100), NOW + 950), None);
        let past_watch_state = FollowState { tried: Default::default(), ..tried_state };
        assert_eq!(next_wake_deadline(&s, &past_watch_state, LIVE, TIP, Some(100), watch_end), None);
        assert_eq!(next_wake_deadline(&s, &past_watch_state, LIVE, TIP, Some(100), watch_end + 10), None);

        for d in [root, root_idle, root_err, root_rev, root_q] {
            let _ = std::fs::remove_dir_all(&d);
        }
    }

    #[test]
    fn wake_argv_uses_accurate_oneshot_transient_timer_and_nonblocking_start() {
        let args = wake_argv(201, "fleet-release-follow-wake-999");
        assert_eq!(
            args,
            vec![
                "systemd-run", "--user", "--quiet", "--collect",
                "--slice=fleet.slice",
                "--unit=fleet-release-follow-wake-999",
                "--on-active=201s",
                "--timer-property=AccuracySec=1s",
                "--",
                "systemctl", "--user", "start", "--no-block", "fleet-release-follow.service",
            ]
        );
    }

    fn toy_landing(root: &Path, log_path: &Path) -> PathBuf {
        let settings_path = root.join("toy.json");
        let settings = serde_json::json!({
            "project": {
                "name": "toy", "url": "https://example.invalid/repo", "trunk": "main",
                "secrets": [], "types": [], "test": [], "parts": [], "tests": [], "proof": "",
                "door_core_ms": 0, "chosen_core_ms": 0
            },
            "log": log_path,
            "door": {"check_ms": 1, "swaps": 1, "names": 1, "road_after": 1},
            "engine": {
                "again_ms": 1,
                "behind": {"round_ms": 1, "wall_ms": 1, "at_once": 1, "budget_ms": 1, "floor_ms": 1, "slow_ms": 1},
                "out": {"apart_ms": 1, "wall_ms": 1, "flaky": 1}
            }
        });
        std::fs::write(&settings_path, settings.to_string()).unwrap();
        settings_path
    }

    /// danger: release: the watch may pre-build a listed head with open tests, but public release still needs every answer.
    #[test]
    fn the_watch_builds_the_newest_head_whose_tests_were_all_asked_and_the_tip_where_none_is_near() {
        const LISTED: &str = "7777777777777777777777777777777777777777";
        struct MainHost { listed_at: u64, inner: PrebuildHost }
        impl Host for MainHost {
            fn run(&mut self, argv: &[String], cwd: &Path) -> (i32, String) {
                if argv.iter().any(|a| a == "--first-parent") && argv.iter().any(|a| a == "log") {
                    return (0, format!("{TIP} {}\n{LISTED} {}\n", NOW - 10, self.listed_at));
                }
                self.inner.run(argv, cwd)
            }
            fn sleep(&mut self, _: u64) {}
            front_process!(inner);
        }
        for (answer, listed_at, takes) in [("passed", NOW - 1200, LISTED), ("passed", NOW - 1300, TIP), ("failed", NOW - 1200, TIP)] {
            let root = test_dir();
            let (log, place) = (root.join("toy.jsonl"), serde_json::json!({"commit": LISTED, "tree": LISTED, "parent": LIVE}));
            let test = serde_json::json!(["part", "suite", "one"]);
            let rows = [serde_json::json!({"listed": {"place": place, "reads": [[test, null], [["part", "suite", "two"], "*"]]}}),
                serde_json::json!({"answered": {"check": {"test": test}, "place": place, "answer": answer, "runner": "r", "job": "j", "started_ms": 1, "ended_ms": 2, "core_ms": 1}})];
            let text: String = rows.iter().enumerate().map(|(n, e)| format!("{}\n", serde_json::json!({"seq": n + 1, "at_ms": listed_at * 1000, "event": e}))).collect();
            let s = ReleaseFollowerSettings { land_settings: toy_landing(&root, &log), ..watched(&root) };
            std::fs::write(&log, text).unwrap();
            let mut host = MainHost { listed_at, inner: PrebuildHost { tip: TIP, ..PrebuildHost::new(LIVE) } };
            let said = run_tick(&s, &mut host, NOW).expect("the watch holds");
            assert_eq!(load_state(&s.estate_root.join("follow-state.json")).unwrap().prebuild.map(|p| p.sha).as_deref(), Some(takes), "{answer}: {said}");
            assert_eq!(said.contains("no red; 1 test without an answer at this head"), takes == LISTED, "{said}");
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    /// danger: release: a held main is built, staged and played once in the time, and nothing live moves for it.
    #[test]
    fn a_held_main_is_rehearsed_once_in_the_time() {
        const NEXT: &str = "8f1c5d5fb1d7dbf0ceec1008f901187da4bde7ab";
        struct HeldHost { inner: PrebuildHost, main: &'static str, units: Vec<Vec<String>>, staged: Vec<String> }
        impl Host for HeldHost {
            fn run(&mut self, argv: &[String], cwd: &Path) -> (i32, String) {
                let first = argv.first().map_or("", String::as_str);
                if first == "systemd-run" {
                    self.units.push(argv.to_vec());
                    return (0, String::new());
                }
                // The staging run of the first commit goes on; the measurement ends at once.
                if argv.iter().any(|a| a == "is-active") {
                    let on = argv.iter().any(|a| a.contains(release_follow_proof::UNIT)) && self.units.iter().flatten().any(|a| a.ends_with(release_follow_proof::UNIT));
                    return if on { (0, "active\n".to_owned()) } else { (3, "inactive\n".to_owned()) };
                }
                if first == "env" && argv.iter().any(|a| a.starts_with("FAB_ARTIFACT_DIR")) {
                    for name in ["fleetd", "fabd", "fab-gate-mint", "fleet-land"] {
                        let path = cwd.join(".fab-artifacts").join(JOB).join("out").join(name);
                        write_file(&path, "x");
                        std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
                    }
                    return (0, format!("fab: artifacts in .fab-artifacts/{JOB}\n"));
                }
                if argv.get(1).is_some_and(|w| w == "scripts/stage-fleetd") {
                    let rel = PathBuf::from(argv.last().expect("a release"));
                    write_file(&rel.join("bin/fleetd"), "x");
                    write_file(&rel.join("lander/release-cost-live"), "x");
                    self.staged.push(rel.file_name().unwrap().to_string_lossy().into_owned());
                    return (0, String::new());
                }
                if argv.iter().any(|a| a == "origin/main") && !argv.iter().any(|a| a == "fetch") { return (0, format!("{}\n", self.main)); }
                if argv.iter().any(|a| a == "--first-parent") && !argv.iter().any(|a| a == "--count") { return (0, format!("{}\n", self.main)); }
                self.inner.run(argv, cwd)
            }
            fn sleep(&mut self, _: u64) {}
            front_process!(inner);
        }
        let root = test_dir();
        let s = ReleaseFollowerSettings { hold_rehearsal_s: 7200, cost_cleanroom: true, ..watched(&root) };
        write_file(&s.estate_root.join("not-without/row.json"), &serde_json::json!({"bad": OLD, "cure": null, "actor": "a", "reason": "stay", "at": NOW, "until": NOW + 86_400}).to_string());
        let mut host = HeldHost { inner: PrebuildHost::new(TIP), main: TIP, units: Vec::new(), staged: Vec::new() };
        for (after, main, staged) in [(0, TIP, vec![TIP]), (TICK_S, NEXT, vec![TIP]), (7199, NEXT, vec![TIP]), (7200, NEXT, vec![TIP, NEXT])] {
            host.main = main;
            let said = run_tick(&s, &mut host, NOW + after).unwrap_or_else(|e| e);
            assert_eq!(host.staged, staged, "{after} s: {said}");
            assert_eq!(front_live_sha(&s).as_deref(), Ok(LIVE), "{said}");
        }
        let started = |unit: &str| host.units.iter().filter(|a| a.contains(&format!("--unit={unit}"))).count();
        assert_eq!((started(crate::release_follow_cost::UNIT), started(release_follow_proof::UNIT)), (2, 1), "the run of the first is still awaited: {:?}", host.units);
        assert!(!host.inner.calls.iter().any(|a| a.iter().any(|w| w == "scripts/front-swap") || a.get(2).is_some_and(|w| w == "wait" || w == "cancel")), "{:?}", host.inner.calls);
        assert!(load_state(&s.estate_root.join("follow-state.json")).unwrap().release_proof.starts.is_empty(), "the live release's own proofs are not spent");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_status_line_names_the_rehearsal_of_a_hold_and_no_stale_one() {
        let root = test_dir();
        let s = ReleaseFollowerSettings { hold_rehearsal_s: 7200, ..watched(&root) };
        write_file(&s.estate_root.join("not-without/row.json"), &serde_json::json!({"bad": OLD, "cure": null, "actor": "a", "reason": "stay", "at": NOW, "until": NOW + 86_400}).to_string());
        let place = |at: u64| save_state(&s.estate_root.join("follow-state.json"), &FollowState {
            rehearsal: Some(Rehearsal { sha: TIP.to_owned(), beside: LIVE.to_owned(), at, staged: true }), ..FollowState::default() }).expect("seed state");
        let says = |at: u64| status(&s, at).expect("status")["says"].as_str().unwrap_or_default().to_owned();
        place(NOW - 45);
        let fresh = says(NOW);
        assert!(fresh.contains(&format!("rehearsing {} beside {}", short(TIP), short(LIVE))), "{fresh}");
        assert!(fresh.contains("started") && fresh.contains("45s ago") && fresh.contains("staged"), "{fresh}");
        assert!(fresh.contains("proof not started"), "{fresh}");
        // The word the owner reads before he moves the switch: the record's own end, never the state's `settled`, which
        // stands for a pass, a red and no result alike.
        let record = s.estate_root.join(release_follow_proof::RECORD);
        let proofing = |started: u64, settled: bool| release_follow_proof::ReleaseProof { release: TIP.to_owned(), started, settled, ..Default::default() };
        let settled = |proof: release_follow_proof::ReleaseProof| save_state(&s.estate_root.join("follow-state.json"), &FollowState {
            rehearsal: Some(Rehearsal { sha: TIP.to_owned(), beside: LIVE.to_owned(), at: NOW - 45, staged: true }), release_proof: proof, ..FollowState::default() }).expect("seed state");
        let line = |started: u64, rows: &[(&'static str, u64)]| {
            settled(proofing(started, false));
            let body: String = rows.iter().map(|(end, at)| serde_json::json!({"release": TIP, "at": at, "exit": 1, "job": "job_abc123", "end": end}).to_string() + "\n").collect();
            std::fs::write(&record, body).unwrap();
            says(NOW)
        };
        // Settled stands for a pass, a red and no result alike, so each of the four has to read differently.
        assert!(line(NOW - 30, &[("pass", NOW - 30)]).contains("proof pass (job_abc123)"), "{}", says(NOW));
        assert!(line(NOW - 30, &[("red", NOW - 30)]).contains("proof red (job_abc123)"), "{}", says(NOW));
        assert!(line(NOW - 30, &[("none", NOW - 30)]).contains("proof none (job_abc123)"), "{}", says(NOW));
        // A "none" proof is retried once: during that retry the first run's row is still in the record, and reading it
        // names the dead run while the retry is live. The line reads from the run the state names.
        assert!(line(NOW - 10, &[("none", NOW - 30)]).contains("proof running"), "the retry names the dead run: {}", says(NOW));
        assert!(line(NOW - 10, &[("none", NOW - 30), ("red", NOW - 5)]).contains("proof red (job_abc123)"), "the retry's own row: {}", says(NOW));
        std::fs::remove_file(&record).unwrap();
        settled(proofing(NOW - 30, false));
        assert!(says(NOW).contains("proof running"), "{}", says(NOW));
        settled(proofing(NOW - 30, true));
        assert!(says(NOW).contains("proof left no result"), "{}", says(NOW));
        place(NOW - 7200);
        assert!(says(NOW).contains("started"), "the last second of the time is still the rehearsal");
        place(NOW - 7201);
        assert!(!says(NOW).contains("rehearsing"), "an older rehearsal names nothing: {}", says(NOW));
        std::fs::remove_dir_all(s.estate_root.join("not-without")).unwrap();
        place(NOW - 45);
        assert!(!says(NOW).contains("rehearsing"), "no row holds the switch: {}", says(NOW));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// danger: release: what its own tests found broken goes to everybody.
    #[test]
    fn a_release_whose_own_tests_went_red_does_not_go_live() {
        struct MainHost { inner: PrebuildHost }
        impl Host for MainHost {
            fn run(&mut self, argv: &[String], cwd: &Path) -> (i32, String) {
                if argv.iter().any(|a| a == "--first-parent") && argv.iter().any(|a| a == "--reverse") { return (0, format!("{TIP}\n")); }
                self.inner.run(argv, cwd)
            }
            fn sleep(&mut self, _: u64) {}
            front_process!(inner);
        }
        // How many tests fail on the tip, whether they did on the live release already, and what comes of it.
        for (fails, before, stops) in [(5, false, true), (4, false, false), (5, true, false)] {
            let root = test_dir();
            let log = root.join("toy.jsonl");
            let place = |c: &str, p: &str| serde_json::json!({"commit": c, "tree": c, "parent": p});
            let landed = |c: &str, p: &str| serde_json::json!({"landed": {"change": c, "author": "a", "place": place(c, p), "touched": {"paths": [], "parts": []}, "chosen": [], "asked_at_ms": 1}});
            let ran = |n: usize, c: &str, p: &str, ok: bool| serde_json::json!({"answered": {"check": {"test": ["part", "suite", format!("t{n}")]}, "place": place(c, p),
                "answer": if ok { "passed" } else { "failed" }, "runner": "r", "job": "j", "started_ms": 1, "ended_ms": 2, "core_ms": 1}});
            let rows: Vec<serde_json::Value> = std::iter::once(landed(LIVE, OLD)).chain((0..5).map(|n| ran(n, LIVE, OLD, !before)))
                .chain([landed(TIP, LIVE)]).chain((0..5).map(|n| ran(n, TIP, LIVE, n >= fails))).collect();
            let text: String = rows.iter().enumerate().map(|(n, e)| format!("{}\n", serde_json::json!({"seq": n + 1, "at_ms": NOW * 1000, "event": e}))).collect();
            let s = ReleaseFollowerSettings { land_settings: toy_landing(&root, &log), ..watched(&root) };
            std::fs::write(&log, text).unwrap();
            let mut host = MainHost { inner: PrebuildHost { tip: TIP, ..PrebuildHost::new(LIVE) } };
            assert_eq!(red_in(&s, &mut host, LIVE, TIP).is_some(), stops, "{fails} red, before {before}");
            save_state(&s.estate_root.join("follow-state.json"), &FollowState { prebuild: Some(Prebuild { sha: TIP.to_owned(), job: None, at: NOW, watched: LIVE.to_owned() }), ..FollowState::default() }).expect("seed state");
            let said = run_tick(&s, &mut host, NOW).unwrap_or_else(|e| e);
            assert_eq!(said.contains("is not put live: 5 tests went red"), stops, "{fails} red, before {before}: {said}");
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    /// danger: release: one bad hour on main shuts the way for everything that landed before it, and nobody is told.
    #[test]
    fn a_tip_kept_back_for_reds_leaves_the_way_to_an_older_commit_and_two_in_a_row_are_told_once() {
        const MID: &str = "6666666666666666666666666666666666666666";
        struct MainHost { inner: PrebuildHost }
        impl Host for MainHost {
            fn run(&mut self, argv: &[String], cwd: &Path) -> (i32, String) {
                if argv.iter().any(|a| a == "--first-parent") && argv.iter().any(|a| a == "--reverse") {
                    return (0, if argv.last().is_some_and(|a| a.ends_with(MID)) { format!("{MID}\n") } else { format!("{MID}\n{TIP}\n") });
                }
                self.inner.run(argv, cwd)
            }
            fn sleep(&mut self, _: u64) {}
            front_process!(inner);
        }
        // The commit the tests went red on, how many, whether that commit brought them itself, whether the middle one was
        // tried, how many are asked, and what is taken.
        for (broke, reds, own, tried, heads, takes) in [(TIP, 5, false, false, 40, Some(MID)), (MID, 5, false, false, 40, None), (TIP, 5, false, true, 40, None),
            (TIP, 5, false, false, 0, None), (TIP, 1, true, false, 40, Some(MID)), (MID, 1, true, false, 40, None), (MID, 1, false, false, 40, Some(TIP))] {
            let root = test_dir();
            let log = root.join("toy.jsonl");
            let place = |c: &str, p: &str| serde_json::json!({"commit": c, "tree": c, "parent": p});
            let landed = |c: &str, p: &str| serde_json::json!({"landed": {"change": c, "author": "a", "place": place(c, p), "touched": {"paths": [], "parts": []}, "chosen": [], "asked_at_ms": 1}});
            let ran = |n: usize, c: &str, p: &str, ok: bool| serde_json::json!({"answered": {"check": {"test": ["part", "suite", format!("t{n}")]}, "place": place(c, p),
                "answer": if ok { "passed" } else { "failed" }, "runner": "r", "job": "j", "started_ms": 1, "ended_ms": 2, "core_ms": 1}});
            // Every test there is, and what the commit brings: all of them where it brings its own, or one that was there.
            let listed = |c: &str, p: &str, from: usize, to: usize| serde_json::json!({"listed": {"place": place(c, p), "reads": (from..to).map(|n| serde_json::json!([["part", "suite", format!("t{n}")], null])).collect::<Vec<_>>()}});
            let new = |c: &str| if own && broke == c { (0, reds) } else { (9, 10) };
            let rows: Vec<serde_json::Value> = [listed(LIVE, OLD, if own { 9 } else { 0 }, 10), landed(LIVE, OLD), landed(MID, LIVE), listed(MID, LIVE, new(MID).0, new(MID).1)].into_iter()
                .chain((0..reds).filter(|_| broke == MID || !own).map(|n| ran(n, MID, LIVE, broke != MID)))
                .chain([landed(TIP, MID), listed(TIP, MID, new(TIP).0, new(TIP).1)]).chain((0..reds).map(|n| ran(n, TIP, MID, false))).collect();
            let text: String = rows.iter().enumerate().map(|(n, e)| format!("{}\n", serde_json::json!({"seq": n + 1, "at_ms": NOW * 1000, "event": e}))).collect();
            let s = ReleaseFollowerSettings { land_settings: toy_landing(&root, &log), stop_reds_heads: heads, ..watched(&root) };
            std::fs::write(&log, text).unwrap();
            let path = s.estate_root.join("follow-state.json");
            save_state(&path, &FollowState { tried: if tried { [MID.to_owned()].into() } else { BTreeSet::new() }, ..FollowState::default() }).expect("seed state");
            let mut host = MainHost { inner: PrebuildHost::new(TIP) };
            let mut told = Vec::new();
            for tick in 0..3 {
                let said = run_tick(&s, &mut host, NOW + tick * TICK_S).unwrap_or_else(|e| e);
                let state = load_state(&path).unwrap();
                let picked = state.last_follow_decision.as_ref().and_then(|d| d["candidate"].as_str()).map(str::to_owned);
                assert_eq!(picked.as_deref(), Some(takes.unwrap_or(TIP)), "{broke} own {own} tried {tried} heads {heads}: {said}");
                let why = if own { "1 tests that came with it are red and never passed" } else { "5 tests went red" };
                assert_eq!(said.starts_with(&format!("yield: {} is not put live: {why}", short(TIP))), takes.is_none(), "{said}");
                told.push(state.owed_pages.keys().filter(|k| k.starts_with(RED_KEY)).count());
            }
            assert_eq!(told, if takes.is_none() { [0, 1, 1] } else { [0; 3] }, "{broke} tried {tried} heads {heads}");
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    // danger: release: first acceptance is neither the latest replay nor a lag sample.
    #[test]
    fn landed_to_live_uses_the_verified_gate_and_first_parent_landings_once() {
        let root = test_dir();
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let run = |args: &[&str]| git(&mut RealGit, &repo, args).unwrap();
        run(&["init", "-q", "-b", "main", "."]);
        let commit = |name: &str| {
            run(&["-c", "user.name=t", "-c", "user.email=t@example.invalid", "commit", "-q", "--allow-empty", "-m", name]);
            run(&["rev-parse", "HEAD"])
        };
        let base = commit("base");
        run(&["checkout", "-q", "-b", "side"]);
        let side = commit("side");
        run(&["checkout", "-q", "main"]);
        let middle = commit("middle");
        run(&["-c", "user.name=t", "-c", "user.email=t@example.invalid", "merge", "-q", "--no-edit", "side"]);
        let tip = run(&["rev-parse", "HEAD"]);
        let waiting = commit("still waiting");
        let unknown = commit("no landing row");
        run(&["update-ref", "refs/remotes/origin/main", &unknown]);
        let mut s = make_settings(&root, &base);
        let log = root.join("land/toy.jsonl");
        s.land_settings = toy_landing(&root, &log);
        let land = |sha: &str, at: u64| serde_json::json!({"at_ms": at, "event": {"landed": {"place": {"commit": sha}}}}).to_string();
        write_file(&log, &land(&middle, 100123));
        let mut state = FollowState::default();
        let _ = release_lag(&s, &mut RealGit, &mut state, FollowFact::Wait { why: None }, 110, 110);
        assert_eq!(state.pending_land_ms[&middle], 100123);
        // Middle rotates out; tip lands between samples.
        write_file(&log, &[land(&side, 90000), land(&tip, 110000), land(&tip, 111000), land(&waiting, 120500)].join("\n"));
        let path = s.front_state_root.join("serve-phase.json");
        let mut first = FrontIdentity { pid: 10, start_ticks: 100, boot_id: "boot".into(), restarts: 0 };
        write_file(&path, &serde_json::json!({"phase":"ready", "pid":10, "boot_id":"boot", "start_ticks":100, "since":124, "accepted_at":121.125}).to_string());
        let at = accepted_at(&path, &first, 120, 125);
        assert_eq!(at, Some(121.125));
        first.start_ticks += 1;
        assert_eq!(accepted_at(&path, &first, 120, 125), None);
        first.start_ticks -= 1;
        first.boot_id.clear();
        assert_eq!(accepted_at(&path, &first, 120, 125), None);
        state.acceptance = Some((base.clone(), tip.clone(), 120, at));
        let checkpoint = root.join("checkpoint");
        save_state(&checkpoint, &state).unwrap();
        state = load_state(&checkpoint).unwrap();
        record_acceptance(&s, &mut RealGit, &mut state);
        assert!(state.lag.as_ref().unwrap().get("pending_lands").is_none());
        state.acceptance = Some((base, tip.clone(), 420, Some(421.0)));
        record_acceptance(&s, &mut RealGit, &mut state);
        assert_eq!(state.landed_to_live.len(), 2);
        assert_eq!(state.landed_to_live[&middle], (100.123, 121.125));
        assert_eq!(state.landed_to_live[&tip], (110.0, 121.125));
        assert_eq!(state.landed_to_live_missing, 0);
        // The drop-in is back on base: the pager sees four commits, the meter only two.
        let (lag, _lock) = lag_reading(&s, &mut RealGit, &state, 500, 500).unwrap();
        assert_eq!(lag.behind, 4);
        assert_eq!(lag.pending_lands, BTreeMap::from([(waiting, 120500)]));
        assert_eq!(lag.pending_unknown, 1);
        state.acceptance = Some((tip, unknown, 500, None));
        record_acceptance(&s, &mut RealGit, &mut state);
        assert_eq!(state.landed_to_live_missing, 2);
        let _ = std::fs::remove_dir_all(&root);
    }

    // danger: release: optional observations must never gate a flip, even after a bad write.
    #[test]
    fn landed_to_live_is_optional_on_read_and_explicit_on_write() {
        for old in [serde_json::json!({}), serde_json::json!({
            "landed_to_live": {"broken": 0}, "landed_to_live_missing": "?", "acceptance": false
        })] {
            let state: FollowState = serde_json::from_value(old).unwrap();
            let disk = serde_json::to_value(state).unwrap();
            assert_eq!(disk["landed_to_live"], serde_json::json!({}));
            assert_eq!(disk["landed_to_live_missing"], 0);
        }
    }

    // danger: release: release_follower::arrivals drops compact catalog-indexed Landed rows when chosen holds integer indices
    #[test]
    fn arrivals_reads_mixed_legacy_and_compact_landed_rows() {
        use fleetd_land::kinds::{Answer, ChangeId, Check, Landed, Oid, Place, Proof, TestId};
        use fleetd_land::log::{Entry, Event, Log, Rows};

        let root = test_dir();
        let log_path = root.join("toy.jsonl");
        let settings_path = toy_landing(&root, &log_path);

        let oid = |c: char| Oid::try_from(c.to_string().repeat(40)).unwrap();
        let place = |c: char, p: char| Place { commit: oid(c), tree: oid(c), parent: oid(p) };
        let t1 = TestId::try_from(["crate-a".to_string(), "suite".into(), "a_one".into()]).unwrap();
        let t2 = TestId::try_from(["crate-a".to_string(), "suite".into(), "a_two".into()]).unwrap();

        // Write legacy rows first (inline TestId in chosen).
        let legacy = [
            Entry::new(1, 1_798_000_100_000, Event::Listed { place: place('1', 'a'), reads: vec![(t1.clone(), Some("d1".into())), (t2.clone(), Some("d2".into()))], guards: vec![], gone: vec![] }),
            Entry::new(2, 1_798_000_200_000, Event::Landed(Landed { chosen: vec![t1.clone()], ..Landed::plain(ChangeId("lane/legacy".into()), "a".into(), place('1', 'a'), 1_798_000_150_000) })),
        ];
        let mut raw = String::new();
        for e in &legacy {
            raw.push_str(&serde_json::to_string(e).unwrap());
            raw.push('\n');
        }
        std::fs::write(&log_path, raw).unwrap();

        // Append compact rows via default Rows::open (integer catalog indices in chosen + passed_batch).
        {
            let log = Rows::open(&log_path).unwrap();
            log.append_all(
                1_798_000_300_000,
                vec![
                    Event::Landed(Landed { chosen: vec![t2.clone(), t1.clone()], ..Landed::plain(ChangeId("lane/compact".into()), "b".into(), place('2', '1'), 1_798_000_250_000) }),
                    Event::Answered(Proof { check: Check::Test(t1.clone()), place: place('2', '1'), answer: Answer::Passed, inputs: Some("d1".into()), runner: "box".into(), job: "j2".into(), started_ms: 1_798_000_300_000, ended_ms: 1_798_000_300_100, core_ms: 10 , tests_ms: 0}),
                    Event::Answered(Proof { check: Check::Test(t2.clone()), place: place('2', '1'), answer: Answer::Passed, inputs: Some("d2".into()), runner: "box".into(), job: "j2".into(), started_ms: 1_798_000_300_000, ended_ms: 1_798_000_300_100, core_ms: 10 , tests_ms: 0}),
                ],
            )
            .unwrap();
        }
        let disk = std::fs::read_to_string(&log_path).unwrap();
        assert!(disk.contains("\"chosen\":[1,0]"), "compact landed row must carry catalog indices: {disk}");
        assert!(disk.contains("\"passed_batch\""), "fixture must include passed_batch: {disk}");

        let s1 = "1".repeat(40);
        let s2 = "2".repeat(40);
        let pending: BTreeSet<&str> = [s1.as_str(), s2.as_str()].into();
        let got = arrivals(&landing_times(&settings_path, &pending, ARRIVALS_TAIL), 1_798_000_500);
        assert_eq!(got.get(&s1), Some(&1_798_000_200), "legacy landed row missed: {got:?}");
        assert_eq!(got.get(&s2), Some(&1_798_000_300), "compact landed row missed: {got:?}");

        let _ = std::fs::remove_dir_all(&root);
    }
}
