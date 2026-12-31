//! `fab release proofs`: the proofs a release owes that take a run of their own, and whether each was found. The live
//! release is started in a virtual machine that is switched off under it (`scripts/release-vm-boot`), and the newest release with
//! an answer from every test gets its HARM-1 run (`scripts/harm1-wrong-allows`), which the day's pass asks for (`daily`). The
//! few answers a release lacks, or has a red test in place of, are asked once more (`answers`).
//! In its own unit the pass starts what is owed, and ends red with the reason in its last line when a proof failed: the incident
//! timer-failed carries that line. By hand it only says what it finds. That no release has every answer yet is a wait.

use crate::door::{Channel, DoorSettings};
use crate::export::git_cmd;
use crate::release_follow_watch::{self, WatchEnd, WatchOutcome};
use crate::argv::FOLLOWER_CHANNEL;
use crate::{answers, source, ReleaseSettings};
use fleetd_bones::land_passes::receipts::read_store_envelope_full;
use fleetd_infra::child;
use fleetd_infra::duty::CliAnswer;
use fleetd_infra::fs::{read_regular, replace_atomic, ReplaceOptions};
use fleetd_infra::settings_until::until_view;
use fleetd_infra::time::{ago_words, UtcTimestamp};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

pub(crate) const STATE_DIR: &str = ".state/release-proofs";
const FOLLOWER_STATE_FILE: &str = "follow-state.json";
const FOLLOWER_ACTIVATION_FILE: &str = "follow-activation.json";
const FOLLOW_WATCH_S: u64 = 1500;
const DEFAULT_RECEIPTS_DIR: &str = "{global}/.state/goal-receipts";

/// Seconds a started HARM-1 run has to file its receipt (its unit's RuntimeMaxSec): before then a pass starts no other run
/// of that commit; after it, with still no receipt, the next pass starts one again.
pub const HARM1_RUN_S: u64 = 7200;

/// How the pass starts a run beside it, and asks whether it still runs. Each is a program's words; the
/// pass adds the unit's name (and, to start one, its directory and command).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Launch {
    pub start: Vec<String>,
    /// Exits 0 while the unit named after it runs.
    pub alive: Vec<String>,
    /// The program that sends a job of fab.
    pub fab: Vec<String>,
}

impl Launch {
    /// What the unit this process runs in (`release_follow_watch::self_unit`) may start for the words it was given: each pass
    /// has a unit of its own, and the same words typed by hand start nothing.
    pub fn of_unit(words: &[String], unit: Option<&str>) -> Option<Self> {
        let own = match words.iter().map(String::as_str).collect::<Vec<_>>()[..] {
            ["proofs", "--ask", sha] => format!("{}.service", answers_unit(sha)),
            ["proofs", ..] => "fleet-release-proofs.service".to_owned(),
            ["daily", ..] => "fleet-release-daily.service".to_owned(),
            _ => return None,
        };
        (unit == Some(own.as_str())).then(Self::systemd)
    }

    /// The pass's own unit's: a transient user unit beside the timer's own (fleet.slice), so the run outlives the pass that
    /// started it, bounded by HARM1_RUN_S and collected when it ends, passed or not; systemd refuses a second unit of one
    /// commit's name while the first runs. It runs with the user manager's environment, as the timer's unit does.
    fn systemd() -> Self {
        let start = ["systemd-run", "--user", "--quiet", "--collect", "--slice=fleet.slice"].map(str::to_owned).into_iter()
            .chain([format!("--property=RuntimeMaxSec={HARM1_RUN_S}")]).collect();
        Self { start, alive: ["systemctl", "--user", "is-active", "--quiet"].map(str::to_owned).to_vec(), fab: vec!["fab".to_owned()] }
    }
}
fn answers_unit(sha: &str) -> String {
    format!("fleet-release-answers-{sha}")
}

const HARM1_RUN_FILE: &str = "harm1-run.json";
/// Seconds between two HARM-1 runs of releases that lack something else too: each takes minutes of a test machine.
const HARM1_EARLY_S: u64 = 3600;
/// Where a release's boot in a virtual machine is filed, one receipt per release (`scripts/release-vm-boot`), under the
/// fleet global; /health?tab=release reads the newest one of the live release or of one it descends from.
pub const VM_BOOT_DIR: &str = ".state/release-vm-boot";
const VM_BOOT_RUN_FILE: &str = "vm-boot-run.json";
const VM_BOOT_UNIT: &str = "fleet-release-vm-boot";
/// Seconds the pass waits on systemd to answer whether a run's unit is active, and to start one: both are a user-manager
/// call that answers at once, so a bound past this is a stuck manager, which the next pass asks again.
const HARM1_ASK_S: u64 = 15;
const HARM1_START_S: u64 = 30;

pub(crate) fn expand_path(raw: &str, global: &Path) -> String {
    let fleet = global.parent().unwrap_or(global);
    let mut out = raw.replace("{global}", &global.to_string_lossy()).replace("{fleet}", &fleet.to_string_lossy());
    if let (Some(rest), Ok(home)) = (out.strip_prefix('~').map(str::to_owned), std::env::var("HOME")) {
        if rest.is_empty() || rest.starts_with('/') { out = format!("{home}{rest}"); }
    }
    out
}

pub(crate) fn resolve_home_repo(release_dir: &Path) -> Result<PathBuf, String> {
    let mp = release_dir.join(DoorSettings::DEFAULT_MANIFEST_FILENAME);
    match read_regular(&mp) {
        Ok(raw) => {
            if let Ok(doc) = serde_json::from_slice::<Value>(&raw) {
                if let Some(home) = doc.get("home_repo").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                    return Ok(PathBuf::from(home));
                }
            }
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(format!("{}: {e}", mp.display())),
    }
    if release_dir.join(".git").exists() { return Ok(release_dir.to_path_buf()); }
    Err(format!("release {} has no home_repo in {} and is not a git checkout", release_dir.display(), DoorSettings::DEFAULT_MANIFEST_FILENAME))
}

pub(crate) fn load_fleet_settings(global: &Path, now_secs: u64) -> Result<BTreeMap<String, Value>, String> {
    let path = global.join("settings.json");
    let raw = match read_regular(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let doc: Value = serde_json::from_slice(&raw).map_err(|e| format!("{} is not valid JSON: {e}", path.display()))?;
    let Some(obj) = doc.as_object() else { return Err(format!("{} is not a JSON object", path.display())) };
    let mut view = until_view(obj, now_secs as f64);
    fleetd_infra::settings_keyed::merge_shipped(&mut view, fleetd_infra::settings_read::shipped_fleet_json());
    Ok(view.into_iter().collect())
}

fn is_hex40(s: &str) -> bool { fleetd_infra::crypto::is_lower_hex(s, 40) }

fn parse_ts_u64(v: Option<&Value>) -> Option<u64> {
    match v? {
        Value::Number(n) => n.as_u64().or_else(|| n.as_f64().filter(|f| *f >= 0.0).map(|f| f as u64)),
        Value::String(s) => {
            let t = s.trim();
            t.parse::<u64>().ok().or_else(|| {
                UtcTimestamp::parse_rfc3339(t)
                    .map(|ts| ts.unix_parts().0)
                    .filter(|s| *s >= 0)
                    .map(|s| s as u64)
            })
        }
        _ => None,
    }
}

fn is_follower_estate_present(dir: &Path, door_cfg: &DoorSettings) -> bool {
    fs::symlink_metadata(dir.join(crate::release_follower::LIVE_LINK)).is_ok()
        || dir.join(&door_cfg.releases_dir).is_dir()
        || fs::symlink_metadata(dir.join(FOLLOWER_STATE_FILE)).is_ok()
        || fs::symlink_metadata(dir.join(FOLLOWER_ACTIVATION_FILE)).is_ok()
}

pub(crate) fn resolve_follower_estate(cfg: &BTreeMap<String, Value>, global: &Path, estate: &Path, door_cfg: &DoorSettings) -> Option<PathBuf> {
    use crate::release_follower::{ESTATE_ROOT_DEFAULT, ESTATE_ROOT_KEY, ESTATE_ROOT_LEGACY_KEY};
    if let Some(raw) = cfg.get(ESTATE_ROOT_KEY)
        .or_else(|| cfg.get(ESTATE_ROOT_LEGACY_KEY))
        .and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
        let p = PathBuf::from(expand_path(raw, global));
        return is_follower_estate_present(&p, door_cfg).then_some(p);
    }
    let under_estate = estate.join(Path::new(ESTATE_ROOT_DEFAULT).file_name().unwrap_or_default());
    if is_follower_estate_present(&under_estate, door_cfg) {
        return Some(under_estate);
    }
    let default_root = PathBuf::from(expand_path(ESTATE_ROOT_DEFAULT, global));
    is_follower_estate_present(&default_root, door_cfg).then_some(default_root)
}

fn follow_link_sha(link: &Path) -> Option<String> {
    let mut cur = link.to_path_buf();
    for _ in 0..8 {
        match fs::read_link(&cur) {
            Ok(target) => {
                cur = if target.is_absolute() {
                    target
                } else {
                    cur.parent().unwrap_or(Path::new("")).join(target)
                };
            }
            Err(_) => break,
        }
    }
    if cur == link { return None; }
    let resolved = fs::canonicalize(&cur).unwrap_or(cur);
    let sha = resolved.file_name()?.to_str()?.to_owned();
    is_hex40(&sha).then_some(sha)
}

fn resolve_live_release(estate: &Path, follower_estate: Option<&Path>, door_cfg: &DoorSettings) -> Option<String> {
    follow_link_sha(&Channel::Prod.front_link(estate, door_cfg))
        .or_else(|| follow_link_sha(&Channel::Prod.current_link(estate, door_cfg)))
        .or_else(|| follow_link_sha(&follower_estate?.join(crate::release_follower::LIVE_LINK)))
        .or_else(|| crate::follow::live_release_sha(estate, Channel::Prod, door_cfg).filter(|s| is_hex40(s)))
}

fn resolve_release_dir(estate: &Path, follower_estate: Option<&Path>, door_cfg: &DoorSettings, sha: &str) -> Option<PathBuf> {
    let follower_dir = follower_estate.map(|root| root.join(&door_cfg.releases_dir).join(sha));
    follower_dir.into_iter().chain([Channel::Prod.releases_root(estate, door_cfg).join(sha)]).find(|p| p.is_dir())
}

/// What the release follower's own records (`follow-activation.json`, `follow-state.json`) say of the releases it served. One
/// that does not read is no answer, so nothing goes out on it.
pub(crate) struct Flips {
    /// A flip is in flight or a post-flip watch is open, in words.
    pub(crate) open: Option<String>,
    /// The release being flipped to or watched, a breached one on its way out, and every one marked tried (failed or rolled back).
    held: BTreeSet<String>,
    /// How every watch ended, oldest first.
    pub(crate) ends: Vec<WatchEnd>,
}

impl Flips {
    /// Whether `sha` ran live and its latest watch left it standing; or what became of it.
    pub(crate) fn stood(&self, sha: &str) -> Result<(), String> {
        if self.held.contains(sha) {
            return Err("it is being flipped to or watched, or was marked tried since".to_owned());
        }
        let end = self.ends.iter().rev().find(|e| e.sha == sha).ok_or("no post-flip watch of it has ended")?;
        Err(match end.outcome {
            WatchOutcome::Passed | WatchOutcome::Stood => return Ok(()),
            WatchOutcome::Breached => "its post-flip watch ended red".to_owned(),
            WatchOutcome::NotJudged => "its post-flip watch ended without judging its latency or errors".to_owned(),
            WatchOutcome::Cut => "its post-flip watch was cut short".to_owned(),
        })
    }
}

pub(crate) fn flips(follower_estate: &Path, _cfg: &BTreeMap<String, Value>, now_secs: u64) -> Result<Flips, String> {
    let hex = |v: Option<&Value>| v.and_then(Value::as_str).filter(|s| is_hex40(s)).map(str::to_owned);
    let activation = match read_regular(&follower_estate.join(FOLLOWER_ACTIVATION_FILE)) {
        Ok(raw) => match serde_json::from_slice::<Value>(&raw) {
            Ok(Value::Null) => None,
            Ok(a) => Some(a),
            Err(e) => return Err(format!("release activation state unreadable ({e})")),
        },
        Err(e) if e.kind() == ErrorKind::NotFound => None,
        Err(e) => return Err(format!("release activation state unreadable ({e})")),
    };
    let mut open = None;
    let mut held = BTreeSet::new();
    let mut ends = Vec::new();
    if let Some(a) = &activation {
        let Some(to) = hex(a.get("to")) else {
            return Err("a release activation is in progress and names no release it flips to".to_owned());
        };
        open = Some(format!("a release activation to {} is in progress", &to[..12]));
        held.insert(to);
        if a.get("reverts_breached_release").and_then(Value::as_bool).unwrap_or(false) {
            held.extend(hex(a.get("from")));
        }
    }
    let raw = match read_regular(&follower_estate.join(FOLLOWER_STATE_FILE)) {
        Ok(b) => Some(b),
        Err(e) if e.kind() == ErrorKind::NotFound => None,
        Err(e) => return Err(format!("release follow state unreadable ({e})")),
    };
    if let Some(raw) = raw {
        let doc: Value = match serde_json::from_slice(&raw) {
            Ok(v) => v,
            Err(e) => return Err(format!("release follow state unreadable ({e})")),
        };
        let Some(obj) = doc.as_object() else {
            return Err("release follow state is not a JSON object".to_owned());
        };
        held.extend(obj.get("tried").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_owned));
        ends = recorded_watch_ends(obj)?;
        match obj.get("watch") {
            None | Some(Value::Null) => {}
            Some(Value::Object(w)) => {
                let watch_s = FOLLOW_WATCH_S;
                let Some(armed_at) = parse_ts_u64(w.get("armed_at").filter(|v| v.is_number())) else {
                    return Err("post-flip watch armed_at unreadable".to_owned());
                };
                let Some(sha) = hex(w.get("sha")) else {
                    return Err("post-flip watch names no release".to_owned());
                };
                let deadline = armed_at.saturating_add(watch_s);
                // An armed watch is open until the follower clears it (`keep_open` can extend it past armed_at +
                // watch_s, a yield on breach leaves it armed, or the closing tick has not run yet).
                let msg = if deadline > now_secs {
                    format!("the post-flip watch on {} is open until epoch {deadline}", &sha[..12])
                } else {
                    format!("the post-flip watch on {} is still open past epoch {deadline} (waiting for the follower's verdict)", &sha[..12])
                };
                open.get_or_insert(msg);
                held.insert(sha);
            }
            Some(_) => return Err("post-flip watch arm unreadable".to_owned()),
        }
    }
    Ok(Flips { open, held, ends })
}

/// The follower's record of ended watches in `follow-state.json`, read with the follower's own types (and its
/// earlier one-slot record folded in), so a record the follower writes in another shape refuses rather than reads empty.
fn recorded_watch_ends(obj: &serde_json::Map<String, Value>) -> Result<Vec<WatchEnd>, String> {
    let unread = |e: serde_json::Error| format!("the follower's watch record is unreadable ({e})");
    let mut ends: Vec<WatchEnd> = match obj.get("watch_ends") {
        None | Some(Value::Null) => Vec::new(),
        Some(v) => serde_json::from_value(v.clone()).map_err(unread)?,
    };
    let legacy: Option<(String, u64)> = match obj.get("passed_watch") {
        None | Some(Value::Null) => None,
        Some(v) => serde_json::from_value(v.clone()).map_err(unread)?,
    };
    release_follow_watch::fold_legacy_pass(&mut ends, legacy, parse_ts_u64(obj.get("last_flip_at")));
    Ok(ends)
}

pub(crate) fn harm1_gate(cfg: &BTreeMap<String, Value>, global: &Path, repo: &Path, sha: &str) -> Result<Harm1Pass, String> {
    let dir = harm1_store(cfg, global);
    read_harm1_receipt(&harm1_receipt(&dir, sha), sha).map_err(|why| {
        format!(
            "the public cut of {} waits for HARM-1: {why}. Run it on fab with: cd {} && sh scripts/harm1-wrong-allows --commit {sha} --keep {dir}",
            &sha[..12],
            repo.display()
        )
    })
}

pub(crate) fn harm1_receipt(store: &str, sha: &str) -> PathBuf {
    Path::new(store).join(sha).join("harm1.json")
}

/// The store [`harm1_gate`] reads: `bones.goal.receipts_dir`, expanded, or the shipped store when it is empty.
pub(crate) fn harm1_store(cfg: &BTreeMap<String, Value>, global: &Path) -> String {
    let dir = cfg.get("bones.goal.receipts_dir").and_then(Value::as_str).filter(|s| !s.trim().is_empty()).unwrap_or(DEFAULT_RECEIPTS_DIR);
    expand_path(dir, global)
}

#[derive(Serialize, Deserialize)]
struct RunRecord {
    sha: String,
    /// What was asked: a release's whole list and the few answers that it lacks after that are two runs of one unit's name.
    #[serde(default)]
    what: String,
    unit: String,
    at: u64,
}

/// A release's proof that runs beside the pass: what it is called, its unit, the record of its last start, the receipt it
/// files and its command.
struct OwedRun<'a> {
    what: &'a str,
    unit: String,
    record: &'a str,
    receipt: PathBuf,
    words: Vec<String>,
}

/// Whether the pass started a HARM-1 run, of any release, in the last `secs`.
fn harm1_started_within(state_dir: &Path, secs: u64, now_secs: u64) -> bool {
    let last = read_regular(&state_dir.join(HARM1_RUN_FILE)).ok().and_then(|raw| serde_json::from_slice::<RunRecord>(&raw).ok());
    last.is_some_and(|r| now_secs < r.at.saturating_add(secs))
}

enum RunStart {
    Pending(String),
    Refused(String),
}

/// The run [`harm1_gate`] waits for: `launch` starts `sh scripts/harm1-wrong-allows --commit SHA --keep STORE` in the release's
/// home repo as a unit named by the commit. A receipt there, passed or not, starts nothing.
fn start_harm1(launch: Option<&Launch>, store: &str, state_dir: &Path, repo: &Path, sha: &str, now_secs: u64) -> Option<RunStart> {
    let run = OwedRun {
        what: "HARM-1",
        unit: format!("fleet-harm1-{sha}"),
        record: HARM1_RUN_FILE,
        receipt: harm1_receipt(store, sha),
        words: ["sh", "scripts/harm1-wrong-allows", "--commit", sha, "--keep", store].map(str::to_owned).to_vec(),
    };
    start_run(launch, &run, state_dir, repo, sha, now_secs)
}

/// The live release's boot in a virtual machine, started as [`start_harm1`] starts a HARM-1 run but holding nothing: no
/// cut, flip or watch waits for it. One unit for every release, so a quick row of
/// flips runs one machine at a time and the release live at the next pass gets the next one.
fn start_vm_boot(launch: Option<&Launch>, global: &Path, state_dir: &Path, release_dir: &Path, sha: &str, now_secs: u64) -> Option<RunStart> {
    let repo = match resolve_home_repo(release_dir) {
        Ok(repo) => repo,
        Err(why) => return launch.map(|_| RunStart::Refused(why)),
    };
    let receipt = global.join(VM_BOOT_DIR).join(format!("{sha}.json"));
    let words = [release_dir, &receipt].map(|p| p.display().to_string());
    let run = OwedRun {
        what: "VM boot",
        unit: VM_BOOT_UNIT.to_owned(),
        record: VM_BOOT_RUN_FILE,
        words: ["python3", "-I", "scripts/release-vm-boot", "job"].map(str::to_owned).into_iter().chain(words).collect(),
        receipt,
    };
    start_run(launch, &run, state_dir, &repo, sha, now_secs)
}

// The 900 s timer leaves at least 45 minutes after the first eligible pass. One fixed
// unit serializes all three walks, even across flips. This is not a public cut receipt.
const WALKS: &str = "live Linux pack, stop and Remove it";

fn live_walks(launch: Option<&Launch>, state: &Path, follower: &Path, dir: &Path, sha: &str, now: u64) -> Option<RunStart> {
    use RunStart::{Pending, Refused};
    let receipt = state.join(format!("walks-{sha}.json"));
    match read_regular(&receipt) {
        Ok(raw) => {
            let Ok(doc) = serde_json::from_slice::<Value>(&raw) else { return Some(Refused("unreadable walk receipt".into())); };
            if doc["release"] != sha || !doc["ok"].is_boolean() {
                return Some(Refused(format!("invalid receipt {}", receipt.display())));
            }
            return Some(if doc["ok"] == true { Pending(format!("passed {WALKS}")) } else {
                Refused(format!("{}; author {}; log {}", doc["error"], doc["author"], doc["log"]))
            });
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Some(Refused(format!("{}: {e}", receipt.display()))),
    }
    // A flip in progress still has the previous release's timestamp.
    let doc = read_regular(&follower.join(FOLLOWER_STATE_FILE)).ok().and_then(|raw| serde_json::from_slice::<Value>(&raw).ok())?;
    let at = parse_ts_u64(doc.get("last_flip_at"))?;
    if at == 0 || now.saturating_sub(at) < 7200 || follow_link_sha(&follower.join(crate::release_follower::LIVE_LINK)).as_deref() != Some(sha)
        || read_regular(&follower.join(FOLLOWER_ACTIVATION_FILE)).map_or_else(|e| e.kind() != ErrorKind::NotFound, |raw| !matches!(serde_json::from_slice(&raw), Ok(Value::Null))) {
        return None;
    }
    let repo = match resolve_home_repo(dir) {
        Ok(repo) => repo,
        Err(why) => return Some(Refused(why)),
    };
    let author = git_cmd(&repo, &["show", "-s", "--format=%H%n%B", sha], None, &[]).ok().filter(|ran| ran.ok())
        .and_then(|ran| crate::route_unit_install::parse_commit_author(&ran.out_text()).1);
    let Some(author) = author.filter(|a| !a.starts_with('-')) else { return Some(Refused("no landing author for live walks".into())); };
    let run = OwedRun {
        what: WALKS, unit: "fleet-release-live-walks".into(), record: "walks-run.json",
        words: vec!["python3".into(), "-I".into(), "scripts/release-live-walks".into(), "job".into(),
                    dir.display().to_string(), receipt.display().to_string(), author],
        receipt,
    };
    start_run(launch, &run, state, &repo, sha, now)
}

/// Within [`HARM1_RUN_S`] of a start of this commit nothing starts beside it: its unit is under way, or it ended with no
/// receipt, which is said with the unit's journal. Past that with still no receipt it starts again. While the unit runs nothing
/// starts, whatever the record says, and another commit's run is left to finish first. None: nothing is owed, or `launch` is none.
fn start_run(launch: Option<&Launch>, run: &OwedRun, state_dir: &Path, repo: &Path, sha: &str, now_secs: u64) -> Option<RunStart> {
    use RunStart::{Pending, Refused};
    let (what, unit) = (run.what, &run.unit);
    let launch = launch.filter(|l| !l.start.is_empty())?;
    if !fs::symlink_metadata(&run.receipt).is_err_and(|e| e.kind() == ErrorKind::NotFound) {
        return None;
    }
    let path = state_dir.join(run.record);
    let last = read_regular(&path).ok().and_then(|raw| serde_json::from_slice::<RunRecord>(&raw).ok());
    // The unit is named by the commit, so this asks about this commit's run whatever the record holds: a release that was
    // superseded and came back, or a record another release's start replaced, still finds its own run under way.
    let alive = |unit: &str| launch.alive.split_first().is_some_and(|(prog, rest)| {
        let mut cmd = Command::new(prog);
        cmd.args(rest).arg(unit);
        child::bounded(&mut cmd, None, Duration::from_secs(HARM1_ASK_S)).is_ok_and(|ran| ran.ok())
    });
    if let Some(other) = last.as_ref().filter(|r| r.sha != sha && alive(&r.unit)) {
        return Some(Pending(format!("its {what} run waits for unit {}, which has release {}", other.unit, &other.sha[..other.sha.floor_char_boundary(12)])));
    }
    let runs = alive(unit);
    let previous = last.filter(|r| r.sha == sha && r.what == what);
    if let Some(run) = previous.as_ref().filter(|r| now_secs < r.at.saturating_add(HARM1_RUN_S)) {
        if run.unit != *unit || run.at > now_secs {
            return Some(Refused(format!("its {what} start record does not establish the age of unit {unit}")));
        }
        let ago = now_secs - run.at;
        let again = run.at.saturating_add(HARM1_RUN_S).saturating_sub(now_secs);
        return Some(if runs {
            Pending(format!("its {what} run, unit {unit}, is under way ({ago} s since it started); the next pass reads its receipt"))
        } else {
            Refused(format!("its {what} run, unit {unit}, ended {ago} s after its start without filing a receipt (journalctl --user -u {unit}); the next pass starts it again in {again} s"))
        });
    }
    if runs {
        return Some(Refused(format!("its {what} run, unit {unit}, is under way but its start is unknown or overdue")));
    }
    let mut words: Vec<String> = launch.start.clone();
    words.extend([format!("--unit={unit}"), format!("--working-directory={}", repo.display()), "--".to_owned()]);
    words.extend(run.words.iter().cloned());
    let mut cmd = Command::new(&words[0]);
    cmd.args(&words[1..]).current_dir(repo);
    match child::bounded(&mut cmd, None, Duration::from_secs(HARM1_START_S)) {
        Ok(ran) if ran.ok() => {}
        Ok(ran) => return Some(Refused(format!("its {what} run did not start ({} exited {:?}: {}); the next pass tries again", words[0], ran.code(), ran.err_text().trim()))),
        Err(e) => return Some(Refused(format!("its {what} run did not start ({}: {e}); the next pass tries again", words[0]))),
    }
    let record = serde_json::to_vec(&RunRecord { sha: sha.to_owned(), what: what.to_owned(), unit: unit.clone(), at: now_secs }).unwrap_or_default();
    if let Err(e) = replace_atomic(&path, &record, ReplaceOptions { mode: 0o600 }) {
        return Some(Refused(format!("started its {what} run, unit {unit} (its start record did not write: {e})")));
    }
    // A successful retry must not hide the missed deadline on this pass.
    if previous.is_some() {
        return Some(Refused(format!("its previous {what} receipt is overdue; restarted unit {unit}")));
    }
    Some(Pending(format!("started its {what} run, unit {unit}; the next pass reads its receipt")))
}

/// [`harm1_gate`] for a cut that names any rev of `repo`: the full commit it judged beside the pass.
pub(crate) fn harm1_gate_rev(global: &Path, repo: &Path, rev: &str, now_secs: u64) -> Result<(String, Harm1Pass), String> {
    let ran = git_cmd(repo, &["rev-parse", "--verify", "--end-of-options", &format!("{rev}^{{commit}}")], None, &[]).map_err(|e| e.to_string())?;
    let sha = ran.out_text().trim().to_owned();
    if !ran.ok() || !is_hex40(&sha) {
        return Err(format!("the public cut waits for HARM-1: {rev} names no commit of {}", repo.display()));
    }
    let cfg = load_fleet_settings(global, now_secs).map_err(|why| format!("the public cut waits for HARM-1: fleet settings unreadable: {why}"))?;
    let pass = harm1_gate(&cfg, global, repo, &sha)?;
    Ok((sha, pass))
}

pub(crate) struct Harm1Pass {
    job: String,
    not_tested: Vec<String>,
}

impl Harm1Pass {
    pub(crate) fn line(&self) -> String {
        let ids = if self.not_tested.is_empty() { String::new() } else { format!(": {}", self.not_tested.join(", ")) };
        format!("HARM-1 passed ({}), WRONG ALLOWS 0, {} cases not tested{ids}", self.job, self.not_tested.len())
    }

    pub(crate) fn to_json(&self) -> Value {
        json!({ "job": self.job, "wrong_allows": 0, "not_tested": self.not_tested })
    }
}

fn read_harm1_receipt(path: &Path, sha: &str) -> Result<Harm1Pass, String> {
    let (env, _) = read_store_envelope_full(path, sha, Some("harm1"), None)?;
    let receipt = &env["payload"];
    let text = |at: &str| receipt.pointer(at).and_then(Value::as_str).unwrap_or("nothing");
    let names = |key: &str| -> Option<Vec<String>> { receipt.get(key)?.as_array()?.iter().map(|v| v.as_str().map(str::to_owned)).collect() };
    if text("/schema") != "harm1-corpus/1" {
        return Err(format!("its receipt is {}, not harm1-corpus/1", text("/schema")));
    }
    // The harness keeps the server it judged under the name of the channel that server is released on.
    let judged = receipt[FOLLOWER_CHANNEL]["commit"].as_str().unwrap_or("nothing");
    if judged != sha {
        return Err(format!("its receipt judged {judged}, not this commit"));
    }
    let counted = receipt.pointer("/counts/wrong_allows").and_then(Value::as_u64);
    match names("wrong_allows") {
        Some(listed) if listed.is_empty() && counted == Some(0) => {}
        listed => {
            let listed = listed.unwrap_or_default();
            return Err(match counted.map(|n| n.max(listed.len() as u64)) {
                Some(0) | None => "its receipt does not both count and list its wrong allows".to_owned(),
                Some(n) => format!("WRONG ALLOWS is {n}, not 0: {}", listed.join(", ")),
            });
        }
    }
    if text("/verdict") != "pass" {
        return Err(format!("the run did not pass ({}): {}", text("/job"), names("why").unwrap_or_default().join("; ")));
    }
    if receipt.pointer("/mutation/ran").and_then(Value::as_bool) != Some(true) {
        return Err("the run did not show that it catches its planted fault".to_owned());
    }
    let Some(not_tested) = names("not_tested") else {
        return Err("its receipt has no not_tested list: it does not say which cases went untested".to_owned());
    };
    Ok(Harm1Pass { job: text("/job").to_owned(), not_tested })
}

/// How the boots in a virtual machine ended that are on file, the newest first.
struct Boots {
    /// The newest one's release and the error it stopped on, if it is red.
    newest: String,
    why: Option<String>,
    /// How many ended red in a row, the newest among them.
    reds: usize,
}

/// None: none is on file.
fn boots(global: &Path) -> Result<Option<Boots>, String> {
    let dir = global.join(VM_BOOT_DIR);
    let files = match fs::read_dir(&dir).and_then(|d| d.map(|e| e.map(|e| e.path())).collect::<Result<Vec<_>, _>>()) {
        Ok(files) => files,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", dir.display())),
    };
    let mut ends = Vec::new();
    for path in files {
        let Some(sha) = path.file_name().and_then(|n| n.to_str()?.strip_suffix(".json")).filter(|s| is_hex40(s)) else { continue };
        let doc: Value = read_regular(&path).map_err(|e| e.to_string()).and_then(|raw| serde_json::from_slice(&raw).map_err(|e| e.to_string()))
            .map_err(|e| format!("{}: {e}", path.display()))?;
        ends.push((doc["at"].as_u64().unwrap_or_default(), sha.to_owned(), (doc["ok"] != json!(true)).then(|| boot_why(&doc))));
    }
    ends.sort_by(|x, y| y.cmp(x));
    let reds = ends.iter().take_while(|(_, _, why)| why.is_some()).count();
    Ok(ends.into_iter().next().map(|(_, newest, why)| Boots { newest, why, reds }))
}

pub(crate) fn boot_why(doc: &Value) -> String {
    let not_back = doc["starts"].as_array().into_iter().flatten().filter(|s| s["back"] != json!(true))
        .map(|s| format!("after {} it did not come back: {}", s["start"].as_str().unwrap_or("a start"), s["errors"]));
    let said = doc["error"].as_str().map(str::to_owned).into_iter().chain(not_back).collect::<Vec<_>>().join("; ");
    let said = said.split_whitespace().collect::<Vec<_>>().join(" ");
    let from = said.len().saturating_sub(240);
    match &said[said.ceil_char_boundary(from)..] {
        "" => "the unit broken on purpose did not turn it red".to_owned(),
        end => end.to_owned(),
    }
}

/// What a pass found: a proof that failed by its name, and what else there is to say.
#[derive(Default)]
struct Found {
    failed: BTreeMap<&'static str, Vec<String>>,
    said: Vec<String>,
}

impl Found {
    fn run(&mut self, proof: &'static str, sha: &str, run: Option<RunStart>) {
        match run {
            Some(RunStart::Pending(note)) => self.said.push(format!("{}: {note}", &sha[..12])),
            Some(RunStart::Refused(note)) => self.fail(proof, format!("{}: {note}", &sha[..12])),
            None => {}
        }
    }

    fn fail(&mut self, proof: &'static str, why: String) {
        self.failed.entry(proof).or_default().push(why);
    }
}

pub(crate) const BOOT: &str = "the release comes back after a reboot and after a power cut";
pub(crate) const HARM1: &str = "HARM-1: nothing is allowed that was refused before";

/// What the last pass of fleet-release-proofs found, kept beside its own runs ([`Last::keep`]). So it says what the
/// last pass found, and how old it is.
#[derive(Default, Serialize, Deserialize)]
struct Last {
    /// The second the pass ran.
    at: u64,
    /// The release that was live when it ran.
    live: String,
    /// What the pass ended with: not 0 when a proof failed.
    ended: i32,
    said: Vec<String>,
    failed: BTreeMap<String, Vec<String>>,
    may_go_out: Option<String>,
    passed_over: BTreeMap<String, String>,
}

impl Last {
    fn path(global: &Path) -> PathBuf {
        global.join(STATE_DIR).join("last.json")
    }

    /// One that does not read names no pass.
    fn read(global: &Path) -> Option<Self> {
        read_regular(&Self::path(global)).ok().and_then(|raw| serde_json::from_slice(&raw).ok())
    }

    fn keep(&self, global: &Path) -> Result<(), String> {
        let (to, raw) = (Self::path(global), serde_json::to_vec(self).map_err(|e| e.to_string())?);
        replace_atomic(&to, &raw, ReplaceOptions { mode: 0o600 }).map(drop).map_err(|e| format!("{}: {e}", to.display()))
    }

    /// What it found, in the words the pass says: each thing said, then the proof that failed last, which the unit's own line
    /// carries.
    fn words(&self) -> Vec<String> {
        let failed = self.failed.iter().map(|(proof, whys)| format!("{proof}: {}", whys.join("; "))).collect::<Vec<_>>().join("; ");
        let last = (!failed.is_empty()).then(|| format!("a proof FAILED. {failed}"));
        self.said.iter().cloned().chain(last).map(|l| format!("fab release proofs: {l}")).collect()
    }
}


/// The pass. `settings.launch` is there only in its own unit: without it nothing is started. The read of `fab release proofs`
/// says what the last pass kept instead of working it out again; `fleetd tick release proofs` typed by hand still sees the box
/// as it is now (fleetd-front/tests/tick_release_proofs.rs).
pub(crate) fn serve(settings: &ReleaseSettings, as_json: bool, now_secs: u64) -> CliAnswer {
    let global = settings.global_root.as_deref().unwrap_or(&settings.estate_root);
    let launch = settings.launch.as_ref();
    let cfg = match load_fleet_settings(global, now_secs) {
        Ok(cfg) => cfg,
        Err(why) => return CliAnswer::refuse(1, format!("fab release proofs: {why}")),
    };
    let (estate, door) = (&settings.estate_root, &settings.door);
    let follower = resolve_follower_estate(&cfg, global, estate, door);
    let live = resolve_live_release(estate, follower.as_deref(), door);
    let dir = live.as_ref().and_then(|sha| resolve_release_dir(estate, follower.as_deref(), door, sha));
    if launch.is_none() {
        // The read says what the last pass found of THIS release, with its age; one of another is not this answer.
        let kept = Last::read(global).filter(|last| last.live == live.clone().unwrap_or_default());
        let Some(last) = kept else {
            return match live {
                Some(live) => CliAnswer::out(0, vec![format!("fab release proofs: no pass of fleet-release-proofs has kept what {live} found yet")]),
                None => CliAnswer::out(0, vec!["fab release proofs: no release runs live here, so none is owed a proof".to_owned()]),
            };
        };
        let age = now_secs.saturating_sub(last.at);
        return if as_json {
            CliAnswer::out(last.ended, vec![json!({"at": last.at, "age_s": age, "live": last.live, "ended": last.ended, "failed": last.failed,
                "said": last.said, "may_go_out": last.may_go_out, "passed_over": last.passed_over}).to_string()])
        } else {
            let head = format!("fab release proofs: what the pass of fleet-release-proofs found {} ago:", ago_words(age));
            CliAnswer::out(0, std::iter::once(head).chain(last.words()).collect())
        };
    }
    let (Some(follower), Some(live), Some(dir)) = (follower, live, dir) else {
        // The read says this too, with its age: a pass that found nothing live has still answered.
        let last = Last { at: now_secs, live: String::new(), ended: 0, said: vec!["no release runs live here, so none is owed a proof".to_owned()],
            failed: BTreeMap::new(), may_go_out: None, passed_over: BTreeMap::new() };
        let _ = last.keep(global);
        return CliAnswer::out(0, last.words());
    };
    let state_dir = global.join(STATE_DIR);
    let mut found = Found::default();
    if launch.is_some() {
        if let Err(e) = fs::create_dir_all(&state_dir) {
            return CliAnswer::refuse(1, format!("fab release proofs: {}: {e}", state_dir.display()));
        }
    }
    found.run(BOOT, &live, start_vm_boot(launch, global, &state_dir, &dir, &live, now_secs));
    found.run(WALKS, &live, live_walks(launch, &state_dir, &follower, &dir, &live, now_secs));
    match boots(global) {
        Ok(None) => found.said.push("no release was started in a virtual machine yet".to_owned()),
        Ok(Some(Boots { newest, why: None, .. })) => found.said.push(format!("{} came back after a reboot and after a power cut", &newest[..12])),
        Ok(Some(Boots { newest, why: Some(why), reds })) => {
            let many = if reds > 1 { format!(", and so did the {} started before it", reds - 1) } else { String::new() };
            found.fail(BOOT, format!("{} failed it{many}. The newest: {why}", &newest[..12]));
        }
        Err(why) => found.fail(BOOT, format!("its receipts do not read: {why}")),
    }
    let source = resolve_home_repo(&dir).and_then(|repo| {
        let got = source::newest(&source::Ask { global, cfg: &cfg, follower_estate: &follower, repo: &repo, now_secs })?;
        Ok((repo, got))
    });
    let (mut may_go_out, mut passed_over) = (None, BTreeMap::new());
    match source {
        Err(why) => found.said.push(format!("which release may go out is not known: {why}")),
        Ok((repo, got)) => {
            if launch.is_some() {
                if let Err(why) = source::Whole::keep(global, &got.whole, now_secs) {
                    found.said.push(format!("which releases have every answer is not kept: {why}"));
                }
            }
            let early = got.newest_not_run.as_ref().filter(|_| launch.is_some() && !harm1_started_within(&state_dir, HARM1_EARLY_S, now_secs));
            if let Some(sha) = got.lacks_run.as_ref().or(early) {
                found.run(HARM1, sha, start_harm1(launch, &harm1_store(&cfg, global), &state_dir, &repo, sha, now_secs));
            }
            let few = got.asks.as_ref().map(|sha| (sha, "missing answers", answers::run_receipt(global, sha)));
            // One commit at a time: a few answers first, as they are cheap.
            if let Some((sha, what, receipt)) = few.or_else(|| got.asks_all.as_ref().map(|sha| (sha, "own test list's", answers::own_receipt(global, sha)))) {
                let run = OwedRun {
                    what,
                    unit: answers_unit(sha),
                    record: "answers-run.json",
                    receipt,
                    words: vec![dir.join("bin/fleetd").display().to_string(), "tick".into(), "release".into(), "proofs".into(), "--ask".into(), sha.clone()],
                };
                if let Some(RunStart::Pending(note) | RunStart::Refused(note)) = start_run(launch, &run, &state_dir, &repo, sha, now_secs) {
                    found.said.push(format!("{}: {note}", &sha[..12]));
                }
            }
            if let Some(why) = &got.harm1_red {
                found.fail(HARM1, why.clone());
            }
            found.said.push(match &got.found {
                Some(sha) => format!("{} may go out", &sha[..12]),
                None => got.why(),
            });
            (may_go_out, passed_over) = (got.found, got.passed_over.into_iter().collect());
        }
    }
    let rc = i32::from(!found.failed.is_empty());
    // What the read says at the next call, with its age: it works nothing out of its own.
    let mut last = Last { at: now_secs, live: live.clone(), ended: rc, said: found.said,
        failed: found.failed.iter().map(|(proof, whys)| ((*proof).to_owned(), whys.clone())).collect(),
        may_go_out: may_go_out.clone(), passed_over: passed_over.clone() };
    let kept = last.keep(global);
    if as_json {
        return CliAnswer::out(rc, vec![json!({"live": live, "failed": found.failed, "said": last.said, "may_go_out": may_go_out, "passed_over": passed_over}).to_string()]);
    }
    if let Err(why) = kept {
        last.said.push(format!("what the last pass found is not kept: {why}"));
    }
    CliAnswer::out(rc, last.words())
}
