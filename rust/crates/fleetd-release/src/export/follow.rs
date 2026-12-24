
use super::{export_tree_with_runtime, git_cmd, scrub, ExportMode, ExportOptions, ExportRunOutcome, ResourceLimits};
use super::scrub::{ScrubClass, ScrubFinding};
use crate::door::{Channel, DoorSettings};
use crate::follow::write_last_decision;
use crate::release_follow_watch::{self, WatchEnd};
use fleetd_bones::land_passes::receipts::read_store_envelope_full;
use fleetd_infra::child;
use fleetd_infra::duty::CliAnswer;
use fleetd_infra::fs::{read_regular, replace_atomic, LockGuard, ReplaceOptions};
use fleetd_infra::settings_until::until_view;
use fleetd_infra::time::UtcTimestamp;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

pub const DEFAULT_TIMEOUT_S: u64 = 1800;
pub const DEFAULT_MEMORY_MAX_BYTES: u64 = 8_589_934_592;
pub const DEFAULT_TMP_DIR: &str = "{global}/tmp/export-follow";
pub const RESULT_LINE_PREFIX: &str = "EXPORT_FOLLOW_RESULT ";
pub const GUARDED_GITHUB_REPO: &str = "akapug/fleet";
pub const REDIRECTED_PRIVATE_REPO_ID: u64 = 1_481_891_433;
const GITHUB_API_TIMEOUT: Duration = Duration::from_secs(15);
const STATE_SUBDIR: &str = "export-follow";
const STATE_FILE: &str = "state.json";
const LOCK_FILE: &str = "run.lock";
const CANARY_STATE_REL: &str = ".state/release-canary.json";
const FOLLOWER_STATE_FILE: &str = "follow-state.json";
const FOLLOWER_ACTIVATION_FILE: &str = "follow-activation.json";
const FOLLOW_WATCH_S_KEY: &str = "release.follow.watch_s";
const WATCH_S_LEGACY_KEY: &str = "release.follow.watch_s";
const DEFAULT_FOLLOW_WATCH_S: u64 = 1500;
const REVIEW_SCRIPT: &str = "staging/naive_review.py";
const REVIEW_FINDINGS: &str = "staging/naive-review-findings.json";
const DEFAULT_RECEIPTS_DIR: &str = "{global}/.state/goal-receipts";
/// Seconds a started HARM-1 run has to file its receipt (its unit's RuntimeMaxSec): before then a pass starts no other run
/// of that commit; after it, with still no receipt, the next pass starts one again.
pub const HARM1_RUN_S: u64 = 7200;

/// How the export follow starts a release's HARM-1 run, and asks whether it still runs. Each is a program's words; the
/// pass adds the unit's name (and, to start one, its directory and command).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Harm1Launch {
    pub start: Vec<String>,
    /// Exits 0 while the unit named after it runs.
    pub alive: Vec<String>,
}

impl Harm1Launch {
    /// The release timer's: a transient user unit beside the timer's own (fleet.slice), so the run outlives the pass that
    /// started it, bounded by HARM1_RUN_S and collected when it ends, passed or not; systemd refuses a second unit of one
    /// commit's name while the first runs. It runs with the user manager's environment, as the timer's unit does.
    pub fn systemd() -> Self {
        let start = ["systemd-run", "--user", "--quiet", "--collect", "--slice=fleet.slice"].map(str::to_owned).into_iter()
            .chain([format!("--property=RuntimeMaxSec={HARM1_RUN_S}")]).collect();
        Self { start, alive: ["systemctl", "--user", "is-active", "--quiet"].map(str::to_owned).to_vec() }
    }
}
const HARM1_RUN_FILE: &str = "harm1-run.json";
/// Where a release's boot in a virtual machine is filed, one receipt per release (`scripts/release-vm-boot`), under the
/// fleet global; gate 10 reads the newest one of the live release or of one it descends from.
pub const VM_BOOT_DIR: &str = ".state/release-vm-boot";
const VM_BOOT_RUN_FILE: &str = "vm-boot-run.json";
const VM_BOOT_UNIT: &str = "fleet-release-vm-boot";
/// Seconds the pass waits on systemd to answer whether a run's unit is active, and to start one: both are a user-manager
/// call that answers at once, so a bound past this is a stuck manager, which the next pass asks again.
const HARM1_ASK_S: u64 = 15;
const HARM1_START_S: u64 = 30;
const MINTED_ACTIONS: [&str; 3] = ["deploy", "hotfix", "promote"];
const CANARY_TERMINAL: [&str; 4] = ["rolled-back", "superseded", "complete", "disabled"];

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ExportFollowCursor {
    pub last_exported_source: Option<String>,
    pub last_exported_commit: Option<String>,
    pub last_exported_at: Option<u64>,
    pub last_file_count: usize,
    pub last_target: Option<String>,
    pub last_refused_source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_refused_target: Option<String>,
    pub last_refused_at: Option<u64>,
    pub last_refusals: Vec<String>,
    // The display cursor can be reconstructed from a checkout. Only a scan can supply this receipt.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_scan: Option<ExportScan>,
    #[serde(flatten)] pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportScan {
    target: String,
    source: String,
    commit: String,
    refusals: usize,
    private_names: usize,
}

#[derive(Debug, Clone, Default)]
pub struct ExportFollowRunOpts {
    pub timer: bool,
    pub dry_run: bool,
    pub force: bool,
    pub public_cut: bool,
    pub public_repo: Option<String>,
    pub as_json: bool,
    pub fab_home: Option<PathBuf>,
    /// How a pass starts the HARM-1 run of its release ([`Harm1Launch::systemd`]); None starts none.
    pub harm1_launch: Option<Harm1Launch>,
}

fn fab_state_dir(fab_home: Option<&Path>) -> Option<PathBuf> {
    let fab = fab_home.map(Path::to_path_buf).or_else(fleetd_infra::fabhome::fab_home)?;
    Some(fab.join("_global").join(".state").join(STATE_SUBDIR))
}

fn expand_path(raw: &str, global: &Path) -> String {
    let fleet = global.parent().unwrap_or(global);
    let mut out = raw.replace("{global}", &global.to_string_lossy()).replace("{fleet}", &fleet.to_string_lossy());
    if let (Some(rest), Ok(home)) = (out.strip_prefix('~').map(str::to_owned), std::env::var("HOME")) {
        if rest.is_empty() || rest.starts_with('/') { out = format!("{home}{rest}"); }
    }
    out
}

fn load_fleet_settings(global: &Path, now_secs: u64) -> Result<BTreeMap<String, Value>, String> {
    let path = global.join("settings.json");
    let raw = match read_regular(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let doc: Value = serde_json::from_slice(&raw).map_err(|e| format!("{} is not valid JSON: {e}", path.display()))?;
    let Some(obj) = doc.as_object() else { return Err(format!("{} is not a JSON object", path.display())) };
    Ok(until_view(obj, now_secs as f64).into_iter().collect())
}

fn load_cursor(state_dir: &Path) -> Result<ExportFollowCursor, String> {
    let path = state_dir.join(STATE_FILE);
    let raw = match read_regular(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(ExportFollowCursor::default()),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    serde_json::from_slice(&raw).map_err(|e| format!("{}: {e}", path.display()))
}

fn save_cursor(state_dir: &Path, cursor: &ExportFollowCursor) -> Result<(), String> {
    let path = state_dir.join(STATE_FILE);
    fs::create_dir_all(state_dir).map_err(|e| format!("{}: {e}", state_dir.display()))?;
    let bytes = serde_json::to_vec_pretty(cursor).map_err(|e| e.to_string())?;
    replace_atomic(&path, &bytes, ReplaceOptions { mode: 0o600 }).map_err(|e| format!("{}: {e}", path.display()))
}

pub(super) fn is_hex40(s: &str) -> bool { s.len() == 40 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) }

fn pinned_candidate(cfg: &BTreeMap<String, Value>) -> Option<String> {
    let raw = cfg.get("bones.goal.candidate")?.as_str()?.trim();
    is_hex40(raw).then(|| raw.to_owned())
}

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

/// Read `<estate>/journal.jsonl` whole; any I/O or JSON error returns Err so callers defer fail-closed.
fn read_journal_rows(estate: &Path, door_cfg: &DoorSettings) -> Result<Vec<Value>, String> {
    let path = estate.join(&door_cfg.journal_filename);
    let raw = match read_regular(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let text = String::from_utf8(raw).map_err(|e| format!("{} is not UTF-8: {e}", path.display()))?;
    let mut rows = Vec::new();
    for (idx, line) in text.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() { continue; }
        let val: Value = serde_json::from_str(trimmed).map_err(|e| format!("{}:{} torn JSON: {e}", path.display(), idx + 1))?;
        if !val.is_object() { return Err(format!("{}:{} journal row is not an object", path.display(), idx + 1)); }
        rows.push(val);
    }
    Ok(rows)
}

fn canary_hold_reason(rows: &[Value], now_secs: u64) -> Option<String> {
    let mut deadline: Option<u64> = None;
    for row in rows {
        let action = row.get("action").and_then(Value::as_str).unwrap_or("");
        let chan = row.get("channel").and_then(Value::as_str).unwrap_or("production");
        if action != "flip-intent" || (chan != "production" && chan != "prod") { continue; }
        let Some(rc) = row.get("release_canary") else { continue };
        let Some(obj) = rc.as_object() else { return Some("a production flip-intent carries an unreadable release_canary".to_owned()); };
        let Some(window) = obj.get("window_s").and_then(Value::as_u64) else { return Some("a production flip-intent carries an unread canary window_s".to_owned()); };
        let Some(ts) = parse_ts_u64(row.get("ts")) else { return Some("a production flip-intent carries an unread ts".to_owned()); };
        if window == 0 { continue; }
        let end = ts.saturating_add(window);
        if end > now_secs && deadline.is_none_or(|d| end > d) { deadline = Some(end); }
    }
    deadline.map(|end| format!("a production flip's canary window is open until epoch {end}"))
}

fn canary_state_hold_reason(estate: &Path, now_secs: u64) -> Option<String> {
    let path = estate.join(CANARY_STATE_REL);
    let raw = match read_regular(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == ErrorKind::NotFound => return None,
        Err(e) => return Some(format!("the release canary cannot clear a review ({e})")),
    };
    let doc: Value = match serde_json::from_slice(&raw) {
        Ok(v) => v,
        Err(e) => return Some(format!("the release canary cannot clear a review ({e})")),
    };
    if doc.get("v").and_then(Value::as_u64) != Some(1) || !doc.get("rejected").is_some_and(Value::is_array) {
        return Some("the release canary cannot clear a review (release canary state unread)".to_owned());
    }
    let active = match doc.get("active") {
        Some(Value::Null) => return None,
        Some(Value::Object(obj)) => obj,
        _ => return Some("the release canary cannot clear a review (active canary arm unread)".to_owned()),
    };
    let Some(status) = active.get("state").and_then(Value::as_str) else {
        return Some("the release canary cannot clear a review (active canary state unread)".to_owned());
    };
    if CANARY_TERMINAL.contains(&status) { return None; }
    if status == "undo-pending" {
        return Some("the release canary cannot clear a review (rollback reconciliation is still pending)".to_owned());
    }
    if matches!(status, "watching" | "unknown" | "manual") {
        let Some(deadline) = parse_ts_u64(active.get("deadline").filter(|d| d.is_number())) else {
            return Some("the release canary cannot clear a review (active canary deadline unread)".to_owned());
        };
        if deadline > now_secs {
            return Some(format!("the release canary watches its release until epoch {deadline} (a load hold extended its window)"));
        }
        return None;
    }
    Some(format!("the release canary cannot clear a review (unknown canary state {status:?})"))
}

fn canary_hold_check(
    estate: &Path,
    follower_estate: Option<&Path>,
    cfg: &BTreeMap<String, Value>,
    door_cfg: &DoorSettings,
    now_secs: u64,
    target: Option<&str>,
) -> Result<Vec<Value>, String> {
    let rows = read_journal_rows(estate, door_cfg)
        .map_err(|why| format!("the door's journal cannot be read whole, so no canary window can be ruled out ({why})"))?;
    if let Some(hold) = canary_hold_reason(&rows, now_secs) { return Err(hold); }
    if let Some(hold) = canary_state_hold_reason(estate, now_secs) { return Err(hold); }
    if let Some(g5) = follower_estate {
        match flip_hold(g5, cfg, now_secs) {
            FlipHold::Clear => {}
            FlipHold::Whole(why) => return Err(why),
            FlipHold::Releases { why, held, .. } => if target.is_none_or(|t| held.contains(t)) { return Err(why) },
        }
        if let Some(t) = target {
            match watch_record_hold(g5, t) {
                Ok(None) => {}
                Ok(Some(why)) => return Err(why),
                Err(why) => return Err(format!("release follow state unreadable ({why})")),
            }
        }
    }
    Ok(rows)
}

fn is_follower_estate_present(dir: &Path, door_cfg: &DoorSettings) -> bool {
    fs::symlink_metadata(dir.join(crate::release_follower::LIVE_LINK)).is_ok()
        || dir.join(&door_cfg.releases_dir).is_dir()
        || fs::symlink_metadata(dir.join(FOLLOWER_STATE_FILE)).is_ok()
        || fs::symlink_metadata(dir.join(FOLLOWER_ACTIVATION_FILE)).is_ok()
}

fn resolve_follower_estate(cfg: &BTreeMap<String, Value>, global: &Path, estate: &Path, door_cfg: &DoorSettings) -> Option<PathBuf> {
    use crate::release_follower::{ESTATE_ROOT_DEFAULT, ESTATE_ROOT_KEY, ESTATE_ROOT_LEGACY_KEY};
    if let Some(raw) = cfg.get(ESTATE_ROOT_KEY)
        .or_else(|| cfg.get(ESTATE_ROOT_LEGACY_KEY))
        .and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
        let p = PathBuf::from(expand_path(raw, global));
        return is_follower_estate_present(&p, door_cfg).then_some(p);
    }
    let under_estate = estate.join("runtime");
    if is_follower_estate_present(&under_estate, door_cfg) {
        return Some(under_estate);
    }
    let default_root = PathBuf::from(expand_path(ESTATE_ROOT_DEFAULT, global));
    is_follower_estate_present(&default_root, door_cfg).then_some(default_root)
}

fn follow_link_sha(link: &Path) -> Option<(String, PathBuf)> {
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
    is_hex40(&sha).then_some((sha, resolved))
}

fn path_in_dir(path: &Path, dir: &Path) -> bool {
    let dir_real = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    if path.starts_with(&dir_real) || path.starts_with(dir) {
        return true;
    }
    path.parent()
        .and_then(|p| fs::canonicalize(p).ok())
        .is_some_and(|p| p.starts_with(&dir_real))
}

struct LiveRelease {
    sha: String,
    follower_live: bool,
}

fn resolve_live_release(estate: &Path, follower_estate: Option<&Path>, door_cfg: &DoorSettings) -> Option<LiveRelease> {
    let front_or_current = follow_link_sha(&Channel::Prod.front_link(estate, door_cfg))
        .or_else(|| follow_link_sha(&Channel::Prod.current_link(estate, door_cfg)));
    if let Some((sha, resolved)) = front_or_current {
        let follower_live = follower_estate.is_some_and(|g5| path_in_dir(&resolved, g5));
        return Some(LiveRelease { sha, follower_live });
    }
    if let Some((sha, _)) = follower_estate.and_then(|g5| follow_link_sha(&g5.join(crate::release_follower::LIVE_LINK))) {
        return Some(LiveRelease { sha, follower_live: true });
    }
    crate::follow::live_release_sha(estate, Channel::Prod, door_cfg)
        .filter(|s| is_hex40(s))
        .map(|sha| LiveRelease { sha, follower_live: false })
}

fn resolve_release_dir(
    estate: &Path,
    follower_estate: Option<&Path>,
    door_cfg: &DoorSettings,
    sha: &str,
    follower_live: bool,
) -> Option<PathBuf> {
    let door_dir = Channel::Prod.releases_root(estate, door_cfg).join(sha);
    let follower_dir = follower_estate.map(|g5| g5.join(&door_cfg.releases_dir).join(sha));
    if follower_live {
        if let Some(p) = follower_dir.filter(|p| p.is_dir()) { return Some(p); }
        return door_dir.is_dir().then_some(door_dir);
    }
    if door_dir.is_dir() { return Some(door_dir); }
    follower_dir.filter(|p| p.is_dir())
}

enum FlipHold {
    /// No flip is in flight and no post-flip watch is open.
    Clear,
    /// The records cannot be read whole, so no release can be ruled out of a flip or a watch.
    Whole(String),
    /// A flip is in flight or a post-flip watch is open. `held` waits: the release being flipped to or watched, a breached
    /// one, and every release the follower marked tried (failed or rolled back). `settled` is the newest release whose own
    /// post-flip watch the follower recorded passed (`watch_ends`) and that nothing here holds, which an export may take
    /// meanwhile; or why there is none.
    Releases { why: String, held: BTreeSet<String>, settled: Result<WatchEnd, String> },
}

fn flip_hold(follower_estate: &Path, cfg: &BTreeMap<String, Value>, now_secs: u64) -> FlipHold {
    let hex = |v: Option<&Value>| v.and_then(Value::as_str).filter(|s| is_hex40(s)).map(str::to_owned);
    let activation = match read_regular(&follower_estate.join(FOLLOWER_ACTIVATION_FILE)) {
        Ok(raw) => match serde_json::from_slice::<Value>(&raw) {
            Ok(Value::Null) => None,
            Ok(a) => Some(a),
            Err(e) => return FlipHold::Whole(format!("release activation state unreadable ({e})")),
        },
        Err(e) if e.kind() == ErrorKind::NotFound => None,
        Err(e) => return FlipHold::Whole(format!("release activation state unreadable ({e})")),
    };
    let mut why = None;
    let mut held = BTreeSet::new();
    let mut ends: Result<Vec<WatchEnd>, String> = Ok(Vec::new());
    if let Some(a) = &activation {
        let Some(to) = hex(a.get("to")) else {
            return FlipHold::Whole("a release activation is in progress and names no release it flips to".to_owned());
        };
        why = Some(format!("a release activation to {} is in progress", &to[..12]));
        held.insert(to);
        if a.get("reverts_breached_release").and_then(Value::as_bool).unwrap_or(false) {
            held.extend(hex(a.get("from")));
        }
    }
    let raw = match read_regular(&follower_estate.join(FOLLOWER_STATE_FILE)) {
        Ok(b) => Some(b),
        Err(e) if e.kind() == ErrorKind::NotFound => None,
        Err(e) => return FlipHold::Whole(format!("release follow state unreadable ({e})")),
    };
    if let Some(raw) = raw {
        let doc: Value = match serde_json::from_slice(&raw) {
            Ok(v) => v,
            Err(e) => return FlipHold::Whole(format!("release follow state unreadable ({e})")),
        };
        let Some(obj) = doc.as_object() else {
            return FlipHold::Whole("release follow state is not a JSON object".to_owned());
        };
        held.extend(obj.get("tried").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_owned));
        ends = recorded_watch_ends(obj);
        match obj.get("watch") {
            None | Some(Value::Null) => {}
            Some(Value::Object(w)) => {
                let watch_s = cfg.get(FOLLOW_WATCH_S_KEY)
                    .or_else(|| cfg.get(WATCH_S_LEGACY_KEY))
                    .and_then(Value::as_u64).unwrap_or(DEFAULT_FOLLOW_WATCH_S);
                if watch_s > 0 {
                    let Some(armed_at) = parse_ts_u64(w.get("armed_at").filter(|v| v.is_number())) else {
                        return FlipHold::Whole("post-flip watch armed_at unreadable".to_owned());
                    };
                    let Some(sha) = hex(w.get("sha")) else {
                        return FlipHold::Whole("post-flip watch names no release".to_owned());
                    };
                    let deadline = armed_at.saturating_add(watch_s);
                    // An armed watch is open until the follower clears it (`keep_open` can extend it past armed_at +
                    // watch_s, a yield on breach leaves it armed, or the closing tick has not run yet).
                    let msg = if deadline > now_secs {
                        format!("the post-flip watch on {} is open until epoch {deadline}", &sha[..12])
                    } else {
                        format!("the post-flip watch on {} is still open past epoch {deadline} (waiting for the follower's verdict)", &sha[..12])
                    };
                    why.get_or_insert(msg);
                    held.insert(sha);
                }
            }
            Some(_) => return FlipHold::Whole("post-flip watch arm unreadable".to_owned()),
        }
    }
    match why {
        None => FlipHold::Clear,
        Some(why) => {
            // Only the follower's own verdict counts: a watch can stay open past armed_at + watch_s (a busy front), and a
            // breach with the revert arm off marks nothing tried.
            let settled = ends.and_then(|ends| {
                let newest = release_follow_watch::passed_newest_first(&ends).find(|e| !held.contains(&e.sha)).cloned();
                newest.ok_or_else(|| match release_follow_watch::passed_newest_first(&ends).next() {
                    None => "the follower has recorded no release whose post-flip watch passed".to_owned(),
                    Some(e) => format!("every release whose post-flip watch passed is held (the newest, {}, was marked tried or is being flipped)", &e.sha[..e.sha.len().min(12)]),
                })
            });
            FlipHold::Releases { why, held, settled }
        }
    }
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

fn follower_confirmed_deploy(follower_estate: &Path, live: &str) -> Result<Option<String>, String> {
    let state_path = follower_estate.join(FOLLOWER_STATE_FILE);
    let raw = match read_regular(&state_path) {
        Ok(b) => b,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", state_path.display())),
    };
    let doc: Value = serde_json::from_slice(&raw).map_err(|e| format!("{}: {e}", state_path.display()))?;
    let Some(obj) = doc.as_object() else {
        return Err(format!("{} is not a JSON object", state_path.display()));
    };
    if obj.get("tried").and_then(Value::as_array).is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some(live))) {
        return Ok(None);
    }
    if let Some(watch_sha) = obj.get("watch").and_then(Value::as_object).and_then(|w| w.get("sha")).and_then(Value::as_str).filter(|s| is_hex40(s)) {
        if watch_sha != live { return Ok(None); }
    }
    if parse_ts_u64(obj.get("last_flip_at")).filter(|&t| t > 0).is_none() {
        return Ok(None);
    }
    let Some(last) = obj.get("last").filter(|v| !v.is_null()) else {
        return Ok(Some(live.to_owned()));
    };
    let Some(last_obj) = last.as_object() else { return Ok(None); };
    let action = last_obj.get("action").and_then(Value::as_str).unwrap_or("");
    let hex_field = |k: &str| last_obj.get(k).and_then(Value::as_str).filter(|s| is_hex40(s)).map(str::to_owned);
    match action {
        "follow" => {
            let said = last_obj.get("said").and_then(Value::as_str).unwrap_or("");
            if said.starts_with("followed:") {
                Ok(hex_field("candidate"))
            } else {
                Ok(hex_field("live"))
            }
        }
        "hold" | "build" | "deploy" => Ok(hex_field("live")),
        "revert" => {
            let said = last_obj.get("said").and_then(Value::as_str).unwrap_or("");
            Ok(said.starts_with("reverted:").then(|| live.to_owned()))
        }
        _ => Ok(hex_field("live")),
    }
}

/// Why `sha` may not be exported by its own watch record: Some when the follower recorded its latest watch breached, cut
/// short, or run to its end without judging anything. A missing state file or no record of it is no hold (a release with no watch, or one before
/// the record).
fn watch_record_hold(follower_estate: &Path, sha: &str) -> Result<Option<String>, String> {
    let path = follower_estate.join(FOLLOWER_STATE_FILE);
    let raw = match read_regular(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let doc: Value = serde_json::from_slice(&raw).map_err(|e| format!("{}: {e}", path.display()))?;
    let obj = doc.as_object().ok_or_else(|| format!("{} is not a JSON object", path.display()))?;
    let ends = recorded_watch_ends(obj)?;
    let short = &sha[..sha.len().min(12)];
    Ok(ends.iter().rev().find(|e| e.sha == sha).and_then(|e| match e.outcome {
        release_follow_watch::WatchOutcome::Passed => None,
        release_follow_watch::WatchOutcome::Breached => {
            Some(format!("the post-flip watch on the live release {short} ended red at epoch {}", e.ended_at))
        }
        release_follow_watch::WatchOutcome::NotJudged => {
            Some(format!("the post-flip watch on the live release {short} ended at epoch {} without judging its latency or errors", e.ended_at))
        }
        release_follow_watch::WatchOutcome::Cut | release_follow_watch::WatchOutcome::Stood => {
            Some(format!("the post-flip watch on the live release {short} was cut at epoch {} without passing", e.ended_at))
        }
    }))
}

fn newest_confirmed_deploy(rows: &[Value]) -> Option<String> {
    let mut newest: Option<String> = None;
    for row in rows {
        let action = row.get("action").and_then(Value::as_str).unwrap_or("");
        let chan = row.get("channel").and_then(Value::as_str).unwrap_or("production");
        if action != "restart-complete" || (chan != "production" && chan != "prod") { continue; }
        let for_act = row.get("for_action").and_then(Value::as_str).unwrap_or("deploy");
        if !MINTED_ACTIONS.contains(&for_act) { continue; }
        if let Some(sha) = row.get("commit").or_else(|| row.get("to_sha")).and_then(Value::as_str).filter(|s| is_hex40(s)) {
            newest = Some(sha.to_owned());
        }
    }
    newest
}

pub fn export_source_sha(repo: &Path) -> Option<String> {
    let msg = git_cmd(repo, &["log", "-1", "--format=%B", "refs/heads/main"], None, &[]).ok()?;
    if !msg.ok() { return None; }
    let text = msg.out_text();
    for line in text.lines() {
        if let Some(sha) = line.trim().strip_prefix("Source:").map(str::trim).filter(|s| is_hex40(s)) {
            return Some(sha.to_owned());
        }
    }
    let first = text.lines().next().unwrap_or("").trim();
    if let Some(tok) = first.strip_prefix("export of ").and_then(|r| r.split_whitespace().next()) {
        if tok.len() >= 7 && tok.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            return Some(tok.to_owned());
        }
    }
    None
}

pub(super) fn sha_matches(have: &str, full: &str) -> bool { have == full || (have.len() >= 7 && full.starts_with(have)) }

fn resolve_home_repo(release_dir: &Path) -> Result<PathBuf, String> {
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

fn harm1_gate(cfg: &BTreeMap<String, Value>, global: &Path, repo: &Path, sha: &str) -> Result<Harm1Pass, String> {
    let dir = harm1_store(cfg, global);
    read_harm1_receipt(&Path::new(&dir).join(sha).join("harm1.json"), sha).map_err(|why| {
        format!(
            "the public cut of {} waits for HARM-1: {why}. Run it on fab with: cd {} && sh scripts/harm1-wrong-allows --commit {sha} --keep {dir}",
            &sha[..12],
            repo.display()
        )
    })
}

/// The store [`harm1_gate`] reads: `bones.goal.receipts_dir`, expanded, or the shipped store when it is empty.
fn harm1_store(cfg: &BTreeMap<String, Value>, global: &Path) -> String {
    let dir = cfg.get("bones.goal.receipts_dir").and_then(Value::as_str).filter(|s| !s.trim().is_empty()).unwrap_or(DEFAULT_RECEIPTS_DIR);
    expand_path(dir, global)
}

#[derive(Serialize, Deserialize)]
struct RunRecord {
    sha: String,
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

enum RunStart {
    Pending(String),
    Refused(String),
}

/// The run [`harm1_gate`] waits for, started by the release timer's pass: when the commit it would cut has no receipt
/// at all, `opts.harm1_launch` starts `sh scripts/harm1-wrong-allows --commit SHA --keep STORE` in the release's home
/// repo as a unit named by the commit, and its receipt lets the next pass cut. A receipt there, passed or not, starts
/// nothing: one that does not pass stops the cut until someone reads why. Within [`HARM1_RUN_S`] of a start of this
/// commit nothing starts beside it: its unit is under way, or it ended with no receipt, which the refusal says with the
/// unit's journal. While the commit's unit runs nothing starts, whatever the record says (a release superseded mid-run
/// and back, or another release's start in the record): one run per commit, and a superseded run is left to finish. Past that with still no receipt, the next pass starts it again: a missed or lost run is caught up.
/// Only a recorded start or a confirmed active unit within its recorded bound is pending.
/// None leaves the gate refusal unchanged (including a dry run or an inaccessible receipt).
fn start_harm1(launch: Option<&Harm1Launch>, dry_run: bool, store: &str, state_dir: &Path, repo: &Path, sha: &str, now_secs: u64) -> Option<RunStart> {
    let run = OwedRun {
        what: "HARM-1",
        unit: format!("fleet-harm1-{sha}"),
        record: HARM1_RUN_FILE,
        receipt: Path::new(store).join(sha).join("harm1.json"),
        words: ["sh", "scripts/harm1-wrong-allows", "--commit", sha, "--keep", store].map(str::to_owned).to_vec(),
    };
    start_run(launch, dry_run, &run, state_dir, repo, sha, now_secs)
}

/// The live release's boot in a virtual machine, started as [`start_harm1`] starts a HARM-1 run but holding nothing: no
/// cut, flip or watch waits for it, and gate 10 alone reads its receipt. One unit for every release, so a quick row of
/// flips runs one machine at a time and the release live at the next pass gets the next one.
fn start_vm_boot(launch: Option<&Harm1Launch>, dry_run: bool, global: &Path, state_dir: &Path, release_dir: &Path, sha: &str, now_secs: u64) -> Option<RunStart> {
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
    start_run(launch, dry_run, &run, state_dir, &repo, sha, now_secs)
}

fn start_run(launch: Option<&Harm1Launch>, dry_run: bool, run: &OwedRun, state_dir: &Path, repo: &Path, sha: &str, now_secs: u64) -> Option<RunStart> {
    use RunStart::{Pending, Refused};
    let (what, unit) = (run.what, &run.unit);
    let launch = launch.filter(|l| !l.start.is_empty() && !dry_run)?;
    if !fs::symlink_metadata(&run.receipt).is_err_and(|e| e.kind() == ErrorKind::NotFound) {
        return None;
    }
    let path = state_dir.join(run.record);
    let last = read_regular(&path).ok().and_then(|raw| serde_json::from_slice::<RunRecord>(&raw).ok());
    // The unit is named by the commit, so this asks about this commit's run whatever the record holds: a release that was
    // superseded and came back, or a record another release's start replaced, still finds its own run under way.
    let runs = launch.alive.split_first().is_some_and(|(prog, rest)| {
        let mut cmd = Command::new(prog);
        cmd.args(rest).arg(unit);
        child::bounded(&mut cmd, None, Duration::from_secs(HARM1_ASK_S)).is_ok_and(|ran| ran.ok())
    });
    if let Some(other) = last.as_ref().filter(|r| runs && r.sha != sha && r.unit == *unit) {
        return Some(Pending(format!("its {what} run waits for unit {unit}, which has release {}", &other.sha[..other.sha.floor_char_boundary(12)])));
    }
    let previous = last.filter(|r| r.sha == sha);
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
    let record = serde_json::to_vec(&RunRecord { sha: sha.to_owned(), unit: unit.clone(), at: now_secs }).unwrap_or_default();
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
    if text("/current/commit") != sha {
        return Err(format!("its receipt judged {}, not this commit", text("/current/commit")));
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

fn resolve_receipt_path(cfg: &BTreeMap<String, Value>, global: &Path, release_dir: &Path) -> Option<PathBuf> {
    let raw = cfg.get("bones.goal.naive_review_file").and_then(Value::as_str).filter(|s| !s.trim().is_empty())?;
    let expanded = PathBuf::from(expand_path(raw, global));
    Some(if expanded.is_absolute() { expanded } else { release_dir.join(expanded) })
}

pub(super) fn receipt_source_sha(receipt: &Path) -> Option<String> {
    let raw = match read_regular(receipt) {
        Ok(b) => b,
        Err(_) => return None,
    };
    let doc: Value = serde_json::from_slice(&raw).ok()?;
    doc.get("agent_loop")?.get("export")?.get("source")?.as_str().filter(|s| !s.is_empty()).map(str::to_owned)
}

pub(super) fn receipt_main_sha(receipt: &Path) -> Option<String> {
    let raw = read_regular(receipt).ok()?;
    let doc: Value = serde_json::from_slice(&raw).ok()?;
    doc.get("agent_loop")?.get("export")?.get("main")?.as_str().filter(|s| !s.is_empty()).map(str::to_owned)
}

fn export_main_sha(repo: &Path) -> Option<String> {
    let got = git_cmd(repo, &["rev-parse", "--verify", "-q", "refs/heads/main"], None, &[]).ok()?;
    if !got.ok() { return None; }
    let sha = got.out_text().trim().to_owned();
    is_hex40(&sha).then_some(sha)
}

// A refusal is about the source AND the history audited at the destination. A replacement
// can reuse the path, and a tag alone can change that history without moving main.
fn refusal_target_key(repo: &Path) -> Option<String> {
    let dir = fs::metadata(repo).ok()?;
    let refs = git_cmd(repo, &["for-each-ref", "--format=%(objectname) %(refname)"], None, &[]).ok()?;
    if !refs.ok() { return None; }
    let digest = fleetd_infra::crypto::sha256_hex(&refs.out);
    Some(format!("{}:{}:{digest}:{}", dir.dev(), dir.ino(), repo.display()))
}

fn export_file_count(repo: &Path) -> usize {
    let Ok(got) = git_cmd(repo, &["ls-tree", "-r", "--name-only", "refs/heads/main"], None, &[]) else { return 0; };
    if !got.ok() { return 0; }
    got.out_text().lines().filter(|l| !l.trim().is_empty()).count()
}

fn sync_cursor_from_existing_export(
    state_dir: &Path,
    repo_path: &Path,
    repo_str: &str,
    target_sha: &str,
    main_sha: Option<&str>,
    now_secs: u64,
) {
    let Some(commit) = main_sha else { return; };
    let Ok(mut cursor) = load_cursor(state_dir) else { return; };
    if cursor.last_target.as_deref() == Some(repo_str)
        && cursor.last_exported_source.as_deref() == Some(target_sha)
        && cursor.last_exported_commit.as_deref() == Some(commit)
        && cursor.last_refused_source.is_none()
        && cursor.last_refusals.is_empty()
    {
        return;
    }
    cursor.last_scan = None;
    cursor.last_exported_source = Some(target_sha.to_owned());
    cursor.last_exported_commit = Some(commit.to_owned());
    cursor.last_exported_at = Some(now_secs);
    cursor.last_file_count = export_file_count(repo_path);
    cursor.last_target = Some(repo_str.to_owned());
    cursor.last_refused_source = None;
    cursor.last_refused_target = None;
    cursor.last_refused_at = None;
    cursor.last_refusals.clear();
    let _ = save_cursor(state_dir, &cursor);
}

/// Why no release is settled for an export. `current_under`: the newest settled release when it is the export already, and the
/// follower's hold it was settled under.
struct Unsettled {
    why: String,
    current_under: Option<(String, String)>,
}

impl From<String> for Unsettled {
    fn from(why: String) -> Self {
        Self { why, current_under: None }
    }
}

/// The release an export takes while a flip or watch holds the live one ([`FlipHold::Releases`] `settled`), with its
/// release directory and the journal rows its own canary check read; or why none may be taken. `follower_owns`: the
/// follower serves live and no candidate is pinned (a pinned candidate keeps the whole hold).
#[allow(clippy::too_many_arguments)]
fn settled_release(
    estate: &Path,
    follower_estate: Option<&Path>,
    cfg: &BTreeMap<String, Value>,
    door_cfg: &DoorSettings,
    now_secs: u64,
    repo_path: &Path,
    repo_str: &str,
    state_dir: &Path,
    follower_owns: bool,
) -> Result<(String, PathBuf, Vec<Value>), Unsettled> {
    let Some(g5) = follower_estate.filter(|_| follower_owns) else {
        return Err("no release but the live or pinned one is followed".to_owned().into());
    };
    let (hold, end) = match flip_hold(g5, cfg, now_secs) {
        FlipHold::Releases { why, settled, .. } => (why, settled?),
        FlipHold::Whole(why) => return Err(why.into()),
        FlipHold::Clear => return Err("no flip or watch of the release follower holds it".to_owned().into()),
    };
    let short = &end.sha[..end.sha.len().min(12)];
    if export_source_sha(repo_path).is_some_and(|have| sha_matches(&have, &end.sha)) {
        let why = format!("{short}, the newest release whose post-flip watch passed, is already the export");
        return Err(Unsettled { why, current_under: Some((end.sha, hold)) });
    }
    // The export never goes back: a release whose pass came before the last export (a hand mint, or a live release with
    // no watch, exported meanwhile) is older than what the export holds.
    if let Some(at) = load_cursor(state_dir).ok().filter(|c| c.last_target.as_deref() == Some(repo_str)).and_then(|c| c.last_exported_at) {
        if end.ended_at < at {
            return Err(format!("{short}'s post-flip watch passed at epoch {} before the last export at epoch {at}", end.ended_at).into());
        }
    }
    let Some(dir) = resolve_release_dir(estate, Some(g5), door_cfg, &end.sha, true) else {
        return Err(format!("{short}, the newest release whose post-flip watch passed, is no release on {}", g5.display()).into());
    };
    let rows = canary_hold_check(estate, follower_estate, cfg, door_cfg, now_secs, Some(&end.sha))?;
    Ok((end.sha, dir, rows))
}

pub(super) struct ReviewOutcome {
    pub(super) ran: bool,
    pub(super) rc: Option<i32>,
    pub(super) written: bool,
    pub(super) why: Option<String>,
}

impl ReviewOutcome {
    fn not_run() -> Self { Self { ran: false, rc: None, written: false, why: None } }
    fn to_json(&self, receipt: Option<&Path>) -> Value {
        if !self.ran { return json!({ "ran": false }); }
        json!({ "ran": true, "rc": self.rc, "written": self.written, "receipt": receipt.map(|p| p.display().to_string()), "why": self.why })
    }
    fn failed(&self) -> bool { self.ran && (!matches!(self.rc, Some(0 | 1)) || !self.written) }
    fn summary(&self, receipt: Option<&Path>) -> String {
        if !self.ran { return String::new(); }
        let rstr = receipt.map_or_else(String::new, |p| p.display().to_string());
        if !self.written {
            return format!("; the review wrote no receipt: {}", self.why.as_deref().unwrap_or("no output"));
        }
        if matches!(self.rc, Some(0 | 1)) {
            return format!("; the review receipt {rstr} was re-written (exit {})", self.rc.unwrap_or(-1));
        }
        format!("; the review did not run (exit {:?}): {}", self.rc, self.why.as_deref().unwrap_or("no output"))
    }
}

fn run_naive_review(
    release_dir: &Path,
    repo_str: &str,
    receipt: &Path,
    target_sha: &str,
    receipts_dir: Option<&str>,
    limits: &ResourceLimits,
    now_secs: u64,
) -> ReviewOutcome {
    let script = release_dir.join(REVIEW_SCRIPT);
    if !script.is_file() {
        return super::review::run_native_naive_review(
            Path::new(repo_str),
            receipt,
            super::review::ReviewTarget::Private(target_sha),
            receipts_dir,
            limits,
            now_secs,
        );
    }
    let findings = release_dir.join(REVIEW_FINDINGS);
    let mut args = vec![
        "-I".to_owned(), "-B".to_owned(), script.to_string_lossy().into_owned(),
        "--export".to_owned(), repo_str.to_owned(),
        "--findings".to_owned(), findings.to_string_lossy().into_owned(),
        "--receipt".to_owned(), receipt.to_string_lossy().into_owned(),
        "--write".to_owned(),
    ];
    if let Some(dir) = receipts_dir.filter(|s| !s.is_empty()) {
        args.extend(["--candidate".to_owned(), target_sha.to_owned(), "--receipts-dir".to_owned(), dir.to_owned()]);
    }
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let mut cmd = limits.build_command("python3", &arg_refs);
    match child::bounded(&mut cmd, None, limits.timeout()) {
        Ok(ran) => {
            let rc = ran.code();
            let ok_rc = matches!(rc, Some(0 | 1));
            let written = ok_rc && receipt_source_sha(receipt).is_some_and(|s| sha_matches(&s, target_sha));
            let why = if written {
                None
            } else {
                let tail = format!("{}{}", ran.out_text().trim(), ran.err_text().trim());
                let snip = if tail.is_empty() { "no output".to_owned() } else { tail.chars().rev().take(400).collect::<String>().chars().rev().collect() };
                Some(if ok_rc {
                    format!("exit {:?} but {} names no review of {}: {snip}", rc, receipt.display(), &target_sha[..target_sha.len().min(12)])
                } else {
                    snip
                })
            };
            ReviewOutcome { ran: true, rc, written, why }
        }
        Err(e) => ReviewOutcome { ran: true, rc: None, written: false, why: Some(format!("review step failed to start: {e}")) },
    }
}

/// Review a local checkout of the published cut; this arm never resolves a release,
/// follows a remote, moves a ref, or emits an export verdict for Gate 9 leg 1.
fn review_public_cut(
    cfg: &BTreeMap<String, Value>, global: &Path, repo: &Path,
    limits: &ResourceLimits, now_secs: u64, as_json: bool,
) -> CliAnswer {
    let cut_path = global.join("artifacts/fleet/public-cut.json");
    let review = || {
        if !repo.is_absolute() || !repo.is_dir() {
            return Err("--repo or bones.goal.export_repo must name an absolute local checkout of the published cut".to_owned());
        }
        let cut = super::review::PublishedCut::read(&cut_path)?;
        // The settings file contains overrides only. An explicit empty or invalid path must not fall back.
        let (catalog, _) = fleetd_store::settings::catalog::Catalog::shipped_merged_arcs();
        let receipt_path = |key: &str| match cfg.get(key) {
            Some(value) => value.as_str(),
            None => catalog.default_of(key).and_then(|value| value.as_str()),
        }.map(|raw| expand_path(raw, global));
        let receipt = receipt_path("bones.goal.naive_review_file").map(PathBuf::from)
            .filter(|p| p.is_absolute() && p.file_name().is_some_and(|name| name != "public-cut.json"))
            .ok_or_else(|| "--public-cut requires an absolute bones.goal.naive_review_file distinct from public-cut.json".to_owned())?;
        let receipts_dir = receipt_path("bones.goal.receipts_dir").filter(|s| Path::new(s).is_absolute())
            .ok_or_else(|| "--public-cut requires an absolute bones.goal.receipts_dir".to_owned())?;
        let outcome = super::review::run_native_naive_review(
            repo, &receipt, super::review::ReviewTarget::Published(&cut), Some(&receipts_dir), limits, now_secs,
        );
        Ok((receipt, outcome))
    };
    match review() {
        Ok((receipt, outcome)) => {
            let failed = outcome.failed();
            let rc = if failed { 2 } else { outcome.rc.unwrap_or(2) };
            let line = if as_json {
                json!({"action": if failed { "refused" } else { "reviewed" }, "review": outcome.to_json(Some(&receipt))}).to_string()
            } else {
                format!("public cut{}", outcome.summary(Some(&receipt)))
            };
            CliAnswer { rc, lines: vec![line], notes: outcome.why.into_iter().collect() }
        }
        Err(why) => public_cut_refusal(why, as_json),
    }
}

fn public_cut_refusal(why: String, as_json: bool) -> CliAnswer {
    let line = if as_json { json!({"action": "refused", "why": why}).to_string() } else { why };
    CliAnswer::out(2, vec![line])
}

fn ensure_tmp_dir(cfg: &BTreeMap<String, Value>, global: &Path) -> PathBuf {
    let raw = cfg.get("exportfollow.tmp_dir").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or(DEFAULT_TMP_DIR);
    let path = PathBuf::from(expand_path(raw, global));
    if !path.is_dir() && fs::create_dir_all(&path).is_ok() {
        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o700));
    }
    path
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct ExportFollowResult<'a> {
    target: Option<&'a str>,
    export_main: Option<&'a str>,
    source_main: Option<&'a str>,
    refusals: Option<usize>,
    private_names: Option<usize>,
    status: &'a str,
}

impl<'a> ExportFollowResult<'a> {
    fn unchecked(target: Option<&'a str>, source_main: Option<&'a str>, status: &'a str) -> Self {
        Self { target, export_main: None, source_main, refusals: None, private_names: None, status }
    }
}

fn is_private_name_class(class: ScrubClass) -> bool {
    matches!(
        class,
        ScrubClass::PrivateName | ScrubClass::EstateName | ScrubClass::ClientName | ScrubClass::PrivateNeedle
    )
}

fn is_private_names_unchecked(class: ScrubClass) -> bool {
    matches!(class, ScrubClass::PrivateNamesUnknown | ScrubClass::PrivateNeedlesUnknown)
}

fn private_name_count(refusals: &[ScrubFinding]) -> Option<usize> {
    if refusals.iter().any(|r| is_private_names_unchecked(r.class)) {
        return None;
    }
    Some(refusals.iter().filter(|r| is_private_name_class(r.class)).count())
}

fn refusal_counts_from_lines(lines: &[String]) -> (Option<usize>, Option<usize>) {
    if lines.is_empty() {
        return (None, None);
    }
    let mut private_count = 0usize;
    let mut all_classified = true;
    for line in lines {
        let Some(class) = line.split_once(": ").and_then(|(code, _)| ScrubClass::from_code(code)) else {
            all_classified = false;
            continue;
        };
        if is_private_names_unchecked(class) {
            return (Some(lines.len()), None);
        }
        if is_private_name_class(class) {
            private_count += 1;
        }
    }
    let private_names = all_classified.then_some(private_count);
    (Some(lines.len()), private_names)
}

fn extract_github_slug(target: &str) -> Option<&str> {
    let trimmed = target.trim();
    let rest = if let Some((_, after_scheme)) = trimmed.split_once("://") {
        let (authority, path) = after_scheme.split_once('/')?;
        let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
        let host = host.split_once(':').map_or(host, |(h, _)| h);
        if !host.eq_ignore_ascii_case("github.com") { return None; }
        path
    } else if let Some((authority, path)) = trimmed.split_once(':') {
        let (user, host) = authority.split_once('@')?;
        if user.is_empty() || !host.eq_ignore_ascii_case("github.com") { return None; }
        path
    } else {
        return None;
    };
    let clean = rest.trim_matches('/');
    let clean = clean.strip_suffix(".git").unwrap_or(clean).trim_end_matches('/');
    let mut segs = clean.split('/');
    let (owner, repo) = (segs.next()?, segs.next()?);
    if owner.is_empty() || repo.is_empty() || segs.next().is_some() { return None; }
    Some(clean)
}

/// True when `target` is a remote GitHub URL naming the guarded `akapug/fleet` repository.
/// Local bare repo paths always return `false`.
pub fn is_guarded_github_target(target: &str) -> bool {
    extract_github_slug(target).is_some_and(|slug| slug.eq_ignore_ascii_case(GUARDED_GITHUB_REPO))
}

pub fn verify_github_target_identity(target: &str, api_json: &str) -> Result<(), String> {
    if !is_guarded_github_target(target) {
        return Ok(());
    }
    let doc: Value = serde_json::from_str(api_json).map_err(|e| {
        format!("refused target {target}: unreadable GitHub repository identity payload ({e}); refusing fail-closed against rename redirect hazard")
    })?;
    let Some(obj) = doc.as_object() else {
        return Err(format!("refused target {target}: GitHub repository identity payload is not a JSON object; refusing fail-closed against rename redirect hazard"));
    };
    let Some(full_name) = obj.get("full_name").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) else {
        return Err(format!("refused target {target}: GitHub repository identity payload missing full_name; refusing fail-closed against rename redirect hazard"));
    };
    let Some(id) = obj.get("id").and_then(Value::as_u64) else {
        return Err(format!("refused target {target}: GitHub repository identity payload missing numeric id; refusing fail-closed against rename redirect hazard"));
    };
    if id == REDIRECTED_PRIVATE_REPO_ID {
        return Err(format!(
            "refused target {target}: GitHub repo id {REDIRECTED_PRIVATE_REPO_ID} is the rename redirect to private {full_name}, not a distinct {GUARDED_GITHUB_REPO} repository"
        ));
    }
    if full_name != GUARDED_GITHUB_REPO {
        return Err(format!(
            "refused target {target}: GitHub resolved {GUARDED_GITHUB_REPO} to {full_name:?} (id {id}), indicating a rename redirect hazard"
        ));
    }
    Ok(())
}

/// Verify target identity for guarded remote GitHub targets using an injected fetcher.
/// Non-GitHub local paths return `Ok(())` without invoking `fetch_api`.
pub fn check_github_target_identity_with<F>(target: &str, fetch_api: F) -> Result<(), String>
where
    F: FnOnce(&str) -> Result<String, String>,
{
    if !is_guarded_github_target(target) {
        return Ok(());
    }
    let payload = fetch_api(GUARDED_GITHUB_REPO).map_err(|e| {
        format!("refused target {target}: failed to verify GitHub identity for {GUARDED_GITHUB_REPO} ({e}); refusing fail-closed against rename redirect hazard")
    })?;
    verify_github_target_identity(target, &payload)
}

fn fetch_github_repo_api(slug: &str) -> Result<String, String> {
    let mut cmd = Command::new("gh");
    cmd.args(["api", &format!("repos/{slug}")]);
    let ran = child::bounded(&mut cmd, None, GITHUB_API_TIMEOUT)
        .map_err(|e| format!("gh api repos/{slug} failed to start: {e}"))?;
    if !ran.ok() {
        let err = ran.err_text().trim().to_owned();
        return Err(format!(
            "gh api repos/{slug} exited {:?}{}",
            ran.code(),
            if err.is_empty() { String::new() } else { format!(": {err}") }
        ));
    }
    Ok(ran.out_text())
}

fn format_result_line(result: &ExportFollowResult<'_>) -> String {
    let payload = serde_json::to_string(result).unwrap_or_else(|_| "{}".to_owned());
    format!("{RESULT_LINE_PREFIX}{payload}")
}

fn record_and_answer(
    action: &str,
    why: &str,
    now_secs: u64,
    extra: Value,
    result: ExportFollowResult<'_>,
    outcome: (i32, Vec<String>),
    opts: &ExportFollowRunOpts,
) -> CliAnswer {
    let (rc, notes) = outcome;
    let mut row = match extra { Value::Object(map) => map, _ => serde_json::Map::new() };
    row.insert("action".into(), json!(action));
    row.insert("why".into(), json!(why));
    row.insert("at".into(), json!(now_secs));
    // Preserve last-decision.json's `refusals` field as a string array (when present) so
    // fleetd-console/src/console_board_g9.rs::opt_string_list(m, "refusals", ...) parses cleanly.
    let decision_val = Value::Object(row.clone());
    write_last_decision(opts.fab_home.as_deref(), STATE_SUBDIR, &decision_val);
    let lines = if opts.as_json {
        if let Some(refusal_lines) = row.remove("refusals") {
            row.insert("refusal_lines".into(), refusal_lines);
        }
        row.insert("target".into(), json!(result.target));
        row.insert("export_main".into(), json!(result.export_main));
        row.insert("source_main".into(), json!(result.source_main));
        row.insert("refusals".into(), json!(result.refusals));
        row.insert("private_names".into(), json!(result.private_names));
        row.insert("status".into(), json!(result.status));
        let json_val = Value::Object(row);
        vec![serde_json::to_string(&json_val).unwrap_or_else(|_| format!("fab export follow: {action} \u{2014} {why}"))]
    } else {
        vec![
            format!("fab export follow: {action} \u{2014} {why}"),
            format_result_line(&result),
        ]
    };
    CliAnswer { lines, notes, rc }
}

/// Execute `fab release export follow run [--timer] [--dry-run] [--force]`.
pub fn run_export_follow_pass(global: &Path, estate: &Path, door_cfg: &DoorSettings, opts: &ExportFollowRunOpts, now_secs: u64) -> CliAnswer {
    run_export_follow_pass_with_identity_check(global, estate, door_cfg, opts, now_secs, fetch_github_repo_api)
}

/// Execute `fab release export follow run` with an injectable GitHub API fetcher for guarded remote target tests.
pub fn run_export_follow_pass_with_identity_check<F>(
    global: &Path,
    estate: &Path,
    door_cfg: &DoorSettings,
    opts: &ExportFollowRunOpts,
    now_secs: u64,
    fetch_github_api: F,
) -> CliAnswer
where
    F: FnOnce(&str) -> Result<String, String>,
{
    let cfg = match load_fleet_settings(global, now_secs) {
        Ok(c) => c,
        Err(why) if opts.public_cut => return public_cut_refusal(format!("fleet settings unreadable: {why}"), opts.as_json),
        Err(why) => return record_and_answer("deferred", &format!("fleet settings unreadable: {why}"), now_secs, json!({}), ExportFollowResult::unchecked(None, None, "deferred"), (3, vec![why]), opts),
    };
    let repo_str = expand_path(cfg.get("bones.goal.export_repo").and_then(Value::as_str).unwrap_or_default(), global);
    let configured_target = (!repo_str.is_empty()).then_some(repo_str.as_str());
    // Fail-closed opt-in (Gate 9 blocker 2): unset or false ALWAYS returns off so a live bones.goal.export_repo ref never moves unasked.
    if cfg.get("export.follow_enabled").and_then(Value::as_bool) != Some(true) {
        if opts.public_cut {
            return public_cut_refusal("export.follow_enabled is not true: export follow is disabled".to_owned(), opts.as_json);
        }
        return record_and_answer("off", "export.follow_enabled is not true: export follow is disabled", now_secs, json!({}), ExportFollowResult::unchecked(configured_target, None, "off"), (0, Vec::new()), opts);
    }
    let state_dir = fab_state_dir(opts.fab_home.as_deref()).unwrap_or_else(|| global.join(".state").join(STATE_SUBDIR));
    let _ = fs::create_dir_all(&state_dir);
    let _lock = match LockGuard::try_exclusive(&state_dir.join(LOCK_FILE)) {
        Ok(g) => g,
        Err(e) if e.kind() == ErrorKind::WouldBlock => {
            let why = format!("another export follow run holds {}", state_dir.join(LOCK_FILE).display());
            if opts.public_cut { return public_cut_refusal(why, opts.as_json); }
            let res = ExportFollowResult::unchecked(configured_target, None, "deferred");
            let lines = if opts.as_json {
                vec![serde_json::to_string(&json!({
                    "action": "busy", "why": why, "at": now_secs,
                    "target": res.target, "export_main": res.export_main, "source_main": res.source_main,
                    "refusals": res.refusals, "private_names": res.private_names, "status": res.status,
                })).unwrap_or_else(|_| format!("fab export follow: busy \u{2014} {why}"))]
            } else {
                vec![format!("fab export follow: busy \u{2014} {why}"), format_result_line(&res)]
            };
            return CliAnswer::out(0, lines);
        }
        Err(e) => {
            let msg = format!("fab export follow: lock error: {e}");
            if opts.public_cut { return public_cut_refusal(msg, opts.as_json); }
            let res = ExportFollowResult::unchecked(configured_target, None, "deferred");
            let lines = if opts.as_json {
                vec![serde_json::to_string(&json!({
                    "action": "deferred", "why": msg, "at": now_secs,
                    "target": res.target, "export_main": res.export_main, "source_main": res.source_main,
                    "refusals": res.refusals, "private_names": res.private_names, "status": res.status,
                })).unwrap_or_default()]
            } else {
                vec![format_result_line(&res)]
            };
            return CliAnswer { lines, notes: vec![msg], rc: 3 };
        }
    };
    let timeout_s = cfg.get("exportfollow.timeout_s").and_then(Value::as_u64).unwrap_or(DEFAULT_TIMEOUT_S);
    let memory_max_bytes = cfg.get("exportfollow.memory_max_bytes").and_then(Value::as_u64).unwrap_or(DEFAULT_MEMORY_MAX_BYTES);
    let verdict_cache_entries = cfg
        .get(super::blobcache::K_VERDICT_CACHE_ENTRIES)
        .and_then(Value::as_u64)
        .map(super::blobcache::clamp_verdict_cache_entries)
        .unwrap_or(super::blobcache::VERDICT_CACHE_DEFAULT_ENTRIES);
    // Prepare scratch only when a step is about to run. Age and a name prefix do not prove that existing scratch belongs to this pass.
    let prepare_limits = || ResourceLimits {
        memory_max_bytes: (memory_max_bytes > 0).then_some(memory_max_bytes),
        low_priority: true,
        tmp_dir: Some(ensure_tmp_dir(&cfg, global)),
        timeout_s: Some(timeout_s),
        verdict_cache_entries,
        verdict_disk_dir: Some(crate::duty::fleet_global_for(global).join(".state").join("export-verdicts")),
    };

    if opts.public_cut {
        if opts.timer || opts.dry_run || opts.force {
            return public_cut_refusal("--public-cut cannot be combined with --timer, --dry-run, or --force".to_owned(), opts.as_json);
        }
        let repo = Path::new(opts.public_repo.as_deref().unwrap_or(&repo_str));
        return review_public_cut(&cfg, global, repo, &prepare_limits(), now_secs, opts.as_json);
    }
    if repo_str.is_empty() {
        return record_and_answer("off", "bones.goal.export_repo is empty: no export repo to follow", now_secs, json!({ "memory_max_bytes": memory_max_bytes }), ExportFollowResult::unchecked(None, None, "off"), (0, Vec::new()), opts);
    }
    if is_guarded_github_target(&repo_str) {
        if let Err(why) = check_github_target_identity_with(&repo_str, fetch_github_api) {
            return record_and_answer(
                "refused",
                &why,
                now_secs,
                json!({ "refusals": [why.clone()] }),
                ExportFollowResult { target: Some(&repo_str), export_main: None, source_main: None, refusals: Some(1), private_names: None, status: "refused" },
                (1, vec![why.clone()]),
                opts,
            );
        }
    }
    let repo_path = PathBuf::from(&repo_str);
    if !repo_path.is_dir() {
        return record_and_answer("off", &format!("no export repo at {repo_str} (bones.goal.export_repo)"), now_secs, json!({}), ExportFollowResult::unchecked(Some(&repo_str), None, "off"), (0, Vec::new()), opts);
    }
    let follower_estate = resolve_follower_estate(&cfg, global, estate, door_cfg);
    let Some(live) = resolve_live_release(estate, follower_estate.as_deref(), door_cfg) else {
        return record_and_answer("none", &format!("no release is live on {} (neither front nor current selects one)", estate.display()), now_secs, json!({}), ExportFollowResult::unchecked(Some(&repo_str), None, "none"), (0, Vec::new()), opts);
    };
    if opts.timer {
        let dir = resolve_release_dir(estate, follower_estate.as_deref(), door_cfg, &live.sha, live.follower_live);
        let started = dir.and_then(|dir| start_vm_boot(opts.harm1_launch.as_ref(), opts.dry_run, global, &state_dir, &dir, &live.sha, now_secs));
        if let Some(RunStart::Pending(note) | RunStart::Refused(note)) = started {
            eprintln!("fab export follow: release {}: {note}", &live.sha[..12]);
        }
    }
    let pinned = pinned_candidate(&cfg);
    let mut settled: Option<(String, PathBuf)> = None;
    let journal_rows = match canary_hold_check(estate, follower_estate.as_deref(), &cfg, door_cfg, now_secs, None) {
        Ok(rows) => rows,
        Err(hold) => match settled_release(estate, follower_estate.as_deref(), &cfg, door_cfg, now_secs, &repo_path, &repo_str, &state_dir, pinned.is_none() && live.follower_live) {
            Ok((s, dir, rows)) => {
                settled = Some((s, dir));
                rows
            }
            Err(Unsettled { why: none, current_under }) => {
                let hold_source = pinned.as_deref().unwrap_or(&live.sha);
                let mut said = json!({ "source": live.sha });
                // Gate 9 passes over this deferral alone: the open flip or watch is all the pass waits for.
                if let Some((sha, _)) = current_under.filter(|(_, under)| *under == hold) {
                    said["held_current"] = json!(sha);
                }
                return record_and_answer("deferred", &format!("{hold}; {none}, so the export waits for the canary window to close"), now_secs, said, ExportFollowResult::unchecked(Some(&repo_str), Some(hold_source), "deferred"), (0, Vec::new()), opts);
            }
        },
    };

    let (target_sha, release_dir, noun) = if let Some((sha, dir)) = settled {
        (sha, dir, "the newest release whose watch passed")
    } else if let Some(cand) = pinned.clone() {
        let Some(dir) = resolve_release_dir(estate, follower_estate.as_deref(), door_cfg, &cand, live.follower_live) else {
            return record_and_answer("none", &format!("the pinned candidate {} (bones.goal.candidate) is no release on {}", &cand[..12], estate.display()), now_secs, json!({ "source": cand }), ExportFollowResult::unchecked(Some(&repo_str), Some(&cand), "none"), (0, Vec::new()), opts);
        };
        (cand, dir, "the pinned candidate")
    } else if live.follower_live {
        let Some(g5) = follower_estate.as_deref() else {
            return record_and_answer("none", "no release estate root resolved; an export waits for a confirmed deploy", now_secs, json!({ "source": live.sha }), ExportFollowResult::unchecked(Some(&repo_str), Some(&live.sha), "none"), (0, Vec::new()), opts);
        };
        let Some(dir) = resolve_release_dir(estate, Some(g5), door_cfg, &live.sha, true) else {
            return record_and_answer("none", &format!("the live release {} is no release on {}", &live.sha[..12], g5.display()), now_secs, json!({ "source": live.sha }), ExportFollowResult::unchecked(Some(&repo_str), Some(&live.sha), "none"), (0, Vec::new()), opts);
        };
        match follower_confirmed_deploy(g5, &live.sha).and_then(|c| watch_record_hold(g5, &live.sha).map(|bad| (c, bad))) {
            // A breach the revert arm did not revert, or a cut watch the follower reverted back onto, leaves the release
            // live with no open watch and nothing marked tried.
            Ok((Some(_), Some(why))) => {
                return record_and_answer("deferred", &format!("{why}; the export never takes a release whose watch did not close green"), now_secs, json!({ "source": live.sha }), ExportFollowResult::unchecked(Some(&repo_str), Some(&live.sha), "deferred"), (0, Vec::new()), opts);
            }
            Ok((Some(newest), None)) if newest == live.sha => (live.sha, dir, "the live release"),
            Ok((Some(newest), None)) => {
                return record_and_answer("none", &format!("the newest confirmed deploy {} is not the live release {}; an export waits for a confirmed deploy", &newest[..12], &live.sha[..12]), now_secs, json!({ "source": live.sha }), ExportFollowResult::unchecked(Some(&repo_str), Some(&live.sha), "none"), (0, Vec::new()), opts);
            }
            Ok((None, _)) => {
                return record_and_answer("none", "no confirmed deploy in follow-state.json; an export waits for a confirmed deploy", now_secs, json!({ "source": live.sha }), ExportFollowResult::unchecked(Some(&repo_str), Some(&live.sha), "none"), (0, Vec::new()), opts);
            }
            Err(why) => {
                return record_and_answer("deferred", &format!("release follow state unreadable ({why}); an export waits for a confirmed deploy"), now_secs, json!({ "source": live.sha }), ExportFollowResult::unchecked(Some(&repo_str), Some(&live.sha), "deferred"), (0, Vec::new()), opts);
            }
        }
    } else {
        let Some(newest) = newest_confirmed_deploy(&journal_rows) else {
            return record_and_answer("none", "no confirmed production deploy in journal.jsonl; an export waits for a confirmed deploy", now_secs, json!({ "source": live.sha }), ExportFollowResult::unchecked(Some(&repo_str), Some(&live.sha), "none"), (0, Vec::new()), opts);
        };
        if newest != live.sha {
            return record_and_answer("none", &format!("the newest confirmed deploy {} is not the live release {}; an export waits for a confirmed deploy", &newest[..12], &live.sha[..12]), now_secs, json!({ "source": live.sha }), ExportFollowResult::unchecked(Some(&repo_str), Some(&live.sha), "none"), (0, Vec::new()), opts);
        }
        let dir = Channel::Prod.releases_root(estate, door_cfg).join(&live.sha);
        (live.sha, dir, "the live release")
    };

    // A recheck holds this export only for a flip or watch on its own release (or one the follower marked tried);
    // a pinned candidate keeps the whole hold.
    let hold_target = (pinned.is_none() && live.follower_live).then_some(target_sha.as_str());
    let receipt_path = resolve_receipt_path(&cfg, global, &release_dir);
    let receipts_dir = cfg.get("bones.goal.receipts_dir").and_then(Value::as_str).filter(|s| !s.trim().is_empty()).map(|s| expand_path(s, global));

    if export_source_sha(&repo_path).is_some_and(|have| sha_matches(&have, &target_sha)) && !opts.force {
        let main_sha = export_main_sha(&repo_path);
        let scan = load_cursor(&state_dir).ok()
            .filter(|c| c.last_refusals.is_empty() && c.last_refused_source.is_none())
            .and_then(|c| c.last_scan)
            .filter(|s| s.target == repo_str && s.source == target_sha && Some(&s.commit) == main_sha.as_ref());
        if !opts.dry_run {
            sync_cursor_from_existing_export(&state_dir, &repo_path, &repo_str, &target_sha, main_sha.as_deref(), now_secs);
        }
        let none_result = ExportFollowResult {
            target: Some(&repo_str),
            export_main: scan.as_ref().map(|s| s.commit.as_str()),
            source_main: Some(&target_sha),
            refusals: scan.as_ref().map(|s| s.refusals),
            private_names: scan.as_ref().map(|s| s.private_names),
            status: "none",
        };
        if let Some(rcp) = receipt_path.as_deref().filter(|_| !opts.dry_run) {
            let source_ok = receipt_source_sha(rcp).is_some_and(|s| sha_matches(&s, &target_sha));
            let main_ok = match (receipt_main_sha(rcp).as_deref(), main_sha.as_deref()) {
                (Some(rm), Some(em)) => sha_matches(rm, em),
                _ => true,
            };
            if source_ok && main_ok {
                return record_and_answer("none", &format!("the export and the review receipt are already of {noun} {}", &target_sha[..12]), now_secs, json!({ "source": target_sha, "review": { "ran": false } }), none_result, (0, Vec::new()), opts);
            }
            if let Err(hold) = canary_hold_check(estate, follower_estate.as_deref(), &cfg, door_cfg, now_secs, hold_target) {
                let def_result = ExportFollowResult {
                    target: Some(&repo_str),
                    export_main: main_sha.as_deref(),
                    source_main: Some(&target_sha),
                    refusals: None,
                    private_names: None,
                    status: "deferred",
                };
                return record_and_answer("deferred", &format!("{hold}; the review waits for it to close"), now_secs, json!({ "source": target_sha, "review": { "ran": false } }), def_result, (0, Vec::new()), opts);
            }
            let rev = run_naive_review(&release_dir, &repo_str, rcp, &target_sha, receipts_dir.as_deref(), &prepare_limits(), now_secs);
            let rc = i32::from(rev.failed());
            let notes = rev.why.clone().into_iter().collect();
            return record_and_answer("none", &format!("the export is already of {noun} {}{}", &target_sha[..12], rev.summary(Some(rcp))), now_secs, json!({ "source": target_sha, "review": rev.to_json(Some(rcp)) }), none_result, (rc, notes), opts);
        }
        return record_and_answer("none", &format!("the export is already of {noun} {}", &target_sha[..12]), now_secs, json!({ "source": target_sha }), none_result, (0, Vec::new()), opts);
    }

    let mut cursor = match load_cursor(&state_dir) {
        Ok(c) => c,
        Err(why) => return record_and_answer("refused", &format!("export-follow state unreadable: {why}"), now_secs, json!({ "source": target_sha }), ExportFollowResult::unchecked(Some(&repo_str), Some(&target_sha), "refused"), (1, vec![why]), opts),
    };
    // A legacy cursor or unreadable ref set cannot prove a repeat. Run the normal checks.
    let target_key = if opts.dry_run { None } else { refusal_target_key(&repo_path) };
    if !opts.force && cursor.last_refused_source.as_deref() == Some(target_sha.as_str())
        && target_key.is_some() && cursor.last_refused_target == target_key
    {
        // A repeated refusal is still a failed timer pass, never green.
        let why = format!("the export of {noun} {} was refused and is not re-attempted until the source or target changes: {}", &target_sha[..12], cursor.last_refusals.join("; "));
        let (refusals, private_names) = refusal_counts_from_lines(&cursor.last_refusals);
        let res = ExportFollowResult { target: Some(&repo_str), export_main: None, source_main: Some(&target_sha), refusals, private_names, status: "refused" };
        return record_and_answer("refused", &why, now_secs, json!({ "source": target_sha }), res, (1, cursor.last_refusals.clone()), opts);
    }

    let home_repo = match resolve_home_repo(&release_dir) {
        Ok(r) => r,
        Err(why) => return record_and_answer("refused", &why, now_secs, json!({ "source": target_sha }), ExportFollowResult::unchecked(Some(&repo_str), Some(&target_sha), "refused"), (1, vec![why.clone()]), opts),
    };
    // Never saved as the cursor's refused source: the receipt, once filed, lets the next pass go on, and the timer's
    // pass starts the run that files it (start_harm1).
    let harm1 = match harm1_gate(&cfg, global, &home_repo, &target_sha) {
        Ok(pass) => pass,
        Err(why) => {
            let started = start_harm1(opts.harm1_launch.as_ref(), opts.dry_run, &harm1_store(&cfg, global), &state_dir, &home_repo, &target_sha, now_secs);
            let why = match started {
                Some(RunStart::Pending(note)) if opts.timer => {
                    let wait = format!("waiting for HARM-1 for {}: {note}", &target_sha[..12]);
                    return record_and_answer("deferred", &wait, now_secs, json!({ "source": target_sha }), ExportFollowResult::unchecked(Some(&repo_str), Some(&target_sha), "deferred"), (0, Vec::new()), opts);
                }
                Some(RunStart::Pending(note) | RunStart::Refused(note)) => format!("{why}; {note}"),
                None => why,
            };
            return record_and_answer("refused", &why, now_secs, json!({ "source": target_sha }), ExportFollowResult::unchecked(Some(&repo_str), Some(&target_sha), "refused"), (1, vec![why.clone()]), opts);
        }
    };
    if let Err(hold) = canary_hold_check(estate, follower_estate.as_deref(), &cfg, door_cfg, now_secs, hold_target) {
        return record_and_answer("deferred", &format!("{hold}; the export waits for it to close"), now_secs, json!({ "source": target_sha }), ExportFollowResult::unchecked(Some(&repo_str), Some(&target_sha), "deferred"), (0, Vec::new()), opts);
    }
    let export_opts = ExportOptions {
        repo: home_repo,
        sha: target_sha.clone(),
        target: Some(repo_str.clone()),
        mode: if opts.dry_run { ExportMode::Check } else { ExportMode::Apply },
        names_file: scrub::resolve_list_file(Some(global), scrub::NAMES_FILE),
        needles_file: scrub::resolve_list_file(Some(global), scrub::NEEDLES_FILE),
        patterns_setting: cfg.get(fleetd_infra::regex::SECRET_PATTERNS_KEY).and_then(Value::as_str).map(str::to_owned),
        pull_label: None,
    };
    let limits = prepare_limits();
    let outcome = match export_tree_with_runtime(&export_opts, &limits, || canary_hold_check(estate, follower_estate.as_deref(), &cfg, door_cfg, now_secs, hold_target).map(|_| ())) {
        Ok(ExportRunOutcome::Done(o)) => o,
        Ok(ExportRunOutcome::Deferred(hold)) => {
            return record_and_answer("deferred", &format!("{hold}; the export aborted before updating refs"), now_secs, json!({ "source": target_sha }), ExportFollowResult::unchecked(Some(&repo_str), Some(&target_sha), "deferred"), (0, Vec::new()), opts);
        }
        Err(err) => {
            let msg = err.to_string();
            if !opts.dry_run {
                cursor.last_refused_source = Some(target_sha.clone());
                cursor.last_refused_target = target_key;
                cursor.last_refused_at = Some(now_secs);
                cursor.last_refusals = vec![msg.clone()];
                let _ = save_cursor(&state_dir, &cursor);
            }
            return record_and_answer("refused", &msg, now_secs, json!({ "source": target_sha }), ExportFollowResult::unchecked(Some(&repo_str), Some(&target_sha), "refused"), (1, vec![msg.clone()]), opts);
        }
    };
    if !outcome.ok {
        let refusal_lines: Vec<String> = outcome.refusals.iter().map(ToString::to_string).collect();
        let res = ExportFollowResult {
            target: Some(&repo_str),
            export_main: None,
            source_main: Some(&target_sha),
            refusals: Some(outcome.refusals.len()),
            private_names: private_name_count(&outcome.refusals),
            status: "refused",
        };
        if !opts.dry_run {
            cursor.last_refused_source = Some(target_sha.clone());
            cursor.last_refused_target = target_key;
            cursor.last_refused_at = Some(now_secs);
            cursor.last_refusals = refusal_lines.clone();
            if let Err(e) = save_cursor(&state_dir, &cursor) {
                return record_and_answer("refused", &format!("{}; state save failed: {e}", outcome.summary), now_secs, json!({ "source": target_sha, "refusals": refusal_lines }), res, (1, refusal_lines), opts);
            }
        }
        return record_and_answer("refused", &outcome.summary, now_secs, json!({ "source": target_sha, "refusals": refusal_lines }), res, (1, refusal_lines), opts);
    }
    if opts.dry_run {
        let dry_res = ExportFollowResult { target: Some(&repo_str), export_main: None, source_main: Some(&target_sha), refusals: Some(0), private_names: Some(0), status: "none" };
        return record_and_answer("dry_run", &format!("dry-run passed for {} ({} files; nothing written); {}", &target_sha[..12], outcome.kept_files, harm1.line()), now_secs, json!({ "source": target_sha, "kept_files": outcome.kept_files, "harm1": harm1.to_json() }), dry_res, (0, Vec::new()), opts);
    }

    // Apply returns the commit it verified (including an already-exported tag). Never substitute
    // a later read of main, or let a catch-up pass manufacture a scan from an empty refusal list.
    let exported_main = outcome.commit.as_deref();
    let refusals = outcome.refusals.len();
    let private_names = private_name_count(&outcome.refusals);
    cursor.last_scan = exported_main.zip(private_names).map(|(commit, private_names)| ExportScan {
        target: repo_str.clone(), source: target_sha.clone(), commit: commit.to_owned(), refusals, private_names,
    });
    cursor.last_exported_source = Some(target_sha.clone());
    cursor.last_exported_commit = outcome.commit.clone();
    cursor.last_exported_at = Some(now_secs);
    cursor.last_file_count = outcome.kept_files;
    cursor.last_target = Some(repo_str.clone());
    cursor.last_refused_source = None;
    cursor.last_refused_target = None;
    cursor.last_refused_at = None;
    cursor.last_refusals.clear();
    if let Err(e) = save_cursor(&state_dir, &cursor) {
        let err_res = ExportFollowResult { target: Some(&repo_str), export_main: exported_main, source_main: Some(&target_sha), refusals: Some(refusals), private_names, status: "refused" };
        return record_and_answer("refused", &format!("export succeeded but saving cursor failed: {e}"), now_secs, json!({ "source": target_sha }), err_res, (1, vec![e]), opts);
    }

    let done_result = ExportFollowResult {
        target: Some(&repo_str),
        export_main: exported_main,
        source_main: Some(&target_sha),
        refusals: Some(refusals),
        private_names,
        status: if outcome.written { "written" } else { "none" },
    };
    let mut review = ReviewOutcome::not_run();
    if let Some(rcp) = receipt_path.as_deref() {
        if let Err(hold) = canary_hold_check(estate, follower_estate.as_deref(), &cfg, door_cfg, now_secs, hold_target) {
            return record_and_answer(
                "exported",
                &format!("exported {} into {repo_str}; {}; {hold}, so the review waits for it to close", &target_sha[..12], harm1.line()),
                now_secs,
                json!({ "harm1": harm1.to_json(), "source": target_sha, "commit": outcome.commit, "tag": outcome.tag, "kept_files": outcome.kept_files, "already_exported": outcome.already_exported, "memory_max_bytes": memory_max_bytes, "review": { "ran": false } }),
                done_result,
                (0, Vec::new()),
                opts,
            );
        }
        review = run_naive_review(&release_dir, &repo_str, rcp, &target_sha, receipts_dir.as_deref(), &limits, now_secs);
    }
    let rc = i32::from(review.failed());
    let notes = review.why.clone().into_iter().collect();
    record_and_answer(
        "exported",
        &format!("exported {} into {repo_str}; {}{}", &target_sha[..12], harm1.line(), review.summary(receipt_path.as_deref())),
        now_secs,
        json!({ "harm1": harm1.to_json(), "source": target_sha, "commit": outcome.commit, "tag": outcome.tag, "kept_files": outcome.kept_files, "already_exported": outcome.already_exported, "memory_max_bytes": memory_max_bytes, "review": review.to_json(receipt_path.as_deref()) }),
        done_result,
        (rc, notes),
        opts,
    )
}

/// Serve `fab release export follow [status] [--json]`.
pub fn export_follow_status(
    global: &Path,
    estate: &Path,
    door_cfg: &DoorSettings,
    fab_home: Option<&Path>,
    as_json: bool,
    now_secs: u64,
) -> CliAnswer {
    let cfg = match load_fleet_settings(global, now_secs) {
        Ok(c) => c,
        Err(why) => return CliAnswer::refuse(3, format!("fab export follow: UNKNOWN \u{2014} {why}")),
    };
    let follower_estate = resolve_follower_estate(&cfg, global, estate, door_cfg);
    let live = resolve_live_release(estate, follower_estate.as_deref(), door_cfg).map(|l| l.sha);
    let cand = pinned_candidate(&cfg);
    let (target, noun) = match &cand {
        Some(c) => (Some(c.as_str()), "the pinned candidate"),
        None => (live.as_deref(), "the live release"),
    };
    let repo_str = expand_path(cfg.get("bones.goal.export_repo").and_then(Value::as_str).unwrap_or_default(), global);
    let have = (!repo_str.is_empty() && Path::new(&repo_str).is_dir()).then(|| export_source_sha(Path::new(&repo_str))).flatten();
    let current = matches!((have.as_deref(), target), (Some(h), Some(t)) if sha_matches(h, t));
    let state_dir = fab_state_dir(fab_home).unwrap_or_else(|| global.join(".state").join(STATE_SUBDIR));
    let last_dec = match read_regular(&state_dir.join("last-decision.json")) {
        Ok(raw) => serde_json::from_slice::<Value>(&raw).ok(),
        Err(_) => None,
    };
    if as_json {
        let doc = json!({
            "live": live, "pinned_candidate": cand,
            "export_repo": if repo_str.is_empty() { Value::Null } else { json!(repo_str) },
            "export_source": have, "current": current, "last_decision": last_dec,
        });
        return CliAnswer::out(0, vec![serde_json::to_string(&doc).unwrap_or_default()]);
    }
    let short = |s: Option<&str>, fb: &str| s.map(|v| v[..v.len().min(12)].to_owned()).unwrap_or_else(|| fb.to_owned());
    let cand_part = cand.as_deref().map_or_else(String::new, |c| format!("pinned candidate {}; ", &c[..12]));
    let mut lines = vec![
        format!("fab export follow: live {}; {cand_part}export {} (source {})", short(live.as_deref(), "none"), if repo_str.is_empty() { "unset" } else { &repo_str }, short(have.as_deref(), "unread")),
        format!("fab export follow: {}", if current { format!("the export is of {noun}") } else { format!("the export is not of {noun}; the next pass re-exports it") }),
    ];
    if let Some(dec) = last_dec {
        let act = dec.get("action").and_then(Value::as_str).unwrap_or("unknown");
        let why = dec.get("why").and_then(Value::as_str).unwrap_or("");
        let at = dec.get("at").map(ToString::to_string).unwrap_or_else(|| "-".to_owned());
        lines.push(format!("fab export follow: last pass {at}: {act} \u{2014} {why}"));
    }
    CliAnswer::out(0, lines)
}
