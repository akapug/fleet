
use fleetd_infra::fs::InheritedLock;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use crate::release_follow_history as history;
use crate::release_follow_outputs;
use crate::release_follow_ready;
use crate::release_follow_proof;
use crate::release_follow_rows;
use crate::release_follow_watch::{self, Baseline, NoSample, Sample, Verdict, Watch, WatchOutcome, WatchSettings};
use crate::releaselag::FollowFact;
pub use crate::route_unit_install::{
    pinned_release_units, stale_resident_daemons_in, PinnedReleaseUnit, StaleResidentDaemon,
};

#[macro_use] // front_process!, for the tests of this file
mod host;
pub use host::{Host, LagPageFn, RealHost, TICK_S, wake_argv, wake_when_built_argv};
pub(crate) use host::git;
use host::{argv, command_result, fenced, fetch_main, ok, same_file, serves, unit_prop};

mod units;
pub use units::{flip_units, rerender_units, render_units, UNIT_ALIAS};
use units::{publish_units, write_units};

/// The shipped default of [`ESTATE_ROOT_KEY`] and the older name a host's settings may still use.
pub(crate) const ESTATE_ROOT_LEGACY_KEY: &str = "release.follow.estate_root";
pub const ESTATE_ROOT_DEFAULT: &str = "{global}/artifacts/fleet/runtime";

mod settings;
pub use settings::{ReleaseFollowerSettings, LagPage, lag_page, BUILD_MIN_CORES_DEFAULT, BUILD_STRICT_DEFAULT, BUILD_PRIORITY_DEFAULT, CHANNEL_KEY, CHANNEL_DEFAULT, channel, unit_base, lag_unit_base, wake_unit_prefix, BUILD_MIN_CORE_SPEED_KEY, BUILD_MIN_CORE_SPEED_DEFAULT, build_min_core_speed, estate_root, expand, ESTATE_ROOT_KEY, LIVE_LINK};
pub(crate) use settings::fleet_setting;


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
pub const FAB_CLIENT_RELS: [&str; 1] = ["bin/fabc-client"];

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
/// the release's own client asked its own cases ([`probe`]) through the hook socket the seats dial, judged by its parsed decision (an allow that must
/// be allowed, a deny that must be denied; a call left unanswered fails). On a failure neither `live` nor a hub entry moves.
pub fn certify_release(host: &mut dyn Host, rel: &Path, names: &[String], sock: &Path) -> Result<(), String> {
    release_ready(rel, names)?;
    let client = rel.join(CLIENT_REL).display().to_string();
    let (cases, whose) = probe::cases_of(host, rel)?;
    for (name, cmd, want) in &cases {
        let argv: Vec<String> = ["sh", "-c", HOOK_CERTIFY, "hook-certify"].iter().map(|w| (*w).to_owned())
            .chain([client.clone(), sock.display().to_string(), hook_envelope(name, cmd)])
            .collect();
        let (code, out) = host.run(&argv, rel);
        let got = if code != 0 && out.trim().is_empty() { "NO-ANSWER" } else { classify_hook_answer(out.trim()) };
        if got != want.as_str() {
            let said: String = out.trim().chars().take(240).collect();
            return Err(format!("hook client {client} answered the {name} case of {whose} probe {got}, want {want}; asked: {cmd}; it said: {said:?}"));
        }
    }
    Ok(())
}

/// Where a --client release keeps its command links (`entry-points/<name> -> ../bin/fleetc`, scripts/stage-fleetd).
pub const ENTRY_POINTS_DIR: &str = "entry-points";

// It moves links in ~/.local/bin, those into fleet's older release only; release.follow.enabled stops it.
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

/// The fleet setting the culture-skill links read: the selected culture.
const CULTURE_KEY: &str = "fleet.culture";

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
    let live = estate_root.join(LIVE_LINK);
    let linked = fleetd_bones::stack_pass::hub::culture_skills(&culture, global, Some("cultures"), Some(&live))
        .and_then(|shipped| link_culture_skills(&global.join("skills-hub"), &shipped));
    match linked {
        Ok(n) => format!("; culture {culture}: {n} new skill(s) linked into the hub"),
        Err(e) => format!("; culture {culture}: skills NOT linked ({e})"),
    }
}

mod state;
use state::{Activation, ActivationPhase, FrontIdentity, OWED_PAGES_KEPT};
pub use state::{OwedPage, FollowState, LagWaiting, TakenBack, Setback, Prebuild, Rehearsal};
pub(crate) use state::{save_json};
use state::{activation_path, load_state, save_state};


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
/// window (`quiet_start`..`quiet_end`, empty ends off); a backlog of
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
            return hold(format!("inside quiet window ({}..{} local): no ordinary flip starts in the quiet window; a cure passes it as it passes {waits}", s.quiet_start.trim(), s.quiet_end.trim()), HoldClock::Left(left));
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
            return hold(format!("{} release(s) in a row were taken back, the last {since} s ago: the next ordinary follow waits {wait} s (min_interval_s {} each)", b.count, s.min_interval_s), HoldClock::Left(wait - since));
        }
    }
    if let Some(at) = state.last_flip_at {
        let since = now.saturating_sub(at);
        if since < s.min_interval_s {
            if s.flip_at_behind > 0 && behind >= s.flip_at_behind {
                return follow(format!("{behind} behind, at least release.follow.flip_at_behind {}: past min_interval_s {} (last flip {since} s ago)", s.flip_at_behind, s.min_interval_s));
            }
            let backlog = if s.flip_at_behind > 0 { format!(", and {behind} behind is under release.follow.flip_at_behind {}", s.flip_at_behind) } else { String::new() };
            return hold(format!("last flip {since} s ago, under min_interval_s {}{backlog}", s.min_interval_s), HoldClock::Left(s.min_interval_s - since));
        }
    }
    follow(format!("{} and past min_interval_s {}", if built { "built" } else { "quiet" }, s.min_interval_s))
}

pub(crate) fn is_sha(text: &str) -> bool { fleetd_infra::crypto::is_lower_hex(text, 40) }

mod probe;
pub use probe::{probe_cases_argv, probe_cases_json, PROBE_CASES_VERB};
mod breakglass;
pub use breakglass::{breakglass_ledger, open_intents, record_break_glass, RAN_OUT};
use breakglass::{answer_run_out, asked_now, close_intent, newer_intent, urgency};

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
    /// Minutes a voice call stays open after quiet; formerly `console.voice_quiet_end_min`.
    const VOICE_QUIET_END_MIN: u64 = 3;
    let quiet = fleetd_infra::oncall::unclosed_min(Some(VOICE_QUIET_END_MIN));
    if !fleetd_infra::oncall::call_is_open(&s.front_state_root, now, quiet * 60, 120) {
        state.call_since = None;
        return None;
    }
    const WAIT_FOR_CALL_S: u64 = 3600;
    let limit = WAIT_FOR_CALL_S;
    let held = now.saturating_sub(*state.call_since.get_or_insert(now));
    (held < limit).then(|| format!("a voice call is open and the switch waits for it and two minutes more, {held} s of at most {limit} s"))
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
// It writes units in ~/.config/systemd/user; release.follow.enabled stops it.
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
// It writes units in ~/.config/systemd/user; release.follow.enabled stops it.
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
    end_tick(s, host, &mut state, &state_path, line, note, Some(held))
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
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
        let (said, page) = release_follow_ready::step(s.ready_every_s, &mut |a, c| host.run(a, c), &s.repo, &s.scratch, &s.estate_root, &s.estate_root.join(LIVE_LINK), now);
        note.push_str(&said);
        if let Some((key, body)) = page {
            note.push_str(&page_lead(s, host, &key, &body).map_or_else(|e| format!("; page {key} reached nobody: {e}"), |()| format!("; paged {} ({key})", s.page_seat.trim())));
        }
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
            (Decision::Hold(format!("the watch on {} is open for watch_s {} after its flip and holds the next version: {why}{built}",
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
    let mut kinds: Vec<&str> = d.kinds.iter().map(String::as_str).collect();
    kinds.sort_unstable();
    kinds.dedup();
    let tag = &fleetd_infra::crypto::sha256_hex(kinds.join("\0").as_bytes())[..12];
    owe_page(state, format!("release-dearer/{sha}/{tag}"), format!("Release {sha} costs more than {before}, the version before it: {}. It stays live: cost takes no release back. \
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
        (code, said) => {
            let git_said = said.trim().lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("it said nothing");
            Err(format!("git merge-base --is-ancestor {live} {candidate} exited {code}: {git_said:.200}"))
        }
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

/// The newest eligible listed head ahead of live within `s.listed_reach_s` of the tip with no red tests,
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

/// So long before the flip may come its build begins: sooner, and what goes live is old by the rest of the interval.
const PREBUILD_LEAD_S: u64 = 600;

fn prebuild_from(s: &ReleaseFollowerSettings, state: &FollowState) -> u64 {
    state.last_flip_at.map_or(0, |at| at.saturating_add(s.min_interval_s.saturating_sub(PREBUILD_LEAD_S)))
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
    if state.prebuild.is_none() && now < prebuild_from(s, state) { return String::new(); }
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
            Ok(job) => Some(job),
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
    let built = !rel.join("bin/fleetd").exists();
    if built {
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
    reconcile_manifest(&rel, sha, Some(s.repo.as_path()), now, built)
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
            .map_or(w.flip().saturating_add(bars.settle_s), |up| now.saturating_add(bars.settle_s.saturating_sub(up))));
        let next = w.flip().saturating_add(s.min_interval_s).max(w.health.latency.at.saturating_add(s.watch.answer_sample_s));
        let ends = w.armed_at.saturating_add(s.watch.window_s);
        let build = state.prebuild.is_none().then(|| prebuild_from(s, state));
        let due = settled.into_iter().chain([next, ends].into_iter().chain(build).filter(|_| waits)).filter(|at| *at > now).min()?;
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
        "last": state.last, "last_flip_at": state.last_flip_at, "build_job": state.build_job, "prebuild": state.prebuild, "rehearsal": state.rehearsal, "wake_at": state.wake_at, "release_lag": state.lag, "release_proof": state.release_proof, "watch_ends": state.watch_ends, "owed_pages": state.owed_pages, "page_seat": s.page_seat,
        "lag_page": crate::releaselag::read_page_memory(&s.estate_root.join(crate::releaselag::LAG_PAGE_NAME)),
        "lag_settings": s.lag,
        "pinned_release_units": pinned_units,
        "stale_resident_daemons": stale_daemons,
    }))
}

/// The rehearsal a standing row made of main's newest sound commit, in the status line's words: the commit, the release
/// it was rehearsed beside, whether its release is staged, when it started and what its staging proof answered. `None`
/// when no row holds the switch, when nothing was rehearsed, or when its start is older than
/// `hold_rehearsal_s` (7200 s): a stale rehearsal names nothing here, because a line that says the switch is being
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
    format!("; watch armed for watch_s {} ({rates})", s.window_s)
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
        return (format!("; the watch on {} closed: watch_s is 0", short(&w.sha)), None)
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
///
/// `built`: this follower built the programs just now, so a record it writes says how (`release_build`).
fn reconcile_manifest(
    rel: &Path,
    sha: &str,
    default_repo: Option<&Path>,
    now: u64,
    built: bool,
) -> Result<(), String> {
    let how = || built.then(|| ("release_build".to_owned(), serde_json::Value::from(crate::release_follower_build::BUILT_WITH)));
    let door_settings = crate::door::DoorSettings::default();
    let manifest_path = rel.join(&door_settings.manifest_filename);
    match fleetd_infra::fs::read_regular(&manifest_path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            crate::door::write_staged_manifest(
                rel,
                sha,
                crate::door::Channel::Prod,
                default_repo,
                how().into_iter().collect(),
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
                let mut extra: BTreeMap<_, _> = how().into_iter().collect();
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
    match reconcile_manifest(rel, &sha, None, fleetd_infra::time::now_epoch() as u64, false) {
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
    let compiled = !rel.join("bin/fleetd").exists();
    if compiled {
        pinned_client(wt)?;
        use crate::release_follower_build::{build, BuildFailure};
        let generation = state.build_generation.get(sha).copied().unwrap_or_default();
        let state_path = s.estate_root.join("follow-state.json");
        let started = std::time::Instant::now();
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
        let run = |words: &[String], dir: &Path| {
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
    reconcile_manifest(&rel, sha, Some(s.repo.as_path()), now, compiled)?;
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
        if let Some(why) = newer_intent(host, s, sha, clock)? { return Ok(why); }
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
            sha: sha.to_owned(), previous: live.to_owned(), armed_at: clock.now(), flipped_at: flip_at,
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
        let after = now.saturating_sub(open.flip());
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
#[path = "release_follower_tests.rs"]
mod tests;
