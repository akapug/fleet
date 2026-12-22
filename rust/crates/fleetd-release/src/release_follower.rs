//! The land driver follows too (release_follow_repin.rs): when the live release ships another scripts/land than the resident driver runs, its
//! own `scripts/land --handover` moves the lock to it (`release.follow.land_repin`).

use fleetd_infra::fs::InheritedLock;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use crate::release_follow_rehearse::{self, RevertRehearsal, RevertRehearsalSettings};
use crate::release_follow_repin::{self, LandRepin, LandRepinSettings};
use crate::release_follow_watch::{self, Baseline, Sample, Verdict, Watch, WatchOutcome, WatchSettings};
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
    /// overnight window (23:00-02:00). A cure (now_priorities land, break glass) passes it, as it passes quiet_s
    /// and min_interval_s; a flip already in progress is never killed — the window gates only the decision to
    /// start one. An unparseable end reads as no window, never as midnight.
    #[serde(default)]
    pub quiet_start: String,
    #[serde(default)]
    pub quiet_end: String,
    pub canary_s: u64,
    /// The land door's outcome ledger (`release.follow.land_runs`) and the priorities whose pushed lands skip quiet_s
    /// and min_interval_s (`release.follow.now_priorities`).
    pub land_runs: PathBuf,
    pub now_priorities: Vec<String>,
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
    /// Shared by the end-of-tick check and the build-wait timer (releaselag.rs; fab catalog `release.lag_*`).
    #[serde(default)]
    pub lag: LagPage,
    /// While the post-flip watch holds an ordinary follow, submit the current main tip's fab release build as a cache
    /// (no stage, no swap, no link move, no canary; `quiet_s` and `min_interval_s` still hold the flip itself) so the
    /// flip after the watch replays a finished build (`release.follow.prebuild_during_watch`).
    #[serde(default = "prebuild_default")]
    pub prebuild_during_watch: bool,
    /// The fleet global dir whose seat config the release selected by every green flip converges with its own binary
    /// ([`converge_homes`]: hook rows, agy's shared hooks file, skills links, role recipes, guides and harness keys); None
    /// converges nothing.
    #[serde(default)]
    pub hook_homes: Option<PathBuf>,
    /// The land driver's step (`release.follow.land_repin*`, crate::release_follow_repin); off when absent.
    #[serde(default = "LandRepinSettings::off")]
    pub land_repin: LandRepinSettings,
    /// The revert rehearsal of the live release (`release.follow.revert_rehearsal`, crate::release_follow_rehearse); off when absent.
    #[serde(default = "RevertRehearsalSettings::off")]
    pub revert_rehearsal: RevertRehearsalSettings,
    #[serde(default)]
    pub fab_home: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LagPage {
    pub seat: String,
    pub page_after_s: u64,
    pub page_after_commits: u64,
    pub escalate_x: f64,
}

impl LagPage {
    pub const DEFAULT_PAGE_AFTER_S: u64 = 1200;
    pub const DEFAULT_PAGE_AFTER_COMMITS: u64 = 30;
    pub const DEFAULT_ESCALATE_X: f64 = 2.0;

    pub fn settings(&self, s: &ReleaseFollowerSettings) -> crate::releaselag::LagSettings {
        crate::releaselag::LagSettings {
            lag_page_after_secs: self.page_after_s, lag_keeper_pass_secs: 0,
            min_interval_secs: s.min_interval_s.max(s.quiet_s), follower_tick_secs: TICK_S,
            lag_page_after_commits: self.page_after_commits,
        }
    }
}

impl Default for LagPage {
    fn default() -> Self {
        Self { seat: String::new(), page_after_s: Self::DEFAULT_PAGE_AFTER_S, page_after_commits: Self::DEFAULT_PAGE_AFTER_COMMITS, escalate_x: Self::DEFAULT_ESCALATE_X }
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
    let num = |k: &str, d: u64| fab_setting(fab_home, global, k).and_then(|v| v.as_u64()).unwrap_or(d);
    LagPage {
        seat: fab_setting(fab_home, global, "release.lag_page_seat").and_then(|v| v.as_str().map(|t| t.trim().to_owned())).unwrap_or_default(),
        page_after_s: num("release.lag_page_after_s", d.page_after_s),
        page_after_commits: num("release.lag_page_after_commits", d.page_after_commits),
        escalate_x: fab_setting(fab_home, global, "release.lag_escalate_x").and_then(|v| v.as_f64()).filter(|x| x.is_finite()).unwrap_or(d.escalate_x),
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
        crate::release_follower_build::BuildAsk { min_core_speed: self.build_min_core_speed, min_cores: self.build_min_cores, strict: &self.build_strict, priority: &self.build_priority }
    }
}
fn default_build_min_core_speed() -> f64 { BUILD_MIN_CORE_SPEED_DEFAULT }
fn prebuild_default() -> bool { true }

pub const LIVE_LINK: &str = "live";

/// Whether a green flip re-renders the installed route timer fragments.
pub const ROUTE_UNITS_KEY: &str = "release.follow.route_units";

pub const ESTATE_ROOT_KEY: &str = "release.follow.estate_root";
pub(crate) const ESTATE_ROOT_LEGACY_KEY: &str = "release.follow.estate_root";
pub const ESTATE_ROOT_DEFAULT: &str = "{global}/artifacts/fleet/runtime";

pub const BUILD_MIN_CORE_SPEED_KEY: &str = "release.build_min_core_speed";
pub const BUILD_MIN_CORE_SPEED_DEFAULT: f64 = 0.3;

pub fn build_min_core_speed(fab_home: Option<&Path>, global: &Path) -> f64 {
    fab_setting(fab_home, global, BUILD_MIN_CORE_SPEED_KEY)
        .and_then(|v| v.as_f64())
        .filter(|x| x.is_finite() && *x >= 0.0)
        .unwrap_or(BUILD_MIN_CORE_SPEED_DEFAULT)
}

const RENDER_TIMEOUT_KEY: &str = "deploy.render_timeout_s";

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

pub fn expand(raw: &str, global: &Path) -> PathBuf {
    let fleet = global.parent().unwrap_or(global);
    let text = raw.replace("{global}", &global.to_string_lossy()).replace("{fleet}", &fleet.to_string_lossy());
    match (text.strip_prefix('~'), std::env::var_os("HOME")) {
        (Some(rest), Some(home)) if rest.is_empty() || rest.starts_with('/') => PathBuf::from(format!("{}{rest}", home.to_string_lossy())),
        _ => PathBuf::from(text),
    }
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
    let timer_unit = format!("{UNIT_BASE}.timer");
    let lag_timer = format!("{LAG_UNIT_BASE}.timer");
    let (follow_service, lag_service) = (format!("{UNIT_BASE}.service"), format!("{LAG_UNIT_BASE}.service"));
    // The services are enabled without --now: that links their alias names and starts no tick.
    for words in [vec!["systemctl", "--user", "daemon-reload"], vec!["systemctl", "--user", "enable", "--now", timer_unit.as_str(), lag_timer.as_str()],
        vec!["systemctl", "--user", "enable", follow_service.as_str(), lag_service.as_str()]] {
        ok(host, &words, &s.unit_dir).map_err(|e| format!("{}: {e}", words.join(" ")))?;
    }
    point_live(&s.estate_root, &sha)?;
    Ok(format!("release follow channel installed from {} ({timer_unit} and {lag_timer} enabled); live -> {}", want.display(), short(&sha)))
}

/// Point `<estate>/live` at `releases/<sha>` (a new link renamed over the old, never a gap).
pub fn point_live(estate_root: &Path, sha: &str) -> Result<(), String> {
    let tmp = estate_root.join(format!(".{LIVE_LINK}.{}", std::process::id()));
    if std::fs::symlink_metadata(&tmp).is_ok() { std::fs::remove_file(&tmp).map_err(|e| format!("{}: {e}", tmp.display()))?; }
    std::os::unix::fs::symlink(format!("releases/{sha}"), &tmp).map_err(|e| format!("{}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, estate_root.join(LIVE_LINK)).map_err(|e| format!("{}/{LIVE_LINK}: {e}", estate_root.display()))
}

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
        return Ok(());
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

/// The follower's own unit, ticked by its timer.
pub const UNIT_BASE: &str = "fleet-release-follow";

/// The follower timer's period (OnUnitActiveSec in [`render_units`]): one tick of the release-lag page's own wait.
pub const TICK_S: u64 = 300;

/// Unit prefix for the transient one-shot wake timer that fires right when a watch or short hold ends.
pub const WAKE_UNIT_PREFIX: &str = "fleet-release-follow-wake";

/// The `systemd-run` command that schedules a one-shot wake of the follower `delay_s` seconds from now.
pub fn wake_argv(delay_s: u64, unit: &str) -> Vec<String> {
    [
        "systemd-run", "--user", "--quiet", "--collect",
        "--slice=fleet.slice",
        &format!("--unit={unit}"),
        &format!("--on-active={delay_s}s"),
        "--timer-property=AccuracySec=1s",
        "--",
        "systemctl", "--user", "start", "--no-block", &format!("{UNIT_BASE}.service"),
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
    /// The serving front's `ops.stats` data over its socket (release_follow_watch::dial_stats); a host that dials no front answers none.
    fn front_stats(&mut self, _sock: &Path) -> Result<serde_json::Value, String> { Err("this host dials no front".to_owned()) }
    /// The wall clock in Unix seconds.
    fn now(&mut self) -> u64 {
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
    }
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
}

impl RealHost<'_> {
    fn run_command(&self, argv: &[String], cwd: &Path, lock: Option<&InheritedLock>, limit_s: u64) -> (i32, String) {
        use std::io::Read;
        let Some((first, rest)) = argv.split_first() else { return (-1, "empty argv".to_owned()) };
        let mut command = std::process::Command::new(first);
        command.args(rest).current_dir(cwd).stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
        let child = match lock { Some(lock) => lock.spawn_holding(command), None => command.spawn() };
        let mut child = match child {
            Ok(c) => c,
            Err(e) => return (-1, format!("{first}: {e}")),
        };
        let drain = |r: Option<Box<dyn Read + Send>>| std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut r) = r { let _ = r.read_to_end(&mut buf); }
            buf
        });
        let out = drain(child.stdout.take().map(|r| Box::new(r) as Box<dyn Read + Send>));
        let err = drain(child.stderr.take().map(|r| Box::new(r) as Box<dyn Read + Send>));
        let deadline = std::time::Instant::now() + fleetd_infra::time::safe_duration_secs(limit_s as f64);
        let code = loop {
            match child.try_wait() {
                Ok(Some(st)) => break st.code().unwrap_or(-1),
                Ok(None) if std::time::Instant::now() < deadline => std::thread::sleep(std::time::Duration::from_millis(200)),
                Ok(None) => { let _ = child.kill(); let _ = child.wait(); break -2; }
                Err(_) => break -1,
            }
        };
        let text = format!("{}{}", String::from_utf8_lossy(&out.join().unwrap_or_default()), String::from_utf8_lossy(&err.join().unwrap_or_default()));
        if code == -2 { return (-2, format!("{first}: killed past its {limit_s} s bound; said: {text}")); }
        (code, text)
    }
}

/// What the channel remembers between ticks (`<estate>/follow-state.json`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FollowState {
    #[serde(default)] pub tried: BTreeSet<String>,
    #[serde(default)] pub last_flip_at: Option<u64>,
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
    /// export follow takes the newest release whose watch passed from it, and the lag page reads the live release's pass.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub watch_ends: Vec<release_follow_watch::WatchEnd>,
    /// The record before `watch_ends` (the live release's passed watch, cleared at every flip): read once and folded into
    /// `watch_ends` by load_state, never written.
    #[serde(default, rename = "passed_watch", skip_serializing)]
    pub legacy_passed_watch: Option<(String, u64)>,
    /// Recent successful non-replayed Fab build waits, for a bounded lag allowance.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub build_wait_s: Vec<u64>,
    /// The serving front as the last tick read it: the start of the next flip's pre-flip baseline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample: Option<Sample>,
    /// The fab job of the last release build that did not ship (its failure or its unconfirmed wait), named in the
    /// release-lag page with its node, grant and queue wait; a green flip clears it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_job: Option<String>,
    /// The release-lag reading the last tick ended on (releaselag.rs, its delivery beside it): `status` reads it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lag: Option<serde_json::Value>,
    /// The candidate whose release build was submitted while the watch held its follow
    /// (`release.follow.prebuild_during_watch`): the next ordinary follow can reuse it only if it is still the tip.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prebuild: Option<Prebuild>,
    /// The land driver's step: its tries for the live release and the lander it last saw settled.
    #[serde(default)]
    pub land_repin: LandRepin,
    /// The revert rehearsal's last start on the live release (release_follow_rehearse.rs).
    #[serde(default)]
    pub revert_rehearsal: RevertRehearsal,
    /// Unix timestamp of the currently scheduled one-shot wake timer, so repeated holds never double-arm it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wake_at: Option<u64>,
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision { Hold(String), Follow { sha: String, why: String } }

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Urgency {
    /// An open break-glass intent names the candidate.
    BreakGlass { actor: String },
    /// A pushed land of a `release.follow.now_priorities` priority left `head` on main, in live..candidate.
    Land { priority: String, head: String },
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
    match urgent {
        Some(Urgency::BreakGlass { actor }) => return follow(format!("break glass by {actor}: past {waits}{window}; the build, the certify and the canary still run")),
        Some(Urgency::Land { priority, head }) => return follow(format!("a {priority} land ({}) is in the range: past {waits}{window}, so a cure ships on the next follow", short(head))),
        None => {}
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
    if main_age_s < s.quiet_s { return hold(format!("main {} moved {main_age_s} s ago, under release.follow.quiet_s {}", short(main), s.quiet_s), HoldClock::Left(s.quiet_s - main_age_s)); }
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
    follow(format!("quiet and past release.follow.min_interval_s {}", s.min_interval_s))
}

fn is_sha(text: &str) -> bool { text.len() == 40 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) }

/// The ref a pushed land must name to count: the main the follower follows.
pub const PUSHED_REF: &str = "refs/heads/main";

pub fn repo_id(url: &str) -> String {
    let u = url.trim();
    if u.starts_with("file://") || u.starts_with('/') || u.starts_with("./") || u.starts_with("../") || u.starts_with("repo:") {
        return u.to_owned();
    }
    let (scheme, auth, path) = if let Some((scheme, rest)) = u.split_once("://") {
        let (auth, path) = rest.find('/').map_or((rest, ""), |i| rest.split_at(i));
        (Some(scheme), auth, path.to_owned())
    } else {
        match u.split_once(':') {
            Some((auth, path)) if !auth.contains('/') => (None, auth, format!(":{path}")),
            _ => return u.to_owned(),
        }
    };
    let auth = auth.rsplit('@').next().unwrap_or(auth);
    let scheme = scheme.map(|s| format!("{}://", s.to_ascii_lowercase())).unwrap_or_default();
    format!("{scheme}{}{}", auth.to_ascii_lowercase(), path.trim_end_matches('/'))
}

fn same_repo(a: &str, b: &str) -> bool {
    !a.trim().is_empty() && a == b
}

/// The main commits pushed by a land of one of `priorities`: `land_runs.jsonl` rows (scripts/land) whose outcome is `pushed` and whose typed `pushed` result names `refs/heads/main` and a full sha.
fn pushed_lands(path: &Path, priorities: &[String]) -> Result<Vec<(String, String, String)>, String> {
    let mut out = Vec::new();
    if priorities.is_empty() { return Ok(out); }
    // Stat-keyed (gate-2 read rate): an unchanged ledger answers from the cache, so the follow pass's
    // per-tick priority scan no longer re-reads the whole record. `u64::MAX` keeps read_regular's
    // unbounded whole-file answer; over the cache's per-item budget the read simply is not held.
    let raw = match fleetd_infra::filecache::read_bounded(path, u64::MAX) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
        Err(e) => return Err(format!("land priority unread ({}: {e}), so no land skips the waits", path.display())),
    };
    for line in raw.split(|b| *b == b'\n') {
        let Ok(row) = serde_json::from_slice::<serde_json::Value>(line) else { continue };
        let text = |k: &str| row.get(k).and_then(serde_json::Value::as_str);
        if text("outcome") != Some("pushed") { continue; }
        let Some(priority) = text("priority").filter(|p| priorities.iter().any(|w| w == p)) else { continue };
        let Some(pushed) = row.get("pushed") else { continue };
        let field = |k: &str| pushed.get(k).and_then(serde_json::Value::as_str).unwrap_or_default();
        if field("ref") != PUSHED_REF || !is_sha(field("sha")) { continue; }
        out.push((field("repo").to_owned(), field("sha").to_owned(), priority.to_owned()));
    }
    Ok(out)
}

pub fn breakglass_ledger(s: &ReleaseFollowerSettings) -> PathBuf {
    s.estate_root.join(crate::follow::FollowSettings::DEFAULT_BREAK_GLASS_LEDGER_FILENAME)
}

pub fn record_break_glass(s: &ReleaseFollowerSettings, req: &crate::follow::BreakGlassRequest, now: u64) -> Result<crate::follow::BreakGlassLedgerEntry, String> {
    use crate::follow::{BreakGlassLedgerEntry, BreakGlassPhase, FollowSettings};
    guard_estate(&s.estate_root)?;
    if !is_sha(&req.sha) { return Err(format!("break glass names a full lowercase sha, not {:?}", req.sha)); }
    if req.actor.trim().is_empty() || req.reason.trim().is_empty() { return Err("break glass needs --actor and --reason".to_owned()); }
    let ttl = req.ttl_secs.unwrap_or(s.breakglass_ttl_s);
    if !(FollowSettings::DEFAULT_BREAK_GLASS_MIN_TTL_SECS..=FollowSettings::DEFAULT_BREAK_GLASS_MAX_TTL_SECS).contains(&ttl) {
        return Err(format!("break-glass ttl {ttl} s outside {}..={} s", FollowSettings::DEFAULT_BREAK_GLASS_MIN_TTL_SECS, FollowSettings::DEFAULT_BREAK_GLASS_MAX_TTL_SECS));
    }
    let entry = BreakGlassLedgerEntry {
        ts: now, phase: BreakGlassPhase::Intent, sha: req.sha.clone(), actor: req.actor.clone(), reason: req.reason.clone(),
        ttl_secs: ttl, expires_at: now.saturating_add(ttl), succeeded: None, detail: Some("recorded for the release follow channel".to_owned()),
        extra: req.proof_extra(),
    };
    crate::append_jsonl_line(&breakglass_ledger(s), &entry).map_err(|e| format!("break-glass ledger: {e}"))?;
    Ok(entry)
}

/// The newest open break-glass intent: an intent row unexpired at `now` with no outcome row for its sha written at or after it.
pub fn open_intent(s: &ReleaseFollowerSettings, now: u64) -> Result<Option<crate::follow::BreakGlassLedgerEntry>, String> {
    use crate::follow::{BreakGlassLedgerEntry, BreakGlassPhase};
    let path = breakglass_ledger(s);
    let raw = match fleetd_infra::fs::read_regular(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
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
    Ok(open.into_iter().filter(|i| i.expires_at > now).max_by_key(|i| i.ts))
}

/// Close an intent with the outcome row of the tick that deployed it (or failed to).
fn close_intent(s: &ReleaseFollowerSettings, intent: &crate::follow::BreakGlassLedgerEntry, now: u64, said: &Result<String, String>) -> Result<(), String> {
    let row = crate::follow::BreakGlassLedgerEntry {
        ts: now, phase: crate::follow::BreakGlassPhase::Outcome, succeeded: Some(said.is_ok()),
        detail: Some(match said { Ok(l) | Err(l) => l.clone() }), ..intent.clone()
    };
    crate::append_jsonl_line(&breakglass_ledger(s), &row).map_err(|e| format!("; break-glass outcome not recorded: {e}"))
}

/// What makes this tick's candidate a cure: an open break-glass intent on main's first-parent line ahead of live, else the
/// newest pushed `now_priorities` land in live..tip. -> (the candidate, its urgency, the intent it deploys, a note). One git
/// walk, and only when an intent or a priority land exists; unreadable evidence grants nothing and is said.
#[allow(clippy::type_complexity)]
fn urgency(host: &mut dyn Host, s: &ReleaseFollowerSettings, state: &FollowState, live: &str, settled: &str, tip: &str, now: u64)
    -> Result<(String, Option<Urgency>, Option<crate::follow::BreakGlassLedgerEntry>, String), String> {
    let (intent, mut note) = match open_intent(s, now) { Ok(i) => (i, String::new()), Err(e) => (None, format!("; {e}")) };
    let lands = pushed_lands(&s.land_runs, &s.now_priorities).unwrap_or_else(|e| { note.push_str(&format!("; {e}")); Vec::new() });
    // The destination a land must have pushed to: this repository's origin, the remote every tick fetches main from (read
    // only when a typed priority land exists). Resolved the way the tick fetches origin (same process, same git config) and
    // the way scripts/land resolves its remote (`git ls-remote --get-url`), then compared as a repo_id on both sides.
    let origin = if lands.is_empty() { String::new() } else {
        repo_id(&ok(host, &["git", "-C", &s.repo.display().to_string(), "ls-remote", "--get-url", "origin"], &s.repo)?)
    };
    let heads: std::collections::BTreeMap<String, String> = lands.into_iter().filter(|(repo, _, _)| same_repo(&repo_id(repo), &origin)).map(|(_, sha, p)| (sha, p)).collect();
    if intent.is_none() && heads.is_empty() { return Ok((settled.to_owned(), None, None, note)); }
    let range = git(host, &s.repo, &["rev-list", "--first-parent", &format!("{live}..{tip}")])?;
    let range: Vec<&str> = range.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    if let Some(i) = intent {
        if range.contains(&i.sha.as_str()) && !state.tried.contains(&i.sha) {
            let sha = i.sha.clone();
            return Ok((sha, Some(Urgency::BreakGlass { actor: i.actor.clone() }), Some(i), note));
        }
        note.push_str(&format!("; the break-glass intent for {} is not on main's first-parent line ahead of live, or was tried: not deployed", short(&i.sha)));
    }
    // `range` runs newest first: the first priority land is the newest, and the candidate moves up to it only when it is
    // newer than the settled pick (an older one is already inside live..settled, which then ships at once).
    let Some((at, head)) = range.iter().enumerate().find(|(_, c)| heads.contains_key(**c) && !state.tried.contains(**c)) else {
        return Ok((settled.to_owned(), None, None, note));
    };
    let urgent = Urgency::Land { priority: heads[*head].clone(), head: (*head).to_owned() };
    let candidate = match range.iter().position(|c| *c == settled) { Some(si) if si < at => settled.to_owned(), _ => (*head).to_owned() };
    Ok((candidate, Some(urgent), None, note))
}

fn newer_intent(host: &mut dyn Host, s: &ReleaseFollowerSettings, sha: &str, clock: &TickClock) -> Option<String> {
    let intent = open_intent(s, clock.now()).ok().flatten().filter(|i| i.ts > clock.start() && i.sha != sha)?;
    let (code, _) = host.run(&argv(&["env", "GIT_CONFIG_GLOBAL=/dev/null", "git", "-C", &s.repo.display().to_string(), "merge-base", "--is-ancestor", &intent.sha, sha]), &s.repo);
    (code != 0).then(|| format!("yield: break glass by {} for {} was recorded while this tick built {}, which does not carry it; nothing flipped, and the next tick deploys it", intent.actor, short(&intent.sha), short(sha)))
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
    let summary = unit_pass(s, rel, now)?;
    fenced(host, lock, &["systemctl", "--user", "daemon-reload"], cwd).map_err(|e| format!("follower-unit reload still pending: {e}{summary}"))?;
    Ok(summary)
}

/// The render half of [`publish_units`] and [`flip_units`]: the follower's own units, the route timer fragments and the
/// resident units from `rel`, with the route writer's per-fragment observations. No command runs here, so the release
/// flipped to and the follower that spawned it render the same files.
fn unit_pass(s: &ReleaseFollowerSettings, rel: &Path, now: u64) -> Result<String, String> {
    write_units(s, rel)?;
    let route_units = match &s.route_unit_global {
        None => format!("; route timer fragments: {ROUTE_UNITS_KEY} is off"),
        Some(global) => crate::route_unit_install::refresh(s, rel, global, now, true)
            .unwrap_or_else(|e| format!("; route timer fragments not refreshed: {e}")),
    };
    let resident_units = crate::route_unit_install::refresh_resident_units(s, rel, true)
        .unwrap_or_else(|e| format!("; resident units not refreshed: {e}"));
    let stale_note = rel
        .file_name()
        .and_then(|n| n.to_str())
        .map(|live| crate::route_unit_install::stale_daemons_note(Path::new("/proc"), &s.estate_root, live))
        .unwrap_or_default();
    Ok(format!("{route_units}{resident_units}{stale_note}"))
}

pub fn flip_units(s: &ReleaseFollowerSettings, host: &mut dyn Host, rel: &Path, cwd: &Path, now: u64) -> Result<String, String> {
    let summary = unit_pass(s, rel, now)?;
    let words = ["systemctl", "--user", "daemon-reload"];
    command_result(&words, host.run(&argv(&words), cwd))
        .map_err(|e| format!("follower-unit reload still pending: {e}{summary}"))?;
    Ok(summary)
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
            Some(global) => crate::route_unit_install::refresh(s, &rel, global, now, false)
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
pub fn render_units(release_dir: &Path) -> (String, String) {
    tick_units(release_dir, UNIT_BASE, "run", 7200)
}

const LAG_UNIT_BASE: &str = "fleet-release-lag";

/// The names the follower and lag units also answer to:
/// `Alias=` in the unit's [Install], made a link by `systemctl enable`, which starts nothing. The file keeps its old
/// name, so every reader of the old name is unchanged. Down path: drop the Alias lines, daemon-reload, `reenable` the
/// timers and `disable` the services; that removes the alias links and leaves the timers active.
pub const UNIT_ALIAS: &str = "fleet-release-follow";
const LAG_UNIT_ALIAS: &str = "fleet-release-lag";

fn tick_units(release_dir: &Path, base: &str, verb: &str, timeout: u64) -> (String, String) {
    let rel = release_dir.display();
    let alias = if base == LAG_UNIT_BASE { LAG_UNIT_ALIAS } else { UNIT_ALIAS };
    let service = format!("[Unit]\nDescription={base} for {rel}\n\n[Service]\nType=oneshot\nWorkingDirectory={rel}\nEnvironment=PATH=%h/.local/bin:/usr/local/bin:/usr/bin:/bin\nNice=19\nIOSchedulingClass=idle\nCPUQuota=50%\nSlice=fleet.slice\nMemoryMax=2G\nMemorySwapMax=0\nTimeoutStartSec={timeout}\nExecStart={rel}/bin/fleetd tick release follow {verb} --channel current --timer\n\n[Install]\nAlias={alias}.service\n");
    let timer = format!("[Unit]\nDescription={base} every {TICK_S}s\n\n[Timer]\nOnBootSec=15min\nRandomizedDelaySec=0\nOnUnitActiveSec={TICK_S}s\nUnit={base}.service\n\n[Install]\nWantedBy=timers.target\nAlias={alias}.timer\n");
    (service, timer)
}

fn write_units(s: &ReleaseFollowerSettings, rel: &Path) -> Result<(), String> {
    // The tick always passes the fleet global in hook_homes, even when route timer ownership is off.
    // Only the follower gets the build/deploy budget; lag must still page during a long build.
    let follow = s.hook_homes.as_deref()
        .and_then(|global| fleet_setting(global, "releasefollow.timeout_s"))
        .and_then(|value| value.as_u64().filter(|seconds| *seconds > 0))
        .map_or_else(|| render_units(rel), |seconds| tick_units(rel, UNIT_BASE, "run", seconds));
    for (base, (service, timer)) in [(UNIT_BASE, follow), (LAG_UNIT_BASE, tick_units(rel, LAG_UNIT_BASE, "lag", TICK_S))] {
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

/// Retry a timeout once, before deciding from main. Only the command, exit code and classified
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
    let retry = code != 0 && timed_out(code, &output);
    if retry { (code, output) = host.run(&args, repo); }
    if code != 0 {
        let failure = if timed_out(code, &output) { "timed out" } else { "failed" };
        let again = if retry { " after one timeout retry" } else { "" };
        *fact = FollowFact::Other { name: "error".into(), why: Some(format!(
            "git fetch -q origin main exit {code}: {failure}{again}; lag uses cached origin/main")) };
    }
    command_result(&fetch, (code, output)).map(|_| ())
}

fn git(host: &mut dyn Host, repo: &Path, words: &[&str]) -> Result<String, String> {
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
    /// When the watch that passed on `live` since its last flip was armed: None when no watch on it has passed since.
    fn passed_watch_on(&self, live: &str) -> Option<u64> {
        self.watch_ends.last()
            .filter(|e| e.sha == live && e.outcome == release_follow_watch::WatchOutcome::Passed && self.last_flip_at.is_none_or(|f| e.ended_at >= f))
            .map(|e| e.armed_at)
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
    save_json(path, state)
}

fn save_json(path: &Path, state: &impl Serialize) -> Result<(), String> {
    let body = serde_json::to_vec_pretty(state).map_err(|e| e.to_string())?;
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

fn release_bin(s: &ReleaseFollowerSettings, sha: &str) -> PathBuf {
    s.estate_root.join("releases").join(sha).join("bin/fleetd")
}

fn require_drained(host: &mut dyn Host, front: &FrontIdentity) -> Result<(), String> {
    if host.front_gone(front.pid, front.start_ticks, &front.boot_id)? { return Ok(()); }
    Err(format!("the previous front pid {} has not drained", front.pid))
}

fn rollback_prepared(s: &ReleaseFollowerSettings, host: &mut dyn Host, lock: &InheritedLock, a: &Activation) -> Result<(), String> {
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
    if current != a.prior_drop_in || metadata.permissions().mode() & 0o777 != a.prior_drop_in_mode {
        fleetd_infra::fs::replace_atomic(&drop, &a.prior_drop_in, fleetd_infra::fs::ReplaceOptions { mode: a.prior_drop_in_mode })
            .map_err(|e| format!("restore {}: {e}", drop.display()))?;
    }
    // Put the configuration back independently of whether the previous image is still safe to start.
    if fleetd_infra::crypto::sha256_file(&exe).map_err(|e| format!("{}: {e}", exe.display()))? != a.prior_image {
        return Err(format!("{} no longer holds the previous running image; drop-in restored but manager not reloaded", exe.display()));
    }
    // Even already-restored bytes need a manager reload: the previous tick may have died after the rename.
    fenced(host, lock, &["systemctl", "--user", "daemon-reload"], cwd)?;
    // A reload already delivered to the front can still be building a candidate while the old PID is ready.
    // Restart with group-wide retirement, never a second HUP on that uncertain process. Refuse a unit that cannot drain it.
    if unit_prop(host, &s.front_unit, "KillMode", cwd) != "control-group" {
        return Err("cannot recover an uncertain handover without KillMode=control-group".to_owned());
    }
    fenced(host, lock, &["systemctl", "--user", "restart", "--", &s.front_unit], cwd)?;
    let serving = sample_front(host, s, &exe, cwd)?;
    require_drained(host, &a.before)?;
    if host.running_image(serving.pid)? != a.prior_image || fleetd_infra::fs::read_regular(&drop).ok().as_ref() != Some(&a.prior_drop_in) {
        return Err("restored front or drop-in does not match the recorded preimage".to_owned());
    }
    Ok(())
}

fn resolve_pending(s: &ReleaseFollowerSettings, host: &mut dyn Host, lock: &InheritedLock, state: &mut FollowState, a: &Activation, now: u64) -> Result<String, String> {
    let line = match &a.phase {
        ActivationPhase::Prepared => {
            rollback_prepared(s, host, lock, a).map_err(|e| format!("activation {} still needs rollback: {e}", short(&a.to)))?;
            state.tried.insert(if a.reverts_breached_release { a.from.clone() } else { a.to.clone() });
            format!("recovered: rolled back {} to {}", short(&a.to), short(&a.from))
        }
        ActivationPhase::Committing { ready } => {
            let exe = release_bin(s, &a.to);
            let mut serving = sample_front(host, s, &exe, &s.repo)?;
            require_drained(host, &a.before)?;
            if &serving != ready {
                host.sleep(s.canary_s);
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
            let note = complete_green(s, host, lock, state, a, rel, &s.repo, now)?;
            return Ok(format!("followed: {} -> {}, canary green, pid {}{note}", short(&a.from), short(&a.to), serving.pid));
        }
    };
    save_state(&s.estate_root.join("follow-state.json"), state)?;
    save_json(&activation_path(s), &Option::<Activation>::None)?;
    Ok(line)
}

/// What a hold owes when main's tip is past the candidate: the tip, how many commits it runs ahead, and when the oldest
/// of them (the next candidate) has sat `release.follow.quiet_s`. Empty when the candidate is the tip.
/// -> the note, and the seconds until that next commit settles (None when the candidate is the tip).
fn quiet_wait(host: &mut dyn Host, s: &ReleaseFollowerSettings, candidate: &str, tip: &str, now: u64) -> Result<(String, Option<u64>), String> {
    if candidate == tip { return Ok((String::new(), None)); }
    let ahead = git(host, &s.repo, &["rev-list", "--count", &format!("{candidate}..{tip}")])?;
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

pub fn run_tick(s: &ReleaseFollowerSettings, host: &mut dyn Host, now: u64) -> Result<String, String> {
    guard_estate(&s.estate_root)?;
    let lock = match InheritedLock::try_exclusive(&s.estate_root.join("follow.lock")) {
        Ok(g) => g,
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return Ok(format!("hold: {}", lock_held(&e))),
        Err(e) => return Err(format!("follow.lock: {e}")),
    };
    let state_path = s.estate_root.join("follow-state.json");
    let mut state = load_state(&state_path)?;
    if let Some(pending) = pending_activation(s)? {
        return resolve_pending(s, host, &lock, &mut state, &pending, now);
    }
    let mut fact = FollowFact::Other { name: "error".to_owned(), why: Some("could not determine the next release".to_owned()) };
    let tick_clock = match host.elapsed_clock() {
        Some(extra) => TickClock::new_with(now, Some(extra)),
        None => TickClock::new(now),
    };
    // Only this invocation can earn a repin hold. Two ticks can start in the same wall second;
    // the persisted last forward pick is historical evidence, not this tick's decision.
    // A cure this tick saw (a p0 land in the range, a break-glass intent) drops a repin wait that stands from earlier ticks.
    let (mut ordinary_pick, mut urgent_seen) = (None, false);
    let line = tick(s, host, &lock, &mut state, &state_path, &tick_clock, &mut fact, &mut ordinary_pick, &mut urgent_seen);
    let mut note = release_lag(s, host, &mut state, fact, now);
    // Last, on the release live now: the front is judged before its lander drives a land. A rollback still owed goes first.
    if let (Ok(None), Ok(live)) = (pending_activation(s), front_live_sha(s)) {
        let mut repin = std::mem::take(&mut state.land_repin);
        let ordinary_at = ordinary_pick.filter(|(sha, _)| sha == &live).map(|(_, at)| at);
        let word = release_follow_repin::RepinTick { now: ordinary_at.unwrap_or_else(|| tick_clock.now()), ordinary: ordinary_at.is_some(), urgent: urgent_seen };
        note.push_str(&release_follow_repin::converge(s, host, &mut repin, &live, word, &mut |r| {
            state.land_repin = r.clone();
            save_state(&state_path, &state)
        }));
        state.land_repin = repin;
        // Then the live release's revert rehearsal: started, never waited on; its row is the live revert proof.
        let mut rehearsal = std::mem::take(&mut state.revert_rehearsal);
        note.push_str(&release_follow_rehearse::converge(s, host, &mut rehearsal, &live, tick_clock.now(), &mut |r| {
            state.revert_rehearsal = r.clone();
            save_state(&state_path, &state)
        }));
        state.revert_rehearsal = rehearsal;
    }
    let saved = save_state(&state_path, &state);
    drop(lock);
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
    tick_clock: &TickClock, fact: &mut FollowFact, ordinary_pick: &mut Option<(String, u64)>, urgent_seen: &mut bool) -> Result<String, String> {
    let live = front_live_sha(s)?;
    // One reading of the serving front per tick: the watch on the last green flip judges it first (a release that made the
    // hub unusable goes back before anything else moves), and it opens the next flip's pre-flip baseline.
    let reading = (s.watch.window_s > 0).then(|| front_sample(host, s, &s.scratch));
    let unit_names = state.watch.as_ref().map(|w| w.units.clone()).unwrap_or_default();
    // An empty list still says `sampled 0 units` (a RED line in the tick): the bar is armed and judging nothing.
    let unit_read = (s.watch.window_s > 0 && s.watch.unit_cores_max > 0.0).then(|| {
        if unit_names.is_empty() { Some(std::collections::BTreeMap::new()) } else { read_release_units(host, &unit_names, &s.scratch) }
    }).flatten();
    let (watch_note, reverted) = watch_tick(s, host, lock, state, &live, reading.clone(), unit_read.as_ref(), tick_clock);
    if let Some(line) = reverted {
        // A breach drops the build the watch started: its candidate goes back to being an ordinary pick.
        state.prebuild = None;
        state.wake_at = None;
        *fact = follow_fact(&line, "revert", &live);
        state.last = Some(serde_json::json!({"at": tick_clock.now(), "action": "revert", "live": live, "said": match &line { Ok(l) | Err(l) => l.clone() }}));
        save_state(state_path, state)?;
        return line;
    }
    let opening = reading.and_then(Result::ok);
    let prior = std::mem::replace(&mut state.sample, opening.clone());
    let reconcile_note = reconcile_live_link(host, s, &live).err().map(|e| format!("; {e}")).unwrap_or_default();
    fetch_main(host, &s.repo, fact)?;
    // Every judgement past the fetch reads the clock as it is now, not as the tick's caller handed it.
    let now = tick_clock.now();
    let tip = git(host, &s.repo, &["rev-parse", "origin/main"])?;
    let quiet_before = format!("--before=@{}", now.saturating_sub(s.quiet_s));
    let settled = git(host, &s.repo, &["rev-list", "-1", "--first-parent", &quiet_before, "origin/main"])?;
    let settled = if settled.is_empty() { tip.clone() } else { settled };
    // A cure moves the candidate past the quiet pick: an open break-glass intent, or the newest pushed p0 land.
    let (main, urgent, intent, urgency_note) = urgency(host, s, state, &live, &settled, &tip, now)?;
    *urgent_seen = urgent.is_some();
    // A prebuild is a cache, not release authority. An ancestor can have been reverted on the first-parent
    // path. Even ancestry alone cannot prove its contents survived. Recheck the actual tip against quiet_s.
    let prior_prebuild = state.prebuild.clone();
    let (main, prebuilt_note) = match &prior_prebuild {
        Some(p) if urgent.is_none() && p.sha != tip => {
            // Keep the record while it is also the quiet pick: dropping it on a quiet hold would let
            // the next tick select the reverted SHA as an ordinary follow before the tip settles.
            if state.watch.is_none() && p.sha != main { state.prebuild = None; }
            (tip.clone(), format!("; skipped stale pre-build {} for main {}", short(&p.sha), short(&tip)))
        }
        Some(p) if urgent.is_none() && p.sha == tip && main != tip => {
            // The current tip was already pre-built during the watch: keep tip as the candidate
            // (still rechecked against carries_live and quiet_s below) instead of falling back to an older quiet pick.
            (tip.clone(), String::new())
        }
        _ => (main, String::new()),
    };
    // A first-parent walk can enter a side branch when a land merged main into its tip.
    // Check the final pick (including a cure or replayed pre-build) before any build or flip.
    // The watch's explicit recovery above is deliberately not a forward deployment.
    let (main, ancestry_note) = if carries_live(host, &s.repo, &live, &main)? {
        (main, String::new())
    } else {
        if main == tip || !carries_live(host, &s.repo, &live, &tip)? {
            return Err(format!("main {} does not contain live {}; refusing a rollback", short(&tip), short(&live)));
        }
        state.prebuild.take_if(|p| p.sha == main);
        let note = format!("; skipped {} without live {}; using main {}", short(&main), short(&live), short(&tip));
        (tip.clone(), note)
    };
    let reconcile_note = format!("{urgency_note}{prebuilt_note}{ancestry_note}{reconcile_note}{watch_note}");
    let behind: u64 = git(host, &s.repo, &["rev-list", "--count", &format!("{live}..{main}")])?.parse().map_err(|e| format!("rev-list count: {e}"))?;
    let main_at: u64 = git(host, &s.repo, &["log", "-1", "--format=%ct", &main])?.parse().map_err(|e| format!("commit time: {e}"))?;
    let (decision, clock) = match choose(&live, &main, behind, now.saturating_sub(main_at), now, state, s, urgent.as_ref()) {
        // One release is judged at a time: an ordinary follow waits for the open watch; a cure does not. The current
        // tip's build runs meanwhile as a cache, so the watch and the next build overlap.
        (Decision::Follow { .. }, _) if urgent.is_none() && state.watch.is_some() => {
            // watch_tick kept this live release's watch open. Its next judgement is one tick away, not the
            // whole window (which can exceed quiet_s and min_interval_s). Never extend the original deadline
            // or the failure threshold; a future arm is not evidence of a scheduled wait.
            let clock = state.watch.as_ref().and_then(|w| now.checked_sub(w.armed_at))
                .filter(|&elapsed| elapsed < s.watch.window_s)
                .map_or(HoldClock::Unbounded, |elapsed| HoldClock::Left(TICK_S.min(s.watch.window_s - elapsed)));
            let built = prebuild(s, host, state, &live, &tip, &main, behind, now);
            (Decision::Hold(format!("the watch on {} is open for release.follow.watch_s {} after its flip: one release is judged at a time{built}",
                short(&live), s.watch.window_s)), clock)
        }
        // A build is only a cache, not a flip: while the watch holds the flip anyway, pre-build the current tip as
        // soon as a tick sees it without waiting for quiet_s or min_interval_s (those still hold the flip itself);
        // enabled, carries_live, tried and min_behind still gate the pre-build.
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
            let (waiting, settles_in) = quiet_wait(host, s, &main, &tip, now)?;
            let left = match clock { HoldClock::Unbounded => None, HoldClock::Next => settles_in, HoldClock::Left(l) => Some(l) };
            let wake_note = schedule_hold_wake(s, host, state, &live, &tip, left, now);
            // Any non-urgent hold (settled, quiet_s, min_interval_s, watch_s, quiet window) is ordinary for the live
            // release; choose() checks live == main before urgency, so urgent.is_none() still gates break glass.
            if urgent.is_none() {
                *ordinary_pick = Some((live.clone(), now));
            }
            state.last = Some(serde_json::json!({"at": now, "action": "hold", "live": live, "main": main, "tip": tip, "behind": behind, "why": why}));
            save_state(state_path, state)?;
            // Only the hold itself, never appended command diagnostics, goes into a page.
            let summary = why.split_once(';').map_or(why.as_str(), |(hold, _)| hold);
            *fact = FollowFact::Wait { wait_left_s: left.map(|l| i64::try_from(l).unwrap_or(i64::MAX)), why: Some(summary.to_owned()) };
            return Ok(format!("hold: {why} (release {} behind {behind}){waiting}{wake_note}{reconcile_note}", short(&live)));
        }
    };
    // Record the choice before consuming the pre-build. A later hold replaces `last`, not this evidence.
    let trigger = match &urgent {
        Some(Urgency::Land { priority, head }) => serde_json::json!({"kind": "land", "priority": priority, "head": head}),
        Some(Urgency::BreakGlass { actor }) => serde_json::json!({"kind": "break_glass", "actor": actor,
            "sha": intent.as_ref().map(|i| &i.sha), "at": intent.as_ref().map(|i| i.ts)}),
        None => serde_json::json!({"kind": "ordinary"}),
    };
    state.last_follow_decision = Some(serde_json::json!({
        "at": now, "live": live, "tip": tip, "settled": settled, "candidate": sha, "trigger": trigger, "why": why,
        "prebuild": prior_prebuild, "prebuild_selected": state.prebuild.as_ref().is_some_and(|p| p.sha == sha),
        "prebuild_enabled": s.prebuild_during_watch, "build_min_cores": s.build_min_cores, "build_strict": s.build_strict,
        "build_priority": s.build_priority,
    }));
    if urgent.is_none() {
        *ordinary_pick = Some((sha.clone(), now));
    }
    // A follow takes the pre-build out of the state, so a red build or canary on it never pins the follower to it.
    // A cure (p0 land or break-glass) for another commit also drops and best-effort cancels any superseded watch
    // pre-build before starting the cure's build so it stops sharing Fab cores with the cure.
    let why = match state.prebuild.take_if(|p| p.sha == sha) {
        Some(p) => format!("{why}; pre-built during the watch on {} ({})", short(&p.watched), p.job.as_deref().unwrap_or("already staged")),
        None if urgent.is_some() => match state.prebuild.take() {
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
    let flip = Flip::Follow { opening: opening.as_ref(), prior: prior.as_ref(), build_fact: &mut build_fact };
    let line = follow(s, host, lock, state, &live, &sha, behind, now, tick_clock, flip)
        .map(|l| format!("{l}; {why}{reconcile_note}"))
        .map_err(|l| format!("{l}; {why}{reconcile_note}"));
    // The deploy's outcome row closes the intent it served (a yield leaves it open for the next tick).
    let line = match intent.filter(|_| !matches!(&line, Ok(l) if l.starts_with("yield:"))) {
        Some(i) => match close_intent(s, &i, now, &line) { Ok(()) => line, Err(e) => line.map(|l| format!("{l}{e}")).map_err(|l| format!("{l}{e}")) },
        None => line,
    };
    *fact = build_fact.unwrap_or_else(|| follow_fact(&line, "deploy", &sha));
    state.last = Some(serde_json::json!({"at": now, "action": "follow", "live": live, "candidate": sha, "behind": behind, "said": match &line { Ok(l) => l.clone(), Err(e) => e.clone() }}));
    save_state(state_path, state)?;
    line
}

/// Only exit 1 means a proven non-descendant. Missing history and command errors must hold the release.
fn carries_live(host: &mut dyn Host, repo: &Path, live: &str, candidate: &str) -> Result<bool, String> {
    if !is_sha(live) || !is_sha(candidate) { return Err("cannot check release ancestry without full commit ids".into()); }
    if live == candidate { return Ok(true); }
    let args = argv(&["env", "GIT_CONFIG_GLOBAL=/dev/null", "git", "-C", &repo.display().to_string(), "merge-base", "--is-ancestor", live, candidate]);
    match host.run(&args, repo) {
        (0, _) => Ok(true),
        (1, _) => Ok(false),
        (code, _) => Err(format!("git merge-base --is-ancestor {live} {candidate} exited {code}; no release")),
    }
}

/// While the watch holds an ordinary follow, the current main tip is built as a cache
/// (release.follow.prebuild_during_watch): its release build is submitted detached under the key the follow's own
/// build replays and never waited on, so the watch keeps its tick rhythm and the flip after it replays a finished job.
/// Nothing is staged, swapped or linked: one release is still judged at a time. A build is only a cache, so it does
/// not wait for `quiet_s` or `min_interval_s` — those still hold the flip itself. `enabled`, `carries_live`,
/// `state.tried` and `min_behind` still gate the pre-build; when `origin/main` advances to a newer tip during the
/// watch, the pre-build refreshes to that tip and cancels the superseded Fab job best-effort.
/// -> the note for the hold's line.
#[allow(clippy::too_many_arguments)]
fn prebuild(s: &ReleaseFollowerSettings, host: &mut dyn Host, state: &mut FollowState, live: &str, tip: &str, main: &str, main_behind: u64, now: u64) -> String {
    if !s.enabled || !s.prebuild_during_watch || tip == live || state.tried.contains(tip) {
        return String::new();
    }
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
    if let Some(p) = state.prebuild.as_ref().filter(|p| p.watched == live && p.sha == tip) {
        return format!("; {} pre-built meanwhile ({})", short(&p.sha), p.job.as_deref().unwrap_or("already staged"));
    }
    let superseded = state.prebuild.as_ref().filter(|p| p.watched == live && p.sha != tip).cloned();
    let job = if s.estate_root.join("releases").join(tip).join("bin/fleetd").exists() { None } else {
        let generation = state.build_generation.get(tip).copied().unwrap_or_default();
        match crate::release_follower_build::prebuild(|w, d| host.run(w, d), &s.repo, &s.scratch, tip, s.build_ask(), generation) {
            Ok(job) => Some(job),
            Err(e) => return format!("; the pre-build of {} did not submit ({e}): the next tick submits it again", short(tip)),
        }
    };
    let replaced = match superseded {
        Some(old) => {
            let cancelled = old.job.as_deref()
                .filter(|old_job| job.as_deref() != Some(*old_job))
                .is_some_and(|old_job| crate::release_follower_build::cancel_prebuild(|w, d| host.run(w, d), &s.scratch, old_job));
            let cancel_note = if cancelled { ", old job cancelled" } else { "" };
            format!(" (replacing stale pre-build {}{cancel_note})", short(&old.sha))
        }
        None => String::new(),
    };
    let said = format!("; pre-building {} meanwhile ({}, release.follow.prebuild_during_watch){replaced}", short(tip), job.as_deref().unwrap_or("already staged"));
    state.prebuild = Some(Prebuild { sha: tip.to_owned(), job, at: now, watched: live.to_owned() });
    said
}

/// Compute the one-shot wake `(delay_s, wake_at)` for a hold tick so the follower fires right when
/// the open watch or short hold ends instead of waiting up to `TICK_S` (300 s) for the periodic timer.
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
    if !s.enabled || tip == live || state.tried.contains(tip) {
        return None;
    }
    let remaining = if let Some(w) = &state.watch {
        if s.watch.window_s == 0 || w.sha != live {
            return None;
        }
        w.armed_at.saturating_add(s.watch.window_s).checked_sub(now)?
    } else {
        hold_left?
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
    let unit = format!("{WAKE_UNIT_PREFIX}-{wake_at}");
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
        Ok(l) if l.starts_with("yield:") => FollowFact::Wait { wait_left_s: Some(0), why: Some(l.clone()) },
        Ok(l) => FollowFact::Follow { candidate: Some(candidate.to_owned()), result: "followed".to_owned(), step: None, reason: None, why: Some(l.clone()) },
        Err(e) => {
            let reason = if e.starts_with("env GIT_CONFIG_GLOBAL=/dev/null git ") { "git worktree operation failed" }
                else if e.starts_with("sh scripts/stage-fleetd ") { "release staging failed" }
                else { "see the follower's local diagnostic" };
            FollowFact::Follow { candidate: Some(candidate.to_owned()), result: "failed".to_owned(), step: Some(step.to_owned()), reason: Some(reason.to_owned()), why: None }
        }
    }
}

/// scripts/land answers each ticket with the train head in `detail` (not the lane `tip`).
/// Its first pushed answer dates the train even if several trains landed between polls.
/// Read only a bounded tail before taking the page lock; absent evidence leaves first sight intact.
fn pushed_arrivals(path: &Path, pending: &BTreeSet<&str>, now: i64) -> BTreeMap<String, i64> {
    #[derive(Deserialize)]
    struct Row { outcome: String, detail: String, ts: String }

    let mut arrivals = BTreeMap::<String, i64>::new();
    if pending.is_empty() { return arrivals; }
    // Stat-keyed (gate-2 read rate): same 4 MiB tail, held while the stamp stands; `start > 0` is the
    // old `cut` (the window began inside a record, so its first line is dropped).
    let (raw, start) = match fleetd_infra::filecache::read_tail(path, 4 << 20) {
        Ok(got) => got,
        Err(_) => return arrivals,
    };
    for line in raw.split(|b| *b == b'\n').skip(usize::from(start > 0)) {
        let Ok(row) = serde_json::from_slice::<Row>(line) else { continue };
        if row.outcome != "pushed" { continue; }
        // A baseline comparison or post-crash reconciliation can follow the full SHA.
        let detail = row.detail.strip_suffix(" (reconciled post-crash)").unwrap_or(&row.detail);
        let head = detail.split_once("; ").map_or(detail, |(sha, _)| sha);
        if !pending.contains(head) { continue; }
        let Some(ts) = fleetd_infra::time::UtcTimestamp::parse_utc_seconds(&row.ts) else { continue };
        let at = ts.unix_parts().0;
        if (0..=now).contains(&at) {
            arrivals.entry(head.to_owned()).and_modify(|t| *t = (*t).min(at)).or_insert(at);
        }
    }
    arrivals
}

/// A batch can spend longer than the page threshold in its gate before main moves. Each observation
/// dates the whole batch newly reachable then. Only its tip needs storing: while any of that batch
/// remains unreleased, its tip remains in live..main (including across a partial flip).
struct LagReading { live: String, tip: String, behind: u64, oldest: Option<i64>, newest: Option<i64> }

fn lag_reading(s: &ReleaseFollowerSettings, host: &mut dyn Host, state: &FollowState, now: i64)
    -> Result<(LagReading, fleetd_infra::fs::LockGuard), String> {
    let live = front_live_sha(s)?;
    let tip = git(host, &s.repo, &["rev-parse", "origin/main"])?;
    let range = git(host, &s.repo, &["rev-list", "--first-parent", "--topo-order", &format!("{live}..{tip}")])?;
    let pending: BTreeSet<_> = range.lines().collect();
    if !is_sha(&tip) || pending.iter().any(|sha| !is_sha(sha)) || (!pending.is_empty() && !pending.contains(tip.as_str())) {
        return Err("invalid release lag range".into());
    }
    let mut seen = pushed_arrivals(&s.land_runs, &pending, now);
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
        d["at"].as_i64() == Some(now) || state.last.as_ref().is_some_and(|l| l["action"] == "build" && l["at"] == d["at"])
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
    Ok((LagReading { live, tip, behind: pending.len() as u64, oldest, newest }, lock))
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

// Ten observations give the nearest-rank p90 one outlier of headroom. A cold start grants no invented build time.
const BUILD_HISTORY: usize = 10;

/// Only the independent timer's build checkpoint can spend this allowance. A stale candidate, a different live
/// release or a fabricated future clock must still page. A retry never advances the original watch deadline.
fn build_wait_left(s: &ReleaseFollowerSettings, state: &FollowState, live: &str, tip: &str, now: u64) -> Option<i64> {
    let last = state.last.as_ref()?;
    if !s.enabled || s.watch.window_s == 0 || last["action"] != "build" || last["live"] != live
        || last["candidate"] != tip || state.build_job.as_deref()?.is_empty() { return None; }
    let began = last["at"].as_u64()?;
    let armed = match &state.watch {
        Some(w) if w.sha == live => w.armed_at,
        Some(_) => return None,
        None => state.passed_watch_on(live)?,
    };
    if armed > began || began > now { return None; }
    let mut waits: Vec<_> = state.build_wait_s.iter().rev().take(BUILD_HISTORY).copied().collect();
    waits.sort_unstable();
    let p90 = waits.get((waits.len() * 9).div_ceil(10).saturating_sub(1)).copied().unwrap_or_default();
    let deadline = armed.checked_add(s.watch.window_s)?.checked_add(s.quiet_s)?.checked_add(p90)?;
    let left = deadline.checked_sub(now)?;
    (left > 0).then_some(left.min(TICK_S) as i64)
}

/// A second clock covers the interval the follower cannot: `fab job wait` runs under follow.lock.
/// Only the follower writes follow-state.json. Its completed decisions (including scheduled holds)
/// keep their original facts and page at tick end; a build without watch evidence has no scheduled end.
pub fn run_lag_tick(s: &ReleaseFollowerSettings, host: &mut dyn Host, now: u64) -> Result<String, String> {
    guard_estate(&s.estate_root)?;
    let mut state = load_state(&s.estate_root.join("follow-state.json"))?;
    let Some(last) = state.last.as_ref().filter(|l| l["action"] == "build") else {
        return Ok("no build wait".to_owned());
    };
    let job = state.build_job.as_deref().ok_or("build wait has no job")?;
    let line = format!("waiting for release build {job} of {}", last["candidate"].as_str().unwrap_or("unknown"));
    let fact = FollowFact::Wait { wait_left_s: None, why: Some(line.clone()) };
    let note = release_lag(s, host, &mut state, fact, now);
    let lag = state.lag.ok_or("no release-lag reading")?;
    if lag["state"] == "UNKNOWN" || lag["delivery"] == "undelivered" {
        return Err(format!("{line}: {}", lag["why"]));
    }
    Ok(format!("{line}: {}{note}", lag["state"]))
}

/// When this live release's follower was first allowed to flip: the watch's end plus one tick.
/// None when follow is off, the watch is not mandatory, the arm is still in the future, or this
/// live release has no watch. A future arm is not cover.
fn allowed_after_watch(s: &ReleaseFollowerSettings, state: &FollowState, live: &str, now: u64) -> Option<i64> {
    if !s.enabled || s.watch.window_s == 0 { return None; }
    let armed = match &state.watch {
        Some(w) if w.sha == live => w.armed_at,
        Some(_) => return None,
        None => state.passed_watch_on(live)?,
    };
    if armed > now { return None; }
    i64::try_from(armed.checked_add(s.watch.window_s)?.checked_add(TICK_S)?).ok()
}

/// The three inputs are the settings' own pieces, not the settings whole: every caller passes what it already holds,
/// and the helper stays a name for this lookup rather than another face of the tick's configuration.
fn keeper_record_at(fab_home: Option<&Path>, estate_root: &Path, live: &str) -> Option<crate::releaselag::KeeperRecord> {
    let door = crate::door::DoorSettings::default();
    crate::releaselag::keeper_record_for(fab_home, crate::releaselag::home_repo(estate_root, live, &door).as_deref())
}

/// Both clocks take the same page lock here. Only the follower persists its end-of-tick reading;
/// the independent timer shares only arrival times and episode memory with the follower.
fn release_lag(s: &ReleaseFollowerSettings, host: &mut dyn Host, state: &mut FollowState, facts: FollowFact, now: u64) -> String {
    use crate::releaselag::{evaluate_lag_after_allowance, plan_page, read_page_memory, LagInput, PageMemory, PageStep};
    let now_i = i64::try_from(now).unwrap_or(i64::MAX);
    let (LagReading { live, tip, behind, oldest: arrival, newest }, _page) = match lag_reading(s, host, state, now_i) {
        Ok(r) => r,
        Err(e) => {
            state.lag = Some(serde_json::json!({"state": "UNKNOWN", "why": e, "at": now}));
            return "; release lag deferred: reading unavailable".into();
        }
    };
    let mut facts = facts;
    if let FollowFact::Wait { wait_left_s: left @ None, .. } = &mut facts {
        *left = build_wait_left(s, state, &live, &tip, now);
    }
    let settings = s.lag.settings(s);
    // A build that has missed its own deadline (watch end + quiet + build p90) still pages on the
    // land clock. The watch allowance must not grant that build another release.lag_page_after_s.
    let build_deadline_missed = matches!(facts, FollowFact::Wait { wait_left_s: None, .. })
        && state.last.as_ref().is_some_and(|last| last["action"] == "build");
    let allowed = if build_deadline_missed { None } else { allowed_after_watch(s, state, &live, now) };
    let decided_at = i64::try_from(now).ok();
    let keeper_record = keeper_record_at(s.fab_home.as_deref(), &s.estate_root, &live);
    let input = LagInput {
        live: live.clone(), arrival_at: arrival, newest_at: newest, now: now_i, facts,
        keeper_lock_began: None, keeper_record, decided_at, behind: Some(behind),
    };
    let lag = evaluate_lag_after_allowance(&input, &settings, true, None, allowed);
    let memory = s.estate_root.join(crate::releaselag::LAG_PAGE_NAME);
    let mut record = serde_json::to_value(&lag).unwrap_or_default();
    record["at"] = serde_json::json!(now);
    record["tip"] = serde_json::json!(tip);
    let step = plan_page(&lag, read_page_memory(&memory).as_ref(), now_i, &s.lag.seat, crate::releaselag::escalate_after(s.lag.page_after_s, s.lag.escalate_x));
    let note = match step {
        PageStep::Quiet => { record["delivery"] = "none".into(); String::new() }
        PageStep::NoRecipient => { record["delivery"] = "undelivered".into(); record["why"] = "release.lag_page_seat names no recipient".into(); String::new() }
        PageStep::Held(why) => { record["delivery"] = "held".into(); record["why"] = why.into(); String::new() }
        PageStep::Send { key, episode, escalated, first_at, retry_text } => {
            let text = retry_text.unwrap_or_else(|| {
                let build = state.build_job.as_deref().map(|job| crate::release_follower_build::job_line(|w, d| host.run(w, d), &s.scratch, job)).unwrap_or_default();
                crate::releaselag::render_page(&key, &s.lag.seat, &page_body(s, &lag, &tip, &input.facts, &build, escalated))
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
fn page_body(s: &ReleaseFollowerSettings, lag: &crate::releaselag::LagRecord, tip: &str, facts: &FollowFact, build: &str, escalated: bool) -> String {
    let kind = if lag.state == crate::releaselag::LagState::Stuck { "stuck" } else { "lag" };
    let said = match facts {
        FollowFact::Wait { why: Some(why), .. } => format!("The follower is waiting: {why:.200}. "),
        _ => String::new(), // The cause is already in lag.reason.
    };
    let escalate = crate::releaselag::escalate_after(s.lag.page_after_s, s.lag.escalate_x);
    format!("P0 fleet release {kind}{}: {}. Live release {} is {} commits behind main {} (first-parent count); the oldest unreleased arrival on main is {}s old, the newest {}s (the follower's own wait is {}s; backstops release.lag_page_after_s={} and release.lag_page_after_commits={}). {said}{build}{} Cure the cause and restore a qualified release.",
        if escalated { " (escalated)" } else { "" }, lag.reason.as_deref().unwrap_or(""), short(&lag.release), lag.behind.unwrap_or(0), short(tip),
        lag.age_s, lag.newest_age_s, lag.stuck_after_s, lag.page_after_s, lag.page_after_commits,
        if escalated { "This is this episode's one escalation; it pages again only for a new release or arrival.".to_owned() } else { format!("This is this episode's one page until it outlives {escalate}s.") })
}

pub fn status(s: &ReleaseFollowerSettings) -> Result<serde_json::Value, String> {
    let state = load_state(&s.estate_root.join("follow-state.json"))?;
    let live = front_live_sha(s).ok();
    let (pinned_units, stale_daemons) = match live.as_deref() {
        Some(sha) => {
            let mut exempt: Vec<&str> = crate::route_unit_install::INTENTIONALLY_PINNED_RESIDENTS.to_vec();
            exempt.push(s.front_unit.as_str());
            (
                pinned_release_units(&s.unit_dir, &s.estate_root, sha, &exempt),
                stale_resident_daemons_in(Path::new("/proc"), &s.estate_root, sha),
            )
        }
        None => (Vec::new(), Vec::new()),
    };
    Ok(serde_json::json!({
        "channel": "current", "estate": s.estate_root, "live": live,
        "last_follow_decision": state.last_follow_decision,
        "last": state.last, "last_flip_at": state.last_flip_at, "build_job": state.build_job, "prebuild": state.prebuild, "wake_at": state.wake_at, "release_lag": state.lag, "land_repin": state.land_repin, "revert_rehearsal": state.revert_rehearsal,
        "lag_page": crate::releaselag::read_page_memory(&s.estate_root.join(crate::releaselag::LAG_PAGE_NAME)),
        "lag_settings": s.lag,
        "pinned_release_units": pinned_units,
        "stale_resident_daemons": stale_daemons,
    }))
}

enum Flip<'a> {
    Follow { opening: Option<&'a Sample>, prior: Option<&'a Sample>, build_fact: &'a mut Option<FollowFact> },
    Revert,
}

#[allow(clippy::too_many_arguments)]
fn follow(s: &ReleaseFollowerSettings, host: &mut dyn Host, lock: &InheritedLock, state: &mut FollowState, live: &str, sha: &str, behind: u64, now: u64, clock: &TickClock, flip: Flip<'_>) -> Result<String, String> {
    let wt = s.scratch.join(format!("current-rel-{}", sha.get(..8).unwrap_or(sha)));
    let said = follow_in(s, host, lock, state, live, sha, behind, now, clock, &wt, flip);
    // The candidate's checkout goes on every path, so a red or refused tick leaves no worktree behind.
    if wt.exists() {
        if let Err(e) = git(host, &s.repo, &["worktree", "remove", "--force", &wt.display().to_string()]) {
            return said.map(|l| format!("{l}; worktree left: {e}")).map_err(|l| format!("{l}; worktree left: {e}"));
        }
    }
    said
}

/// The front's main pid (> 0) and restart count, or why they did not read: an unread canary is a red one.
fn front_reading(host: &mut dyn Host, unit: &str, cwd: &Path) -> Result<(u32, u64), String> {
    let pid: u32 = unit_prop(host, unit, "MainPID", cwd).parse().map_err(|e| format!("MainPID unread: {e}"))?;
    if pid == 0 { return Err("MainPID 0: no front runs".to_owned()); }
    let restarts: u64 = unit_prop(host, unit, "NRestarts", cwd).parse().map_err(|e| format!("NRestarts unread: {e}"))?;
    Ok((pid, restarts))
}

/// One reading of the serving front for the watch: systemd's pid, restarts and unit CPU, and the front's own `ops.stats`
/// uptime and calls (only when the process that answered is the one systemd names). An unread pid or restart count fails.
fn front_sample(host: &mut dyn Host, s: &ReleaseFollowerSettings, cwd: &Path) -> Result<Sample, String> {
    let (pid, restarts) = front_reading(host, &s.front_unit, cwd)?;
    let cpu_ns = unit_prop(host, &s.front_unit, "CPUUsageNSec", cwd).parse().ok();
    let data = host.front_stats(&s.hook_sock).ok();
    let stats = data.as_ref().and_then(|d| release_follow_watch::stats_fields(d, pid));
    let answers = data.as_ref().and_then(|d| release_follow_watch::answers_fields(d, pid));
    Ok(Sample { pid, restarts, cpu_ns, up_s: stats.map(|(up, _)| up), calls: stats.and_then(|(_, calls)| calls), answers })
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

/// Judge the armed watch on this tick's reading. -> a note for the tick's line, and the tick's whole answer when it breached.
#[allow(clippy::too_many_arguments)]
fn watch_tick(s: &ReleaseFollowerSettings, host: &mut dyn Host, lock: &InheritedLock, state: &mut FollowState, live: &str, reading: Option<Result<Sample, String>>, units: Option<&std::collections::BTreeMap<String, Option<release_follow_watch::UnitReading>>>, clock: &TickClock) -> (String, Option<Result<String, String>>) {
    let Some(mut w) = state.watch.take() else { return (String::new(), None) };
    let now = clock.now();
    if w.sha != live {
        release_follow_watch::record_end(&mut state.watch_ends, &w, now, WatchOutcome::Cut);
        return (format!("; the watch on {} closed: the front runs {} (a later flip or a hand mint)", short(&w.sha), short(live)), None);
    }
    let Some(read) = reading else {
        release_follow_watch::record_end(&mut state.watch_ends, &w, now, WatchOutcome::Cut);
        return (format!("; the watch on {} closed: release.follow.watch_s is 0", short(&w.sha)), None)
    };
    let (unit_breach, unit_note) = release_follow_watch::judge_units(&mut w, units, now, &s.watch);
    let (answer_breach, answer_note) = match &read { Ok(r) => release_follow_watch::judge_answers(&mut w, r, &s.watch), Err(_) => (None, None) };
    let verdict = release_follow_watch::keep_open(release_follow_watch::judge(&mut w, read, now, &s.watch), &w, units, now, &s.watch);
    // The per-unit cores bar and the front-answer judge revert at any hub load and across any environment change; a
    // front crash or a dark front is judged first, then the release units, then the fronts' own answers.
    let verdict = match (&verdict, answer_breach, unit_breach) {
        (release_follow_watch::Verdict::Breach(_), _, _) => verdict,
        (_, Some(why), _) => release_follow_watch::Verdict::Breach(why),
        (_, _, Some(why)) => release_follow_watch::Verdict::Breach(why),
        _ => verdict,
    };
    match verdict {
        Verdict::Open(line) => {
            let extra = answer_note.map(|n| format!("; {n}")).unwrap_or_default() + &unit_note.map(|n| format!("; {n}")).unwrap_or_default();
            let note = format!("; watch on {}: {line}{extra}", short(&w.sha));
            state.watch = Some(w);
            (note, None)
        }
        Verdict::Passed(line) => {
            release_follow_watch::record_end(&mut state.watch_ends, &w, now, WatchOutcome::Passed);
            let extra = answer_note.map(|n| format!("; {n}")).unwrap_or_default() + &unit_note.map(|n| format!("; {n}")).unwrap_or_default();
            (format!("; watch on {} passed: {line}{extra}", short(&w.sha)), None)
        }
        Verdict::Breach(why) => (String::new(), Some(revert(s, host, lock, state, w, &why, now, clock))),
    }
}

/// The watch's revert arm: the follower's own verified flip (activation journal, fenced front-swap, canary, certify, live,
/// hub entries, units) back onto the previous release; the watched commit is marked tried, so it is never deployed again,
/// and the why is posted to `release.follow.notice_room`. No release is deleted. With
/// `release.follow.watch_revert` off the breach is said and posted, and nothing moves.
#[allow(clippy::too_many_arguments)]
fn revert(s: &ReleaseFollowerSettings, host: &mut dyn Host, lock: &InheritedLock, state: &mut FollowState, w: Watch, why: &str, now: u64, clock: &TickClock) -> Result<String, String> {
    let (cur, prev) = (short(&w.sha).to_owned(), short(&w.previous).to_owned());
    let line = if !s.watch.revert {
        release_follow_watch::record_end(&mut state.watch_ends, &w, now, WatchOutcome::Breached);
        Ok(format!("watch breach on {cur}, not reverted (release.follow.watch_revert off): {why}"))
    } else {
        state.tried.insert(w.sha.clone());
        let flipped = follow(s, host, lock, state, &w.sha, &w.previous, 0, now, clock, Flip::Revert);
        // A break-glass intent recorded meanwhile goes first; the watch stays armed and judges again next tick.
        if let Ok(l) = flipped.as_ref() {
            if l.starts_with("yield:") {
                state.tried.remove(&w.sha);
                let l = format!("{l}; the watch on {cur} breached ({why}) and judges again next tick");
                state.watch = Some(w);
                return Ok(l);
            }
        }
        release_follow_watch::record_end(&mut state.watch_ends, &w, now, WatchOutcome::Breached);
        match flipped {
            Ok(l) => Ok(format!("reverted: {cur} -> {prev}: {why}; {l}")),
            Err(e) => Err(format!("reverted: REVERT FAILED, read the front: {cur} {why}; the flip back to {prev} said: {e}")),
        }
    };
    let text = match &line { Ok(l) | Err(l) => format!("fleet release follow: {l}") };
    // A timer is no seat: the client signs the notice with the key enrolled for the unit this tick runs in. A refusal is
    // said on the line with that unit and, when it is not enrolled, the enrol command; it never fails the revert.
    let words = release_follow_watch::notice_argv(&s.watch, &w.sha, &text);
    let posted = match ok(host, &words.iter().map(String::as_str).collect::<Vec<_>>(), &s.scratch) {
        Ok(_) => format!("; posted to {}", s.watch.notice_room),
        Err(e) => format!("; the notice did not post: {e}{}", release_follow_watch::refusal_note(&s.watch)),
    };
    line.map(|l| format!("{l}{posted}")).map_err(|l| format!("{l}{posted}"))
}

pub fn read_release_units(host: &mut dyn Host, names: &[String], cwd: &Path) -> Option<std::collections::BTreeMap<String, Option<crate::release_follow_watch::UnitReading>>> {
    use std::collections::BTreeMap;
    if names.is_empty() { return Some(BTreeMap::new()); }
    let mut words: Vec<&str> = vec!["systemctl", "--user", "show", "-p", "Id,ActiveState,CPUUsageNSec,InactiveExitTimestampMonotonic", "--"];
    words.extend(names.iter().map(String::as_str));
    let (code, out) = host.run(&argv(&words), cwd);
    if code != 0 { return None; }
    let now_mon = fleetd_infra::time::monotonic_s().ok()?;
    let mut got = BTreeMap::new();
    for block in out.split("\n\n") {
        let fields: BTreeMap<&str, &str> = block.lines().filter_map(|l| l.split_once('=')).collect();
        if fields.get("ActiveState").is_none_or(|s| *s != "active") { continue; }
        // Keep systemd's full unit id (`fleet-fabd.service`): release_unit_names keys the watch's list by unit file name.
        let unit = fields.get("Id").copied().unwrap_or("").trim().to_owned();
        if unit.is_empty() { continue; }
        // An ACTIVE unit whose CPU or start time did not parse is UNKNOWN (None), never a floor of 0: the read did not
        // name its CPU. A unit the show did not list at all is absent (it was not active), which is a unit new now.
        let parsed = match (
            fields.get("CPUUsageNSec").copied().unwrap_or("").trim().parse::<u64>(),
            fields.get("InactiveExitTimestampMonotonic").copied().unwrap_or("").trim().parse::<u64>(),
        ) {
            (Ok(cpu_ns), Ok(start_us)) if start_us > 0 => {
                let up_s = now_mon - start_us as f64 / 1e6;
                (up_s > 0.0).then_some(crate::release_follow_watch::UnitReading { cpu_s: cpu_ns as f64 / 1e9, up_s: up_s as u64 })
            }
            _ => None,
        };
        got.insert(unit, parsed);
    }
    Some(got)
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

fn pinned_client(wt: &Path) -> Result<PathBuf, String> {
    let client = wt.join("go/client");
    if !client.join("go.mod").is_file() {
        return Err(format!("{} holds no go/client/go.mod (the kept client vendored at its pin, 12-11): the follower never stages a release without the kept client", wt.display()));
    }
    Ok(client)
}

/// Reconcile `<rel>/artifact-manifest.json` after staging or before flipping a preexisting release:
/// - Missing manifest: write a verified `door::ArtifactManifest` (`fleet-artifact-content-v1`).
/// - Hand-minted `schema: 1` manifest (from `scripts/stage-fleetd`): verify `commit == sha`, preserve
///   `tree`, `package_version`, `staged_by`, and any explicit `home_repo`, and atomically upgrade to
///   `fleet-artifact-content-v1` with full `record_digests` and `tree_digest`.
/// - Any other preexisting manifest: verify via `door::verify_artifact` and require `report.sha == sha`
///   (refusing tampered trees, symlinks, unknown schemas, and wrong-sha manifests).
fn reconcile_manifest(
    rel: &Path,
    sha: &str,
    default_repo: &Path,
    freshly_staged: bool,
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
                Some(default_repo),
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
                for key in ["tree", "package_version", "staged_by"] {
                    if let Some(val) = doc
                        .get(key)
                        .and_then(serde_json::Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        extra.insert(key.to_owned(), serde_json::Value::String(val.to_owned()));
                    }
                }
                let home_override = doc
                    .get("home_repo")
                    .and_then(serde_json::Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(PathBuf::from);
                let home_repo = home_override.as_deref().unwrap_or(default_repo);
                crate::door::write_staged_manifest(
                    rel,
                    sha,
                    crate::door::Channel::Prod,
                    Some(home_repo),
                    extra,
                    &door_settings,
                    now,
                )
                .map_err(|e| format!("artifact manifest for {}: {e}", rel.display()))?;
                Ok(())
            } else if freshly_staged {
                Err(format!(
                    "artifact manifest for {} has unexpected schema after staging",
                    rel.display()
                ))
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

#[allow(clippy::too_many_arguments)]
fn follow_in(s: &ReleaseFollowerSettings, host: &mut dyn Host, lock: &InheritedLock, state: &mut FollowState, live: &str, sha: &str, behind: u64, now: u64, clock: &TickClock, wt: &Path, flip: Flip<'_>) -> Result<String, String> {
    let rel = s.estate_root.join("releases").join(sha);
    let prev = s.estate_root.join("releases").join(live).join("bin/fleetd");
    if !wt.exists() {
        git(host, &s.repo, &["worktree", "add", "--detach", &wt.display().to_string(), sha])?;
    }
    let freshly_staged = if !rel.join("bin/fleetd").exists() {
        let client = pinned_client(wt)?;
        use crate::release_follower_build::{build, BuildFailure};
        let generation = state.build_generation.get(sha).copied().unwrap_or_default();
        let state_path = s.estate_root.join("follow-state.json");
        let started = std::time::Instant::now();
        let before_wait = |job: &str| {
            state.build_job = Some(job.to_owned());
            state.last = Some(serde_json::json!({"action": "build", "at": now, "live": live, "candidate": sha}));
            state.lag = None;
            save_state(&state_path, state)
        };
        let bin = match build(|words, dir| host.run(words, dir), before_wait, &s.repo, &s.scratch, sha, s.build_ask(), 1, generation) {
            Ok(bin) => {
                // A watch prebuild can replay instantly, which is not a sample of a cold wait.
                let seconds = started.elapsed().as_secs();
                if seconds > 0 && !state.last_follow_decision.as_ref().is_some_and(|d| d["prebuild_selected"] == true) {
                    state.build_wait_s.push(seconds);
                    let excess = state.build_wait_s.len().saturating_sub(BUILD_HISTORY);
                    state.build_wait_s.drain(..excess);
                }
                // The deploy/canary is not an overdue build. Retire the checkpoint before staging.
                state.last = Some(serde_json::json!({"action": "deploy", "at": now, "live": live, "candidate": sha}));
                save_state(&state_path, state)?;
                bin
            },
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
        ok(host, &["sh", "scripts/stage-fleetd", "--client", &client.display().to_string(), &bin.display().to_string(), &rel.display().to_string()], wt)?;
        true
    } else if !rel.join("bin/fleetc").exists() {
        return Err(format!("{} already exists without bin/fleetc (staged without --client)", rel.display()));
    } else {
        false
    };
    reconcile_manifest(&rel, sha, s.repo.as_path(), freshly_staged, now)?;
    require_route_scheduler_guard(s, host, &rel)?;
    // No <release>/fleetd -> bin/fleetd link: a --client release's fleetd/ is its catalog directory, and the front runs
    // bin/fleetd by its full path.
    let baseline = match &flip {
        Flip::Follow { opening, prior, .. } if s.watch.window_s > 0 => pre_flip_baseline(s, host, *opening, *prior),
        _ => None,
    };
    let flip_at = clock.now();
    if let Some(why) = newer_intent(host, s, sha, clock) {
        return Ok(why);
    }
    if unit_prop(host, &s.front_unit, "KillMode", wt) != "control-group" {
        return Err("no verified rollback without KillMode=control-group; nothing flipped".to_owned());
    }
    let before = sample_front(host, s, &prev, wt).map_err(|e| format!("the serving front did not read before the flip, nothing flipped: {e}"))?;
    let (prior_drop_in, _, metadata) = fleetd_infra::fs::read_no_follow_meta(&front_drop_in_path(s), u64::MAX, false)
        .map_err(|e| format!("read prior drop-in: {e}"))?;
    let prior_drop_in_mode = metadata.permissions().mode() & 0o777;
    if drop_in_release(std::str::from_utf8(&prior_drop_in).map_err(|e| e.to_string())?).map(|p| p.join("bin/fleetd")).as_deref() != Some(prev.as_path()) {
        return Err("the previous drop-in does not name the verified serving release".to_owned());
    }
    let prior_image = host.running_image(before.pid)?;
    if prior_image != fleetd_infra::crypto::sha256_file(&prev).map_err(|e| format!("{}: {e}", prev.display()))? {
        return Err("the serving binary differs from its on-disk image; no verified rollback".to_owned());
    }
    // The lock and journal cover the child even if the tick dies; recovery always precedes reconciliation.
    let mut activation = Activation {
        from: live.to_owned(), to: sha.to_owned(), at: flip_at, prior_drop_in, prior_drop_in_mode, prior_image, before,
        reverts_breached_release: matches!(flip, Flip::Revert), watch: None, phase: ActivationPhase::Prepared,
    };
    save_json(&activation_path(s), &activation)?;
    let exe = rel.join("bin/fleetd");
    let swap = fenced(host, lock, &["sh", "scripts/front-swap", "--unit", &s.front_unit, "--state-root", &s.front_state_root.display().to_string(), &exe.display().to_string()], wt);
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
    let verdict = (|| {
        let first = sample_front(host, s, &exe, wt)?;
        require_drained(host, &activation.before)?;
        if first.restarts != activation.before.restarts { return Err("the manager restarted the front during the swap".to_owned()); }
        host.sleep(s.canary_s);
        certify_release(host, &rel, &s.hub_bin_names, &s.hook_sock).map_err(|e| format!("release not certified: {e}"))?;
        if sample_front(host, s, &exe, wt)? != first || front_live_sha(s).ok().as_deref() != Some(sha) {
            return Err("the ready process or configured release changed during the canary".to_owned());
        }
        Ok(first)
    })();
    let ready = match verdict {
        Ok(ready) => ready,
        Err(why) => {
            let rollback = match resolve_pending(s, host, lock, state, &activation, now) {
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
        // A rate for an active unit the read named; None (UNKNOWN) for one it saw active but could not read.
        let unit_floor = floor_read
            .map(|r| r.into_iter().map(|(u, v)| (u, v.filter(|v| v.up_s > 0).map(|v| v.cpu_s / v.up_s as f64))).collect())
            .unwrap_or_default();
        activation.watch = Some(Watch {
            sha: sha.to_owned(), previous: live.to_owned(), armed_at: host.now(),
            pid: ready.pid, restarts: ready.restarts, baseline, points: Vec::new(), unanswered: 0,
            units, unit_floor, unit_floor_known, unit_points: std::collections::BTreeMap::new(),
            answer_mark: None, answer_mark_up: None, answer_mark_pid: 0, answer_streak: 0,
        });
    }
    activation.phase = ActivationPhase::Committing { ready: ready.clone() };
    save_json(&activation_path(s), &activation)?;
    let effects = complete_green(s, host, lock, state, &activation, &rel, wt, now)?;
    Ok(format!("followed: {} -> {} ({behind} behind -> 0), canary green after {} s, pid {}{swap_note}{effects}", short(live), short(sha), s.canary_s, ready.pid))
}

fn converge_homes(host: &mut dyn Host, lock: &InheritedLock, rel: &Path, global: &Path) -> String {
    let (bin, estate) = (rel.join("bin/fleetd").display().to_string(), global.display().to_string());
    let words = [bin.as_str(), "tick", "release", "follow", "seat-config", "--channel", "current", "--state-root", &estate];
    let limit_s = fleet_setting(global, RENDER_TIMEOUT_KEY).and_then(|v| v.as_u64()).unwrap_or(crate::door::DoorSettings::DEFAULT_RENDER_TIMEOUT_SECS);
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
/// [`RENDER_TIMEOUT_KEY`]. Ok is the child's own notes for the flip's line; Err names the child and why it did not
/// render, and the caller falls back to this process's render — a rollback's put-back release can predate the verb
/// (every release before this one answers a usage error), and the units are what runs the next pass, so they cannot
/// wait for the next flip.
fn converge_units(host: &mut dyn Host, lock: &InheritedLock, rel: &Path, global: &Path) -> Result<String, String> {
    let (bin, estate) = (rel.join("bin/fleetd").display().to_string(), global.display().to_string());
    let words = [bin.as_str(), "tick", "release", "follow", "flip-units", "--channel", "current", "--state-root", &estate];
    let limit_s = fleet_setting(global, RENDER_TIMEOUT_KEY).and_then(|v| v.as_u64()).unwrap_or(crate::door::DoorSettings::DEFAULT_RENDER_TIMEOUT_SECS);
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

/// A green flip arms its own watch (or none). A watch still open here was cut short by this flip (a cure inside it, or
/// the recovery of a revert it began), and is recorded so: its release was never live for a whole window.
fn arm_watch(state: &mut FollowState, next: Option<Watch>, now: u64) {
    // A recovery that replays this flip after its state was saved finds its own watch already armed: that is no cut.
    if let Some(open) = state.watch.take().filter(|o| next.as_ref().is_none_or(|n| n.sha != o.sha || n.armed_at != o.armed_at)) {
        release_follow_watch::record_end(&mut state.watch_ends, &open, now, WatchOutcome::Cut);
    }
    state.watch = next;
}

#[allow(clippy::too_many_arguments)]
fn complete_green(s: &ReleaseFollowerSettings, host: &mut dyn Host, lock: &InheritedLock, state: &mut FollowState, a: &Activation, rel: &Path, cwd: &Path, now: u64) -> Result<String, String> {
    point_live(&s.estate_root, &a.to)?;
    let skills_adopted = adopt_legacy_skills_hub(s)
        .map_err(|e| format!("skills hub adoption still pending: {e}"))?;
    let culture_links = link_live_culture_skills(s.hook_homes.as_deref(), &s.estate_root);
    let bins = adopt_hub_bin(&s.hub_bin_dir, &s.hub_bin_names, &s.estate_root)
        .map_err(|e| format!("hub bin adoption still pending: {e}"))?;
    let units = match s.hook_homes.as_deref() {
        Some(global) => match converge_units(host, lock, rel, global) {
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
    let homes = s.hook_homes.as_deref().map(|global| converge_homes(host, lock, rel, global)).unwrap_or_default();
    state.last_flip_at = Some(a.at);
    state.build_generation.remove(&a.to);
    state.build_job = None;
    // A new release is live (or a breached one gone): the next watch starts its own pre-build and wake.
    state.prebuild = None;
    state.wake_at = None;
    if a.reverts_breached_release { state.tried.insert(a.from.clone()); }
    arm_watch(state, a.watch.clone().filter(|_| s.watch.window_s > 0), now);
    save_state(&s.estate_root.join("follow-state.json"), state)?;
    save_json(&activation_path(s), &Option::<Activation>::None)?;
    let watch = armed_watch_note(&s.watch, state.watch.as_ref());
    Ok(format!("; skills: live -> {}, {skills_adopted} hub entr(ies) adopted from the prior front{culture_links}; {bins} hub bin entr(ies) moved onto live/{ENTRY_POINTS_DIR}{units}{homes}{watch}", short(&a.to)))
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
            land_runs: root.join("land_runs.jsonl"),
            now_priorities: vec!["p0".to_owned()],
            breakglass_ttl_s: 7200,
            client_root: root.join("clients"),
            hub_bin_dir: root.join("bin"),
            hub_bin_names: vec!["fleet".to_owned(), "lab".to_owned(), "fab".to_owned()],
            hook_sock: root.join("front.sock"),
            front_state_root: root.join("front-state"),
            watch: WatchSettings::off(),
            prebuild_during_watch: true,
            build_min_cores: BUILD_MIN_CORES_DEFAULT,
            build_strict: BUILD_STRICT_DEFAULT.to_owned(),
            build_priority: BUILD_PRIORITY_DEFAULT.to_owned(),
            build_min_core_speed: BUILD_MIN_CORE_SPEED_DEFAULT,
            lag: LagPage::default(),
            hook_homes: None,
            land_repin: LandRepinSettings::off(),
            revert_rehearsal: RevertRehearsalSettings::off(),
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
        let said = converge_homes(&mut host, &lock, &rel, &global);
        assert!(said.starts_with("; seat config NOT converged: ") && said.contains("killed past its 1 s bound; said: half"), "{said}");
        write_file(&global.join("settings.json"), r#"{"deploy.render_timeout_s": 77}"#);
        let _ = converge_homes(&mut host, &lock, &rel, &global);
        assert_eq!(host.asked, vec![450, 77], "the shipped default, then the host's word");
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
        let why = converge_units(&mut host, &lock, &rel, &global).expect_err("a killed child is a failure the flip line names");
        assert!(why.contains("killed past its 1 s bound; said: half"), "{why}");
        write_file(&global.join("settings.json"), r#"{"deploy.render_timeout_s": 77}"#);
        let _ = converge_units(&mut host, &lock, &rel, &global);
        assert_eq!(host.asked, vec![450, 77], "the shipped default, then the host's word");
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
            reverts_breached_release: true, watch: None, phase: ActivationPhase::Prepared,
        };
        let said = complete_green(&s, &mut host, &lock, &mut state, &activation, &rel, &s.estate_root, 1).expect("the flip stands");
        assert!(said.contains("units child render failed") && said.contains("exit 2"), "{said}");
        let unit = std::fs::read_to_string(s.unit_dir.join(format!("{UNIT_BASE}.service"))).expect("the follower's unit");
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
    fn a_p0_land_in_the_range_flips_inside_min_interval_and_quiet() {
        let s = bare_settings();
        let urgent = Urgency::Land { priority: "p0".to_owned(), head: P0.to_owned() };
        match decide(LIVE, P0, 91, 60, NOW, &flipped_recently(), &s, Some(&urgent)) {
            Decision::Follow { sha, why } => { assert_eq!(sha, P0); assert!(why.contains("p0 land") && why.contains("min_interval_s"), "{why}"); }
            held => panic!("a p0 cure must ship on the next follow, got {held:?}"),
        }
        // A tried commit is never deployed twice, a cure or not.
        let tried = FollowState { tried: [P0.to_owned()].into(), ..flipped_recently() };
        assert!(matches!(decide(LIVE, P0, 91, 60, NOW, &tried, &s, Some(&urgent)), Decision::Hold(_)));
    }

    #[test]
    fn a_break_glass_intent_flips_inside_both_waits() {
        let s = bare_settings();
        let urgent = Urgency::BreakGlass { actor: "meta".to_owned() };
        match decide(LIVE, P0, 1, 0, NOW, &flipped_recently(), &s, Some(&urgent)) {
            Decision::Follow { sha, why } => { assert_eq!(sha, P0); assert!(why.starts_with("break glass by meta"), "{why}"); }
            held => panic!("break glass must not wait, got {held:?}"),
        }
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
        let land = Urgency::Land { priority: "p0".to_owned(), head: P0.to_owned() };
        assert!(matches!(decide(LIVE, P0, 12, 5000, now, &FollowState::default(), &s, Some(&land)), Decision::Follow { .. }),
            "a now_priorities land shares the break-glass bypass and passes the window too");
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
            // The effective URL (insteadOf applied, credentials and case as configured) answers ls-remote --get-url, the
            // command the fetch's own config resolves; `remote get-url` under another config names another endpoint.
            if has("ls-remote") && has("--get-url") { return (0, format!("{EFFECTIVE}\n")); }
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
        let root = test_dir();
        let s = ReleaseFollowerSettings { quiet_s: 120, ..make_settings(&root, LIVE) };
        let prebuild = Prebuild { sha: SETTLED.into(), job: Some(JOB.into()), at: NOW - 90, watched: LIVE.into() };
        save_state(&s.estate_root.join("follow-state.json"), &FollowState { prebuild: Some(prebuild), ..FollowState::default() }).unwrap();
        let mut host = RangeHost { added: vec![] };
        // TIP reverted SETTLED 60s ago. SETTLED is still the quiet pick on both ticks.
        for now in [NOW, NOW + 30] {
            let result = run_tick(&s, &mut host, now);
            assert!(host.added.is_empty(), "a second tick revived the stale build: {:?} {result:?}", host.added);
            assert!(result.unwrap().contains("under release.follow.quiet_s"));
        }
        let _ = run_tick(&s, &mut host, NOW + 61);
        assert_eq!(host.added, [TIP]);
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

    const ORIGIN: &str = "https://example.com/akapug/fleet.git";
    /// origin as git resolves it for this checkout's fetch: userinfo, upper case and a trailing slash, the same repository.
    const EFFECTIVE: &str = "HTTPS://user:tok@example.com/akapug/fleet.git/";

    fn land_row(priority: &str, head: &str) -> String {
        land_row_to(priority, head, ORIGIN, &format!("{head}; sets: a.jsonl"))
    }

    /// A pushed row as scripts/land writes it now: the typed result, and a detail with diagnostics after the sha.
    fn land_row_to(priority: &str, head: &str, repo: &str, detail: &str) -> String {
        let pushed = serde_json::json!({"repo": repo, "ref": PUSHED_REF, "sha": head});
        format!("{}\n", serde_json::json!({"ts": "2026-12-11T11:22:32Z", "outcome": "pushed", "priority": priority, "detail": detail, "pushed": pushed}))
    }

    fn tick_with(s: &ReleaseFollowerSettings) -> (Result<String, String>, Vec<String>, FollowState) {
        save_state(&s.estate_root.join("follow-state.json"), &flipped_recently()).expect("seed state");
        let mut host = RangeHost { added: Vec::new() };
        let said = run_tick(s, &mut host, NOW);
        let state = load_state(&s.estate_root.join("follow-state.json")).expect("state");
        (said, host.added, state)
    }

    /// Through the tick: a p0 land 600 s old (younger than quiet_s) moves the candidate up to its main commit and skips the
    /// interval; the same land at normal priority holds on the clock.
    #[test]
    fn a_tick_moves_the_candidate_up_to_a_young_p0_land_and_skips_both_waits() {
        let root = test_dir();
        let s = ReleaseFollowerSettings { flip_at_behind: 100, ..make_settings(&root, LIVE) };
        write_file(&s.land_runs, &land_row("normal", P0));
        let (said, added, _) = tick_with(&s);
        assert!(said.as_ref().is_ok_and(|l| l.starts_with("hold: last flip 1527 s ago")), "{said:?}");
        assert!(added.is_empty(), "{added:?}");

        write_file(&s.land_runs, &format!("{}{}", land_row("normal", SETTLED), land_row("p0", P0)));
        let (said, added, state) = tick_with(&s);
        assert_eq!(added, vec![P0.to_owned()], "{said:?}");
        let said = said.expect_err("the test host refuses the worktree");
        assert!(said.contains("a p0 land (4e0c03e00e8e) is in the range"), "{said}");
        assert_eq!(state.last.and_then(|l| l.get("candidate").cloned()), Some(serde_json::json!(P0)));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Through the verb's ledger: an intent for a commit ahead of live deploys inside both waits, and its outcome row closes it.
    #[test]
    fn a_recorded_break_glass_intent_is_deployed_by_the_next_tick_and_closed() {
        let root = test_dir();
        let s = ReleaseFollowerSettings { flip_at_behind: 100, ..make_settings(&root, LIVE) };
        let req = crate::follow::BreakGlassRequest { sha: TIP.to_owned(), actor: "meta".to_owned(), reason: "crash cure".to_owned(), ttl_secs: None, proof: None };
        record_break_glass(&s, &req, NOW - 30).expect("intent");
        assert!(record_break_glass(&s, &crate::follow::BreakGlassRequest { actor: String::new(), ..req.clone() }, NOW).is_err());
        assert_eq!(open_intent(&s, NOW).expect("ledger").map(|i| i.sha), Some(TIP.to_owned()));
        let (said, added, state) = tick_with(&s);
        assert_eq!(state.last_follow_decision.unwrap()["trigger"], serde_json::json!({
            "kind":"break_glass", "actor":"meta", "sha":TIP, "at":NOW - 30
        }));
        assert_eq!(added, vec![TIP.to_owned()], "{said:?}");
        assert!(said.expect_err("refused worktree").contains("break glass by meta"));
        assert_eq!(open_intent(&s, NOW).expect("ledger"), None, "the outcome row closes the intent");
        // An expired intent is owed to nobody.
        record_break_glass(&s, &crate::follow::BreakGlassRequest { ttl_secs: Some(60), ..req }, NOW - 120).expect("intent");
        assert_eq!(open_intent(&s, NOW).expect("ledger"), None);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// One release is judged at a time: with the watch on live still open, an ordinary candidate past every wait holds.
    #[test]
    fn an_open_watch_holds_an_ordinary_follow() {
        let root = test_dir();
        let s = ReleaseFollowerSettings { watch: WatchSettings { window_s: 1200, unanswered_ticks: 2, ..WatchSettings::off() }, ..make_settings(&root, LIVE) };
        let watch = Watch { sha: LIVE.to_owned(), previous: OLD.to_owned(), armed_at: NOW - 100, pid: 7, restarts: 0, baseline: None, points: vec![], unanswered: 0, units: vec![], unit_floor: std::collections::BTreeMap::new(), unit_floor_known: true, unit_points: std::collections::BTreeMap::new(), answer_mark: None, answer_mark_up: None, answer_mark_pid: 0, answer_streak: 0 };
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
        Watch { sha: sha.to_owned(), previous: previous.to_owned(), armed_at, pid: 7, restarts: 0, baseline: None, points: vec![], unanswered: 0, units: vec![], unit_floor: std::collections::BTreeMap::new(), unit_floor_known: true, unit_points: std::collections::BTreeMap::new(), answer_mark: None, answer_mark_up: None, answer_mark_pid: 0, answer_streak: 0 }
    }

    /// The record of ended watches outlives the flips after them (the export follow reads it), while the live release's
    /// pass, as the lag page reads it, still ends at the next flip. A flip inside an open watch records that watch cut.
    #[test]
    fn a_passed_watch_outlives_the_next_flip_and_a_flip_inside_an_open_watch_cuts_it() {
        let mut state = FollowState { last_flip_at: Some(NOW - 2000), ..FollowState::default() };
        let w = watch_on(OLD, MISSING, NOW - 1900);
        release_follow_watch::record_end(&mut state.watch_ends, &w, NOW - 600, WatchOutcome::Passed);
        assert_eq!(state.passed_watch_on(OLD), Some(NOW - 1900), "the live release's own pass");
        // An ordinary flip OLD -> LIVE: no watch was open, so nothing is cut, and OLD's pass stays recorded.
        state.last_flip_at = Some(NOW - 500);
        arm_watch(&mut state, Some(watch_on(LIVE, OLD, NOW - 400)), NOW - 400);
        assert_eq!(state.watch_ends.len(), 1, "{:?}", state.watch_ends);
        assert_eq!(state.passed_watch_on(OLD), None, "a pass before the last flip covers no lag");
        assert_eq!(state.passed_watch_on(LIVE), None);
        // A cure flips LIVE -> TIP inside LIVE's open watch: LIVE was never live for its whole window.
        state.last_flip_at = Some(NOW - 100);
        arm_watch(&mut state, Some(watch_on(TIP, LIVE, NOW - 50)), NOW - 50);
        let ends: Vec<_> = state.watch_ends.iter().map(|e| (e.sha.as_str(), e.outcome)).collect();
        assert_eq!(ends, vec![(OLD, WatchOutcome::Passed), (LIVE, WatchOutcome::Cut)]);
        assert_eq!(release_follow_watch::passed_newest_first(&state.watch_ends).map(|e| e.sha.as_str()).collect::<Vec<_>>(), vec![OLD]);
        assert_eq!(state.watch.as_ref().map(|w| w.sha.as_str()), Some(TIP));
        // A recovery replaying that flip re-arms the same watch: nothing is cut.
        arm_watch(&mut state, Some(watch_on(TIP, LIVE, NOW - 50)), NOW);
        assert_eq!(state.watch_ends.len(), 2, "{:?}", state.watch_ends);
        // The record is bounded.
        for i in 0..(release_follow_watch::WATCH_ENDS_KEPT as u64 + 5) {
            release_follow_watch::record_end(&mut state.watch_ends, &w, NOW + i, WatchOutcome::Cut);
        }
        assert_eq!(state.watch_ends.len(), release_follow_watch::WATCH_ENDS_KEPT);
        assert_eq!(state.watch_ends.last().map(|e| e.ended_at), Some(NOW + release_follow_watch::WATCH_ENDS_KEPT as u64 + 4));
    }

    /// The one-slot record before `watch_ends` is read as the live release's pass, and never written again.
    #[test]
    fn a_legacy_passed_watch_reads_as_the_live_releases_pass() {
        let root = test_dir();
        let path = root.join("follow-state.json");
        write_file(&path, &serde_json::json!({"last_flip_at": NOW - 900, "passed_watch": [LIVE, NOW - 800]}).to_string());
        let state = load_state(&path).expect("state");
        assert_eq!(state.passed_watch_on(LIVE), Some(NOW - 800));
        let written = serde_json::to_value(&state).expect("json");
        assert!(written.get("passed_watch").is_none() && written["watch_ends"][0]["outcome"] == "passed", "{written}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The watch's pre-build, through the tick: tip TIP, the quiet pick `settled` (it moves between ticks), every range 91
    /// commits, every commit old enough, the front's pid 7 with `restarts` restarts, a keyed fab submit answered with JOB under
    /// the key it was asked (fab's replay: one key, one job), that job SUCCEEDED, and no artifact tree (the follow ends there).
    /// A worktree add makes the candidate's go/client unless `refuse_worktree`.
    struct PrebuildHost { tip: &'static str, settled: &'static str, job: &'static str, restarts: u64, refuse_worktree: bool, calls: Vec<Vec<String>> }

    const JOB: &str = "job_0123456789abcdef01234567";
    const JOB2: &str = "job_fedcba9876543210fedcba98";

    impl PrebuildHost {
        fn new(settled: &'static str) -> Self { Self { tip: settled, settled, job: JOB, restarts: 0, refuse_worktree: false, calls: Vec::new() } }
        fn submits(&self) -> Vec<String> {
            self.calls.iter().filter(|a| a.first().is_some_and(|w| w == "fab") && a.get(1).is_some_and(|w| w == "test"))
                .map(|a| a.windows(2).find(|w| w[0] == "--key").map(|w| w[1].clone()).unwrap_or_default()).collect()
        }
        fn added(&self) -> Vec<String> {
            self.calls.iter().filter(|a| a.iter().any(|w| w == "worktree") && a.iter().any(|w| w == "add")).filter_map(|a| a.last().cloned()).collect()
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
            if has("rev-parse") { return (0, format!("{}\n", self.tip)); }
            if has("worktree") && has("remove") { return (0, String::new()); }
            if has("worktree") && has("add") {
                if self.refuse_worktree { return (1, "refused in test".to_owned()); }
                let wt = PathBuf::from(&argv[argv.len() - 2]);
                write_file(&wt.join("go/client/go.mod"), "module client\n");
                return (0, String::new());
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
        let watch = Watch { sha: LIVE.to_owned(), previous: OLD.to_owned(), armed_at: NOW - 100, pid: 7, restarts: 0, baseline: None, points: vec![], unanswered: 0, units: vec![], unit_floor: std::collections::BTreeMap::new(), unit_floor_known: true, unit_points: std::collections::BTreeMap::new(), answer_mark: None, answer_mark_up: None, answer_mark_pid: 0, answer_streak: 0 };
        // The steady state: the flip that armed the watch started its tick 400 s ago (a pre-built flip is its stage and
        // canary), so min_interval_s 900 still runs when the watch's first ticks come.
        save_state(&s.estate_root.join("follow-state.json"), &FollowState { watch: Some(watch), last_flip_at: Some(NOW - 400), ..FollowState::default() }).expect("seed state");
        s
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
        let pick = &status(&s).unwrap()["last_follow_decision"];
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
        // (2) if the revert settles during the watch, prebuild refreshes to TIP and SETTLED still never deploys.
        for settled in [SETTLED, TIP] {
            let root = test_dir();
            let s = watched(&root);
            let mut initial = PrebuildHost::new(SETTLED);
            run_tick(&s, &mut initial, NOW).unwrap();
            assert_eq!(initial.submits().len(), 1);
            // Case 1: revert lands right as the watch closes; stale pre-build SETTLED must be skipped for TIP.
            let mut late = PrebuildHost { tip: TIP, ..PrebuildHost::new(settled) };
            run_tick(&s, &mut late, NOW + 1200).expect_err("fixture publishes no artifacts");
            assert_eq!(late.added(), [TIP]);
            let pick = &status(&s).unwrap()["last_follow_decision"];
            assert_eq!(pick["prebuild_selected"], false);
            assert_eq!(pick["prebuild"]["sha"], SETTLED);
            assert_eq!(pick["candidate"], TIP);
            let _ = std::fs::remove_dir_all(root);

            // Case 2: revert settles during the open watch; pre-build refreshes to TIP (never deploys SETTLED).
            let root = test_dir();
            let s = watched(&root);
            let mut initial = PrebuildHost::new(SETTLED);
            run_tick(&s, &mut initial, NOW).unwrap();
            let mut host = PrebuildHost { tip: TIP, ..PrebuildHost::new(settled) };
            run_tick(&s, &mut host, NOW + 600).unwrap();
            assert_eq!(host.submits().len(), 1);
            assert!(host.submits()[0].starts_with(&format!("current-follow-{TIP}-")));
            assert!(host.added().is_empty());
            run_tick(&s, &mut host, NOW + 1200).expect_err("fixture publishes no artifacts");
            assert_eq!(host.added(), [TIP]);
            let pick = &status(&s).unwrap()["last_follow_decision"];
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

    #[test]
    fn prebuild_refreshes_when_main_advances_during_watch_and_replays_new_tip_without_inline_rebuild() {
        let root = test_dir();
        let s = watched(&root);
        let mut tick1 = PrebuildHost::new(SETTLED);
        let said1 = run_tick(&s, &mut tick1, NOW).expect("watch hold");
        assert_eq!(tick1.submits().len(), 1, "{said1}");
        assert!(tick1.submits()[0].starts_with(&format!("current-follow-{SETTLED}-")));

        // Main advances to TIP (already quiet) while the watch still has 500 s left.
        let mut tick2 = PrebuildHost { job: JOB2, ..PrebuildHost::new(TIP) };
        let said2 = run_tick(&s, &mut tick2, NOW + 600).expect("watch hold with refreshed prebuild");
        let built_tip = tick2.submits();
        assert_eq!(built_tip.len(), 1, "newer quiet tip must be pre-built during the watch: {said2}");
        assert!(built_tip[0].starts_with(&format!("current-follow-{TIP}-")), "{built_tip:?}");
        assert!(
            tick2.calls.iter().any(|a| a.first().is_some_and(|w| w == "fab")
                && a.get(1).is_some_and(|w| w == "job")
                && a.get(2).is_some_and(|w| w == "cancel")
                && a.get(3).is_some_and(|w| w == JOB)),
            "stale pre-build job must be cancelled best-effort when superseded: {:?}",
            tick2.calls
        );
        assert!(tick2.added().is_empty() && !tick2.swapped_or_waited());

        // Another tick inside the watch with TIP unchanged: no duplicate submit.
        let mut tick3 = PrebuildHost { job: JOB2, ..PrebuildHost::new(TIP) };
        let said3 = run_tick(&s, &mut tick3, NOW + 900).expect("watch hold");
        assert!(tick3.submits().is_empty(), "same tip must not be submitted twice: {said3}");
        assert!(said3.contains("pre-built meanwhile"), "{said3}");

        // Watch passes: TIP flips immediately by replaying the pre-built key with no `fab job wait`.
        let mut tick4 = PrebuildHost { job: JOB2, ..PrebuildHost::new(TIP) };
        let said4 = run_tick(&s, &mut tick4, NOW + 1200).expect_err("fixture publishes no artifacts");
        assert_eq!(tick4.added(), vec![TIP.to_owned()], "{said4}");
        assert_eq!(tick4.submits(), built_tip, "flip must replay the refreshed pre-build key");
        assert!(
            !tick4.calls.iter().any(|a| a.first().is_some_and(|w| w == "fab") && a.iter().any(|w| w == "wait")),
            "finished pre-build must never call fab job wait: {:?}",
            tick4.calls
        );
        let pick = &status(&s).unwrap()["last_follow_decision"];
        assert_eq!(pick["prebuild_selected"], true);
        assert_eq!(pick["prebuild"]["sha"], TIP);
        assert_eq!(pick["candidate"], TIP);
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
    /// immediately (saving quiet_s = 300 s and preventing empty pre-builds on a busy main), while quiet_s STILL
    /// holds the flip itself once the watch closes.
    #[test]
    fn unquiet_tip_prebuilds_immediately_during_watch_while_flip_still_waits_for_quiet_s() {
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

        // Tick at NOW + 1101 (watch passes, but TIP is only 121 s old < quiet_s 300): MUST STILL REFUSE TO FLIP!
        let said2 = run_tick(&s, &mut host, NOW + 1101).expect("quiet_s must still hold the flip");
        assert!(said2.contains("under release.follow.quiet_s 300"), "flip must wait for quiet_s: {said2}");
        assert!(host.inner.added().is_empty(), "must never flip an unquiet commit: {:?}", host.inner.added());
        assert!(load_state(&s.estate_root.join("follow-state.json")).unwrap().watch.is_none());

        // Tick at NOW + 1281 (TIP is now 301 s old >= quiet_s 300): flip replays the pre-built TIP without waiting.
        host.inner.settled = TIP;
        let said3 = run_tick(&s, &mut host, NOW + 1281).expect_err("fixture publishes no artifacts");
        assert_eq!(host.inner.added(), vec![TIP.to_owned()], "{said3}");
        assert_eq!(host.inner.submits().last(), Some(&built[0]), "flip must replay the pre-built key");
        assert!(
            !host.inner.calls.iter().any(|a| a.first().is_some_and(|w| w == "fab") && a.iter().any(|w| w == "wait")),
            "finished pre-build must never call fab job wait: {:?}",
            host.inner.calls
        );
        let pick = &status(&s).unwrap()["last_follow_decision"];
        assert_eq!(pick["prebuild_selected"], true);
        assert_eq!(pick["candidate"], TIP);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// When an even newer unquiet tip arrives while an earlier unquiet pre-build is in flight during a watch,
    /// cancel the superseded Fab job best-effort and immediately start pre-building the new tip (deduplicating
    /// repeated ticks on the same tip so at most one pre-build job runs at a time).
    #[test]
    fn newer_unquiet_tip_cancels_in_flight_prebuild_and_starts_new_tip() {
        const TIP2: &str = "7f8e9d0c1b2a3f4e5d6c7b8a9f0e1d2c3b4a5f6e";
        struct RollingUnquietHost { tip_at: u64, inner: PrebuildHost }
        impl Host for RollingUnquietHost {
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
        let s = ReleaseFollowerSettings { quiet_s: 300, ..watched(&root) };

        // Tick 1 at NOW: TIP is 20 s old (< quiet_s 300) => pre-build TIP immediately (JOB).
        let mut tick1 = RollingUnquietHost {
            tip_at: NOW - 20,
            inner: PrebuildHost { tip: TIP, ..PrebuildHost::new(LIVE) },
        };
        let said1 = run_tick(&s, &mut tick1, NOW).expect("hold with TIP prebuild");
        assert_eq!(tick1.inner.submits().len(), 1, "{said1}");
        assert!(tick1.inner.submits()[0].starts_with(&format!("current-follow-{TIP}-")));

        // Tick 2 at NOW + 60: newer unquiet TIP2 (20 s old) arrives => cancel JOB and start pre-building TIP2 (JOB2).
        let mut tick2 = RollingUnquietHost {
            tip_at: NOW + 40,
            inner: PrebuildHost { tip: TIP2, job: JOB2, ..PrebuildHost::new(LIVE) },
        };
        let said2 = run_tick(&s, &mut tick2, NOW + 60).expect("hold with TIP2 prebuild");
        let submits2 = tick2.inner.submits();
        assert_eq!(submits2.len(), 1, "newer unquiet TIP2 must pre-build immediately: {said2}");
        assert!(submits2[0].starts_with(&format!("current-follow-{TIP2}-")), "{submits2:?}");
        assert!(
            tick2.inner.calls.iter().any(|a| a.first().is_some_and(|w| w == "fab")
                && a.get(1).is_some_and(|w| w == "job")
                && a.get(2).is_some_and(|w| w == "cancel")
                && a.get(3).is_some_and(|w| w == JOB)),
            "superseded unquiet pre-build JOB must be cancelled best-effort: {:?}",
            tick2.inner.calls
        );
        assert!(tick2.inner.added().is_empty() && !tick2.inner.swapped_or_waited());
        let saved = load_state(&s.estate_root.join("follow-state.json")).unwrap().prebuild.unwrap();
        assert_eq!(saved.sha, TIP2);
        assert_eq!(saved.job.as_deref(), Some(JOB2));

        // Tick 3 at NOW + 120: TIP2 unchanged (still unquiet) => deduplicated, no second submit or cancel.
        let mut tick3 = RollingUnquietHost {
            tip_at: NOW + 40,
            inner: PrebuildHost { tip: TIP2, job: JOB2, ..PrebuildHost::new(LIVE) },
        };
        let said3 = run_tick(&s, &mut tick3, NOW + 120).expect("hold deduplicated");
        assert!(tick3.inner.submits().is_empty(), "same unquiet tip must not re-submit: {said3}");
        assert!(said3.contains("pre-built meanwhile"), "{said3}");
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
            if has("ls-remote") && has("--get-url") {
                self.inner.calls.push(argv.to_vec());
                return (0, format!("{EFFECTIVE}\n"));
            }
            if has("rev-list") && has("--first-parent") && !has("-1") && !has("--reverse") && !has("--topo-order") && !has("--count") {
                self.inner.calls.push(argv.to_vec());
                return (0, format!("{TIP}\n{P0}\n{SETTLED}\n"));
            }
            self.inner.run(argv, cwd)
        }
        fn sleep(&mut self, secs: u64) { self.inner.sleep(secs); }
        front_process!(inner);
    }

    /// When a p0 land cure arrives for commit C while a watch pre-build for another commit B (B != C) is recorded,
    /// cancel B's pre-build job best-effort and clear state.prebuild BEFORE starting C's build so B stops sharing
    /// Fab cores with the cure (and a non-zero cancel exit still lets the cure proceed).
    #[test]
    fn urgent_p0_land_cancels_superseded_prebuild_before_building_cure() {
        for cancel_rc in [0, 1] {
            let root = test_dir();
            let s = watched(&root);
            let mut tick1 = UrgentPrebuildHost::new(SETTLED, SETTLED, JOB);
            let said1 = run_tick(&s, &mut tick1, NOW).expect("watch hold with prebuild");
            assert_eq!(tick1.inner.submits().len(), 1, "{said1}");
            assert_eq!(
                load_state(&s.estate_root.join("follow-state.json")).unwrap().prebuild.as_ref().map(|p| (p.sha.as_str(), p.job.as_deref())),
                Some((SETTLED, Some(JOB)))
            );

            // P0 land arrives for P0 (!= SETTLED) while the watch is still open.
            write_file(&s.land_runs, &land_row("p0", P0));
            let mut tick2 = UrgentPrebuildHost { cancel_rc, ..UrgentPrebuildHost::new(TIP, SETTLED, JOB2) };
            let said2 = run_tick(&s, &mut tick2, NOW + 300).expect_err("fixture publishes no artifacts");
            let cancel_idx = tick2.cancel_pos(JOB).expect("must cancel superseded pre-build JOB on p0 cure");
            let submit_idx = tick2.submit_pos(P0).expect("must submit p0 cure build");
            assert!(cancel_idx < submit_idx, "cancel ({cancel_idx}) must run before urgent build submit ({submit_idx}): {:?}", tick2.inner.calls);
            assert_eq!(tick2.inner.added(), vec![P0.to_owned()], "{said2}");
            assert!(load_state(&s.estate_root.join("follow-state.json")).unwrap().prebuild.is_none(), "stale prebuild must be cleared");
            let pick = &status(&s).unwrap()["last_follow_decision"];
            assert_eq!(pick["prebuild_selected"], false);
            assert_eq!(pick["prebuild"]["sha"], SETTLED);
            assert_eq!(pick["candidate"], P0);
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    /// Same guarantee for break-glass: a break-glass cure targeting C != B cancels B's superseded pre-build job
    /// best-effort and clears state.prebuild before starting C's build.
    #[test]
    fn urgent_break_glass_cancels_superseded_prebuild_before_building_cure() {
        let root = test_dir();
        let s = watched(&root);
        let mut tick1 = UrgentPrebuildHost::new(SETTLED, SETTLED, JOB);
        run_tick(&s, &mut tick1, NOW).expect("watch hold with prebuild");
        assert_eq!(tick1.inner.submits().len(), 1);

        let req = crate::follow::BreakGlassRequest {
            sha: TIP.to_owned(),
            actor: "meta".to_owned(),
            reason: "cure while prebuild runs".to_owned(),
            ttl_secs: None, proof: None,
        };
        record_break_glass(&s, &req, NOW + 250).expect("intent");

        let mut tick2 = UrgentPrebuildHost::new(TIP, SETTLED, JOB2);
        let said2 = run_tick(&s, &mut tick2, NOW + 300).expect_err("fixture publishes no artifacts");
        let cancel_idx = tick2.cancel_pos(JOB).expect("must cancel superseded pre-build JOB on break-glass cure");
        let submit_idx = tick2.submit_pos(TIP).expect("must submit break-glass cure build");
        assert!(cancel_idx < submit_idx, "cancel ({cancel_idx}) must run before break-glass build submit ({submit_idx}): {:?}", tick2.inner.calls);
        assert_eq!(tick2.inner.added(), vec![TIP.to_owned()], "{said2}");
        assert!(load_state(&s.estate_root.join("follow-state.json")).unwrap().prebuild.is_none(), "stale prebuild must be cleared");
        let pick = &status(&s).unwrap()["last_follow_decision"];
        assert_eq!(pick["prebuild_selected"], false);
        assert_eq!(pick["trigger"]["kind"], "break_glass");
        assert_eq!(pick["candidate"], TIP);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// When a cure (either p0 land or break-glass) targets the SAME commit already in state.prebuild,
    /// it must NOT cancel that pre-build and must reuse it (same replay key, no fab job wait).
    #[test]
    fn urgent_targeting_same_prebuild_commit_reuses_it_without_cancelling() {
        for is_break_glass in [false, true] {
            let root = test_dir();
            let s = watched(&root);
            let mut tick1 = UrgentPrebuildHost::new(SETTLED, SETTLED, JOB);
            run_tick(&s, &mut tick1, NOW).expect("watch hold with prebuild");
            let built = tick1.inner.submits();
            assert_eq!(built.len(), 1);

            if is_break_glass {
                let req = crate::follow::BreakGlassRequest {
                    sha: SETTLED.to_owned(),
                    actor: "meta".to_owned(),
                    reason: "cure matches prebuild".to_owned(),
                    ttl_secs: None, proof: None,
                };
                record_break_glass(&s, &req, NOW + 250).expect("intent");
            } else {
                write_file(&s.land_runs, &land_row("p0", SETTLED));
            }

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
            let pick = &status(&s).unwrap()["last_follow_decision"];
            assert_eq!(pick["prebuild_selected"], true);
            assert_eq!(pick["candidate"], SETTLED);
            let _ = std::fs::remove_dir_all(&root);
        }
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
        let s = ReleaseFollowerSettings { quiet_s: 120, ..watched(&root) };
        // watched() armed at NOW - 100 with window_s = 1200 => watch_end = NOW + 1100.
        let watch_end = NOW + 1100;
        let mut host = WakeHost { inner: PrebuildHost::new(TIP), wakes: Vec::new(), tip_at: None, fetch_fail: false };

        // 500 s left (> TICK_S 300): regular 300 s timer will fire before watch_end, so no one-shot wake yet.
        run_tick(&s, &mut host, NOW + 600).expect("hold");
        assert!(host.wakes.is_empty(), "must not schedule wake more than TICK_S before watch_end: {:?}", host.wakes);

        // 200 s left (<= TICK_S 300) with newer tip waiting: schedule one-shot wake at watch_end + 1 (delay 201 s).
        let said = run_tick(&s, &mut host, NOW + 900).expect("hold with wake");
        assert_eq!(host.wakes, vec![(201, format!("{WAKE_UNIT_PREFIX}-{}", watch_end + 1))], "{said}");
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
        assert_eq!(q_host.wakes, vec![(51, format!("{WAKE_UNIT_PREFIX}-{}", NOW + 51))], "{said_q}");

        // Tried/rolled-back tip and keep_open past watch_end (now >= watch_end): zero wake (no spin-loop).
        let tried_state = FollowState {
            watch: Some(Watch { sha: LIVE.to_owned(), previous: OLD.to_owned(), armed_at: NOW - 100, pid: 7, restarts: 0, baseline: None, points: vec![], unanswered: 0, units: vec![], unit_floor: Default::default(), unit_floor_known: true, unit_points: Default::default(), answer_mark: None, answer_mark_up: None, answer_mark_pid: 0, answer_streak: 0 }),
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

    #[test]
    fn priority_heads_reads_only_pushed_rows_with_a_main_sha() {
        fn heads_for(path: &Path, prios: &[String]) -> Result<std::collections::BTreeMap<String, String>, String> {
            Ok(pushed_lands(path, prios)?.into_iter().filter(|(r, _, _)| same_repo(r, ORIGIN)).map(|(_, s, p)| (s, p)).collect())
        }
        let root = test_dir();
        let path = root.join("land_runs.jsonl");
        assert!(heads_for(&path, &["p0".to_owned()]).expect("missing is empty").is_empty());
        let red = serde_json::json!({"outcome": "red", "priority": "p0", "detail": TIP});
        let short = serde_json::json!({"outcome": "pushed", "priority": "p0", "detail": "short"});
        write_file(&path, &format!("{}{}{}{red}\nnot json\n{short}\n", land_row("p0", P0), land_row("normal", SETTLED), land_row("p0", OLD)));
        let heads = heads_for(&path, &["p0".to_owned()]).expect("read");
        let mut want = vec![P0.to_owned(), OLD.to_owned()];
        want.sort();
        assert_eq!(heads.keys().cloned().collect::<Vec<_>>(), want);
        assert!(heads.values().all(|p| p == "p0"));
        assert!(heads_for(&path, &[]).expect("none enabled").is_empty());
        // Another repository's queue, another ref, or a bare detail with no typed result grants nothing.
        let bare = serde_json::json!({"outcome": "pushed", "priority": "p0", "detail": SETTLED});
        write_file(&path, &format!("{}{}{bare}\n", land_row_to("p0", P0, "https://github.com/other/repo.git", P0),
            land_row_to("p0", TIP, ORIGIN, TIP).replace(PUSHED_REF, "refs/heads/lane")));
        assert!(heads_for(&path, &["p0".to_owned()]).expect("read").is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The same vectors scripts/land-test checks for `scripts/land --repo-id`.
    #[test]
    fn repo_id_drops_userinfo_and_lowercases_scheme_and_host_only() {
        assert_eq!(repo_id(EFFECTIVE), ORIGIN);
        assert_eq!(repo_id("git@ForgeHost:akapug/fleet.git"), "forgehost:akapug/fleet.git");
        assert_eq!(repo_id("SSH://git@Host:2222/x/"), "ssh://host:2222/x");
        assert_eq!(repo_id("/fixture/repo"), "/fixture/repo");
        assert_ne!(repo_id("/fixture/repo"), repo_id("/fixture/repo.git"));
        assert_eq!(repo_id(&repo_id(EFFECTIVE)), repo_id(EFFECTIVE));
    }

    #[test]
    fn priority_land_needs_the_exact_destination_endpoint() {
        assert!(same_repo("/fixture/repo.git", "/fixture/repo.git"));
        assert!(!same_repo("/fixture/repo", "/fixture/repo.git"));
        assert!(!same_repo("./repo.git", "/fixture/repo.git"));
        assert!(!same_repo("", ""));
    }

    #[test]
    fn only_a_typed_pushed_result_to_this_origin_and_main_skips_the_waits() {
        let root = test_dir();
        let s = ReleaseFollowerSettings { flip_at_behind: 100, ..make_settings(&root, LIVE) };
        let bare = serde_json::json!({"outcome": "pushed", "priority": "p0", "detail": P0});
        write_file(&s.land_runs, &format!("{bare}\n{}", land_row_to("p0", P0, "https://github.com/someone/else.git", P0)));
        let (said, added, _) = tick_with(&s);
        assert!(added.is_empty() && said.as_ref().is_ok_and(|l| l.starts_with("hold: last flip")), "{said:?} {added:?}");
        write_file(&s.land_runs, &land_row_to("p0", P0, ORIGIN, &format!("{P0}; sets: tasks.jsonl")));
        let (said, added, _) = tick_with(&s);
        assert_eq!(added, vec![P0.to_owned()], "{said:?}");
        let _ = std::fs::remove_dir_all(&root);
    }
}
