//! Dependency upgrade registry reader, release-watch pass (decoupled from `seats.do_not_track`),
//! and overdue old-Orca-daemon notifier.
//!
//! Reads `upgrades.dependencies` (`<name>=<json>` keyed rows) so any site or operator can list its own
//! dependencies with `owner`, `new_version`, optional `release_source`, `what_to_read`, `rehearsal`,
//! `act`, `check`, and `way_back`.
//! Release detection checks local override tags (`<global>/.state/upgrades/releases/<dep>`), structured
//! `release_source` probes (`github:<owner>/<repo>`, `npm:<pkg>`, `file:<path>`, `versions_dir:<path>`
//! over credential-free bounded HTTP), and legacy `orca` / `claude-code` signals, decoupled from
//! `seats.do_not_track`, filing one deduplicated row per new release with its owner.

use std::fs;
use std::path::{Path, PathBuf};

use fleetd_infra::fs::configwrite::expand_path;
use fleetd_infra::fs::{read_no_follow, replace_atomic, LockGuard, ReplaceOptions};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::settings::Settings;
use crate::upstream_watch::{day_at, parse_vkey, ReportRow};

/// Setting key holding the per-dependency upgrade registry (`<dep>=<json>` rows).
pub const DEPENDENCIES_KEY: &str = "upgrades.dependencies";
/// Incident lead fallback when a dependency's `owner` is `"lead"`.
pub const LEAD_SEAT_KEY: &str = "incidents.lead_seat";
/// Orca release feed tag file written by `orca-release-check`.
pub const ORCA_TAG_KEY: &str = "seats.orca_release_tag_file";
/// Days before an old Orca daemon holding live seats is overdue.
pub const LAG_DAYS_KEY: &str = "seats.version_lag_days";

const STATE_MAX_BYTES: u64 = 1024 * 1024;
const TAG_MAX_BYTES: u64 = 4096;

/// One parsed entry from `upgrades.dependencies`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DependencySpec {
    pub name: String,
    pub owner: String,
    pub new_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_source: Option<String>,
    pub what_to_read: String,
    pub rehearsal: String,
    pub act: String,
    pub check: String,
    pub way_back: String,
}

/// Summary returned by [`notify_overdue_old_daemons`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotifySummary {
    pub filed: usize,
    pub deduped: usize,
}

/// Parse `<name>=<json>` rows from `upgrades.dependencies`, skipping empty/malformed entries cleanly.
pub fn parse_dependencies(words: &[String]) -> Vec<DependencySpec> {
    let mut out = Vec::new();
    for raw in words {
        let Some((name, body)) = raw.split_once('=') else { continue };
        let name = name.trim();
        if name.is_empty() {
            continue;
        }
        let Ok(obj) = serde_json::from_str::<Value>(body.trim()) else { continue };
        let field = |k: &str| obj.get(k).and_then(Value::as_str).unwrap_or("").trim().to_owned();
        let owner = field("owner");
        let new_version = field("new_version");
        let release_source = {
            let raw = field("release_source");
            (!raw.is_empty()).then_some(raw)
        };
        let what_to_read = field("what_to_read");
        let rehearsal = field("rehearsal");
        let act = field("act");
        let check = field("check");
        let way_back = field("way_back");
        if new_version.is_empty()
            || what_to_read.is_empty()
            || rehearsal.is_empty()
            || act.is_empty()
            || check.is_empty()
            || way_back.is_empty()
        {
            continue;
        }
        out.push(DependencySpec {
            name: name.to_owned(),
            owner: if owner.is_empty() { "lead".to_owned() } else { owner },
            new_version,
            release_source,
            what_to_read,
            rehearsal,
            act,
            check,
            way_back,
        });
    }
    out
}

/// Resolve a dependency's owner: `"lead"` resolves to `incidents.lead_seat` when configured.
pub fn resolve_owner(dep_owner: &str, lead_seat: &str) -> String {
    let trimmed = dep_owner.trim();
    if trimmed.is_empty() || trimmed == "lead" {
        let lead = lead_seat.trim();
        if !lead.is_empty() {
            return lead.to_owned();
        }
        return "lead".to_owned();
    }
    trimmed.to_owned()
}

pub fn state_path_under(fleet_global: &Path) -> PathBuf {
    fleet_global.join(".state").join("upgrades").join("state.json")
}

fn strip_version_prefix(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_start_matches(['v', 'V']).trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn read_tag_file(path: &Path) -> Option<String> {
    let (bytes, _) = read_no_follow(path, TAG_MAX_BYTES, false).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let line = text.lines().next()?;
    strip_version_prefix(line)
}

fn newest_semver_in_dir(dir: &Path) -> Option<String> {
    let entries = fs::read_dir(dir).ok()?;
    let mut best: Option<(Vec<u64>, String)> = None;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(vkey) = parse_vkey(&name) else { continue };
        let better = best.as_ref().is_none_or(|(b, _)| vkey > *b);
        if better {
            best = Some((vkey, name));
        }
    }
    best.map(|(_, v)| v)
}

fn valid_github_repo(repo: &str) -> Option<(&str, &str)> {
    let (owner, name) = repo.split_once('/')?;
    if name.contains('/') {
        return None;
    }
    let ok = |s: &str| {
        !s.is_empty()
            && !s.contains("..")
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    };
    (ok(owner) && ok(name)).then_some((owner, name))
}

fn valid_npm_pkg(pkg: &str) -> bool {
    if pkg.is_empty() || pkg.contains("..") || pkg.starts_with('/') || pkg.ends_with('/') {
        return false;
    }
    let slash_count = pkg.bytes().filter(|b| *b == b'/').count();
    if slash_count > 1 || (slash_count == 1 && !pkg.starts_with('@')) {
        return false;
    }
    pkg.bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'@' | b'/' | b'-' | b'_' | b'.'))
}

/// Probe a structured `release_source` (`github:<owner>/<repo>`, `npm:<pkg>`, `file:<path>`,
/// or `versions_dir:<path>`) using the injected bounded credential-free HTTP fetcher.
pub fn probe_release_source<F>(
    source: &str,
    timeout_s: i64,
    max_bytes: usize,
    http_get: &F,
) -> Option<String>
where
    F: Fn(&str, i64, usize) -> Result<String, String>,
{
    let source = source.trim();
    if let Some(repo) = source.strip_prefix("github:") {
        let (owner, name) = valid_github_repo(repo.trim())?;
        let release_url = format!("https://api.github.com/repos/{owner}/{name}/releases/latest");
        if let Some(tag) = http_get(&release_url, timeout_s, max_bytes)
            .ok()
            .and_then(|body| serde_json::from_str::<Value>(&body).ok())
            .and_then(|val| val.get("tag_name").and_then(Value::as_str).and_then(strip_version_prefix))
        {
            return Some(tag);
        }
        let tags_url = format!("https://api.github.com/repos/{owner}/{name}/tags?per_page=1");
        return http_get(&tags_url, timeout_s, max_bytes)
            .ok()
            .and_then(|body| serde_json::from_str::<Value>(&body).ok())
            .and_then(|val| {
                val.as_array()?
                    .first()
                    .and_then(|entry| entry.get("name"))
                    .and_then(Value::as_str)
                    .and_then(strip_version_prefix)
            });
    }
    if let Some(pkg) = source.strip_prefix("npm:") {
        let pkg = pkg.trim();
        if !valid_npm_pkg(pkg) {
            return None;
        }
        let url = format!("https://registry.npmjs.org/{pkg}/latest");
        let body = http_get(&url, timeout_s, max_bytes).ok()?;
        let Value::Object(map) = serde_json::from_str::<Value>(&body).ok()? else {
            return None;
        };
        return map
            .get("version")
            .and_then(Value::as_str)
            .and_then(strip_version_prefix);
    }
    if let Some(path) = source.strip_prefix("file:") {
        let path = path.trim();
        if path.is_empty() {
            return None;
        }
        let expanded = expand_path(path, None);
        return read_tag_file(&expanded);
    }
    if let Some(dir) = source.strip_prefix("versions_dir:") {
        let dir = dir.trim();
        if dir.is_empty() {
            return None;
        }
        let expanded = expand_path(dir, None);
        return newest_semver_in_dir(&expanded);
    }
    None
}

fn observed_release<F>(
    fleet_global: &Path,
    settings: &Settings,
    dep: &DependencySpec,
    http_get: &F,
) -> Option<String>
where
    F: Fn(&str, i64, usize) -> Result<String, String>,
{
    let local_file = fleet_global.join(".state").join("upgrades").join("releases").join(&dep.name);
    if let Some(tag) = read_tag_file(&local_file) {
        return Some(tag);
    }
    if let Some(src) = dep.release_source.as_deref() {
        let timeout_s = settings.int("upstream_watch.fetch_timeout_s").clamp(1, 600);
        let max_bytes = settings
            .int("upstream_watch.fetch_max_bytes")
            .clamp(4096, 16_777_216) as usize;
        if let Some(tag) = probe_release_source(src, timeout_s, max_bytes, http_get) {
            return Some(tag);
        }
    }
    if dep.name == "orca" {
        let raw = settings.text(ORCA_TAG_KEY);
        if !raw.trim().is_empty() {
            let expanded = expand_path(raw.trim(), None);
            if let Some(tag) = read_tag_file(&expanded) {
                return Some(tag);
            }
        }
    }
    if dep.name == "claude-code" {
        let raw = settings.text("upstream_watch.versions_dir");
        if !raw.trim().is_empty() {
            let expanded = expand_path(raw.trim(), None);
            if let Some(tag) = newest_semver_in_dir(&expanded) {
                return Some(tag);
            }
        }
    }
    None
}

fn load_state(state_path: &Path) -> Result<Map<String, Value>, String> {
    match read_no_follow(state_path, STATE_MAX_BYTES, false) {
        Ok((bytes, _)) => match serde_json::from_slice::<Value>(&bytes) {
            Ok(Value::Object(map)) => Ok(map),
            Ok(_) => Err("upgrades state is not a JSON object".into()),
            Err(e) => Err(format!("upgrades state did not parse ({e})")),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Map::new()),
        Err(e) => Err(format!("upgrades state did not read ({e})")),
    }
}

fn save_state(state_path: &Path, state: &Map<String, Value>) -> Result<(), String> {
    if let Some(parent) = state_path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create upgrades state dir ({e})"))?;
    }
    let body = serde_json::to_string_pretty(&Value::Object(state.clone()))
        .map_err(|e| format!("encode upgrades state ({e})"))?;
    replace_atomic(state_path, format!("{body}\n").as_bytes(), ReplaceOptions { mode: 0o600 })
        .map_err(|e| format!("write upgrades state ({e})"))
}

/// Run the dependency-release pass across `upgrades.dependencies` (decoupled from `seats.do_not_track`)
/// with an injectable bounded HTTP fetcher for `release_source` probes.
/// Posts one deterministic keyed row per newly observed release and persists the filed cursor atomically.
/// Performs zero filesystem writes (no state dir or lock file) when no new release or overdue daemon is present.
pub fn run_dependencies_pass<F, P>(
    fleet_global: &Path,
    dry_run: bool,
    now_s: i64,
    http_get: F,
    poster: P,
) -> Vec<ReportRow>
where
    F: Fn(&str, i64, usize) -> Result<String, String>,
    P: Fn(&str, &str) -> Result<Option<String>, String>,
{
    let day = day_at(now_s);
    let settings = Settings::load(fleet_global);
    let deps = parse_dependencies(&settings.words_raw(DEPENDENCIES_KEY));
    let lead_seat = settings.text(LEAD_SEAT_KEY);
    let lag_days = settings.int(LAG_DAYS_KEY).max(0) as u64;

    if deps.is_empty() {
        return vec![ReportRow {
            watch: Some("upgrades".into()),
            day: Some(day),
            stage: "dependencies".into(),
            outcome: "verified_idle".into(),
            posted: false,
            deduped: false,
            row: None,
            key: None,
            text: None,
            why: Some("upgrades.dependencies is empty".into()),
        }];
    }

    let state_path = state_path_under(fleet_global);
    let observed: Vec<(&DependencySpec, String)> = deps
        .iter()
        .filter_map(|dep| observed_release(fleet_global, &settings, dep, &http_get).map(|v| (dep, v)))
        .collect();

    // Read existing state read-only first so an idle pass (no new releases) creates no state dir or lock file.
    let pre_state = match load_state(&state_path) {
        Ok(s) => s,
        Err(why) => {
            return vec![ReportRow {
                watch: Some("upgrades".into()),
                day: Some(day),
                stage: "dependencies".into(),
                outcome: "failed".into(),
                posted: false,
                deduped: false,
                row: None,
                key: None,
                text: None,
                why: Some(why),
            }];
        }
    };
    let pre_filed = pre_state
        .get("filed_releases")
        .and_then(Value::as_object);
    let needs_post = observed.iter().any(|(dep, version)| {
        pre_filed
            .and_then(|m| m.get(&dep.name))
            .and_then(Value::as_object)
            .and_then(|m| m.get("version").and_then(Value::as_str))
            != Some(version.as_str())
    });

    let mut rows = Vec::new();
    if !observed.is_empty() && (dry_run || !needs_post) {
        let mut filed_releases = pre_filed.cloned().unwrap_or_default();
        for (dep, version) in &observed {
            let key = format!("upgrades:release:{}:{version}", dep.name);
            let prior = filed_releases
                .get(&dep.name)
                .and_then(Value::as_object)
                .and_then(|m| m.get("version").and_then(Value::as_str));
            if prior == Some(version.as_str()) {
                let prior_row = filed_releases
                    .get(&dep.name)
                    .and_then(|m| m.get("row").and_then(Value::as_str))
                    .map(str::to_owned);
                rows.push(ReportRow {
                    watch: Some("upgrades".into()),
                    day: Some(day.clone()),
                    stage: dep.name.clone(),
                    outcome: "verified_idle".into(),
                    posted: false,
                    deduped: true,
                    row: prior_row,
                    key: Some(key),
                    text: None,
                    why: Some(format!("{} {version} already filed", dep.name)),
                });
                continue;
            }
            let owner = resolve_owner(&dep.owner, &lead_seat);
            let text = format!(
                "@{owner} UPGRADE {} {version} (cause: upgrade/{}/{version}). Follow fleet-maintenance Upgrades — read: {} | rehearsal: {} | act: {} | check: {} | way back: {}.",
                dep.name, dep.name, dep.what_to_read, dep.rehearsal, dep.act, dep.check, dep.way_back
            );
            filed_releases.insert(dep.name.clone(), json!({"version": version}));
            rows.push(ReportRow {
                watch: Some("upgrades".into()),
                day: Some(day.clone()),
                stage: dep.name.clone(),
                outcome: "updated".into(),
                posted: false,
                deduped: false,
                row: None,
                key: Some(key),
                text: Some(text),
                why: Some("dry run: no row or state written".into()),
            });
        }
    } else if !observed.is_empty() {
        let lock_path = PathBuf::from(format!("{}.lock", state_path.display()));
        if let Some(parent) = lock_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let _guard = match LockGuard::try_exclusive(&lock_path) {
            Ok(g) => g,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                return vec![ReportRow {
                    watch: Some("upgrades".into()),
                    day: Some(day),
                    stage: "dependencies".into(),
                    outcome: "busy".into(),
                    posted: false,
                    deduped: false,
                    row: None,
                    key: None,
                    text: None,
                    why: Some("upgrades lock is held by another pass".into()),
                }];
            }
            Err(e) => {
                return vec![ReportRow {
                    watch: Some("upgrades".into()),
                    day: Some(day),
                    stage: "dependencies".into(),
                    outcome: "failed".into(),
                    posted: false,
                    deduped: false,
                    row: None,
                    key: None,
                    text: None,
                    why: Some(format!("upgrades lock failed ({e})")),
                }];
            }
        };

        let mut state = match load_state(&state_path) {
            Ok(s) => s,
            Err(why) => {
                return vec![ReportRow {
                    watch: Some("upgrades".into()),
                    day: Some(day),
                    stage: "dependencies".into(),
                    outcome: "failed".into(),
                    posted: false,
                    deduped: false,
                    row: None,
                    key: None,
                    text: None,
                    why: Some(why),
                }];
            }
        };

        let mut filed_releases = state
            .get("filed_releases")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let mut changed = false;

        for (dep, version) in &observed {
            let key = format!("upgrades:release:{}:{version}", dep.name);
            let prior = filed_releases
                .get(&dep.name)
                .and_then(Value::as_object)
                .and_then(|m| m.get("version").and_then(Value::as_str));
            if prior == Some(version.as_str()) {
                let prior_row = filed_releases
                    .get(&dep.name)
                    .and_then(|m| m.get("row").and_then(Value::as_str))
                    .map(str::to_owned);
                rows.push(ReportRow {
                    watch: Some("upgrades".into()),
                    day: Some(day.clone()),
                    stage: dep.name.clone(),
                    outcome: "verified_idle".into(),
                    posted: false,
                    deduped: true,
                    row: prior_row,
                    key: Some(key),
                    text: None,
                    why: Some(format!("{} {version} already filed", dep.name)),
                });
                continue;
            }
            let owner = resolve_owner(&dep.owner, &lead_seat);
            let text = format!(
                "@{owner} UPGRADE {} {version} (cause: upgrade/{}/{version}). Follow fleet-maintenance Upgrades — read: {} | rehearsal: {} | act: {} | check: {} | way back: {}.",
                dep.name, dep.name, dep.what_to_read, dep.rehearsal, dep.act, dep.check, dep.way_back
            );
            match poster(&text, &key) {
                Ok(Some(row_id)) if !row_id.is_empty() => {
                    filed_releases.insert(
                        dep.name.clone(),
                        json!({"version": version, "row": row_id, "owner": owner, "at": now_s, "key": key}),
                    );
                    changed = true;
                    rows.push(ReportRow {
                        watch: Some("upgrades".into()),
                        day: Some(day.clone()),
                        stage: dep.name.clone(),
                        outcome: "updated".into(),
                        posted: true,
                        deduped: false,
                        row: Some(row_id),
                        key: Some(key),
                        text: Some(text),
                        why: None,
                    });
                }
                other => {
                    let why = other
                        .err()
                        .unwrap_or_else(|| "the machine row returned no id; no cursor advanced".into());
                    rows.push(ReportRow {
                        watch: Some("upgrades".into()),
                        day: Some(day.clone()),
                        stage: dep.name.clone(),
                        outcome: "post_failed".into(),
                        posted: false,
                        deduped: false,
                        row: None,
                        key: Some(key),
                        text: Some(text),
                        why: Some(why),
                    });
                }
            }
        }

        if changed {
            state.insert("schema".into(), json!(1));
            state.insert("filed_releases".into(), Value::Object(filed_releases));
            if let Err(e) = save_state(&state_path, &state) {
                rows.push(ReportRow {
                    watch: Some("upgrades".into()),
                    day: Some(day.clone()),
                    stage: "dependencies".into(),
                    outcome: "state_failed".into(),
                    posted: false,
                    deduped: false,
                    row: None,
                    key: None,
                    text: None,
                    why: Some(e),
                });
            }
        }
    }

    // Check registered seats under `<fleet_global>/fleetd-front/{seats,harness-sessions}` (and legacy `<fleet_global>/seats`)
    // for seats stuck on an old Orca daemon past `seats.version_lag_days`, taking the lock only when overdue seats exist.
    if !dry_run {
        let seat_pids = read_seat_pids_under(fleet_global);
        if !seat_pids.is_empty() {
            let orca_owner = deps
                .iter()
                .find(|d| d.name == "orca")
                .map(|d| resolve_owner(&d.owner, &lead_seat))
                .unwrap_or_else(|| resolve_owner("lead", &lead_seat));
            let tag_raw = settings.text(ORCA_TAG_KEY);
            let tag_path = (!tag_raw.trim().is_empty()).then(|| expand_path(tag_raw.trim(), None));
            let proc_root = Path::new("/proc");
            #[cfg(unix)]
            let uid = {
                use std::os::unix::fs::MetadataExt as _;
                fs::metadata(proc_root.join("self")).ok().map(|m| m.uid())
            };
            #[cfg(not(unix))]
            let uid = None;
            let look = fleetd_seats::versionlag::OrcaLook {
                proc_root,
                uid,
                runtime_file: None,
                release_tag_file: tag_path.as_deref(),
            };
            let report = fleetd_seats::versionlag::read_old_daemon_seats(&look, &seat_pids, now_s as f64, lag_days);
            let overdue_count = report.get("overdue_count").and_then(Value::as_u64).unwrap_or(0);
            if overdue_count > 0 {
                let mut post_mut = |t: &str, k: &str| poster(t, k);
                if notify_overdue_old_daemons(fleet_global, &report, &orca_owner, now_s, &mut post_mut)
                    .is_ok_and(|summary| summary.filed > 0)
                {
                    rows.push(ReportRow {
                        watch: Some("upgrades".into()),
                        day: Some(day.clone()),
                        stage: "orca-old-daemon".into(),
                        outcome: "updated".into(),
                        posted: true,
                        deduped: false,
                        row: None,
                        key: None,
                        text: report.get("line").and_then(Value::as_str).map(str::to_owned),
                        why: None,
                    });
                }
            }
        }
    }

    if rows.is_empty() {
        rows.push(ReportRow {
            watch: Some("upgrades".into()),
            day: Some(day),
            stage: "dependencies".into(),
            outcome: "verified_idle".into(),
            posted: false,
            deduped: false,
            row: None,
            key: None,
            text: None,
            why: Some("no new dependency releases observed".into()),
        });
    }
    rows
}

/// Emit one deduplicated row to the upgrades owner for every seat still running on an old Orca daemon
/// past the configured overdue threshold (`seats.version_lag_days`, default 1 day).
pub fn notify_overdue_old_daemons<P>(
    fleet_global: &Path,
    report: &Value,
    owner: &str,
    now_s: i64,
    poster: &mut P,
) -> Result<NotifySummary, String>
where
    P: FnMut(&str, &str) -> Result<Option<String>, String>,
{
    let state_path = state_path_under(fleet_global);
    let lock_path = PathBuf::from(format!("{}.lock", state_path.display()));
    if let Some(parent) = lock_path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create upgrades state dir ({e})"))?;
    }
    let _guard = LockGuard::try_exclusive(&lock_path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::WouldBlock {
            "upgrades state lock is held by another pass".to_owned()
        } else {
            format!("lock upgrades state ({e})")
        }
    })?;

    let mut state = load_state(&state_path)?;
    let mut filed = state
        .get("filed_old_daemons")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut summary = NotifySummary::default();
    let mut changed = false;

    for row in report.get("seats").and_then(Value::as_array).into_iter().flatten() {
        if row.get("overdue").and_then(Value::as_bool) != Some(true) {
            continue;
        }
        let seat = row.get("seat").and_then(Value::as_str).unwrap_or("unknown");
        let dpid = row
            .get("daemon_pid")
            .and_then(Value::as_u64)
            .or_else(|| row.get("host_pid").and_then(Value::as_u64))
            .unwrap_or(0);
        let dver = row.get("daemon_version").and_then(Value::as_str).unwrap_or("unknown");
        let dexe = row
            .get("daemon_exe")
            .and_then(Value::as_str)
            .or_else(|| row.get("host_exe").and_then(Value::as_str))
            .unwrap_or("unknown");
        let since_iso = row.get("since_iso").and_then(Value::as_str).unwrap_or("unknown");
        let hours = row.get("age_s").and_then(Value::as_f64).unwrap_or(0.0) / 3600.0;
        let key = format!("upgrades:old-daemon:{seat}:{dpid}");

        if filed.contains_key(&key) {
            summary.deduped += 1;
            continue;
        }

        let target = if owner.trim().is_empty() { "lead" } else { owner.trim() };
        let text = format!(
            "@{target} OLD ORCA DAEMON OVERDUE (cause: upgrade/orca-old-daemon/{seat}/{dpid}): seat {seat} still runs on daemon {dver} (pid {dpid}, {dexe}) since {since_iso} ({hours:.1}h ago). Finish Half B of fleet-maintenance Upgrades by rolling {seat} at a quiet pause onto the current daemon."
        );
        let row_id = poster(&text, &key)?
            .filter(|id| !id.is_empty())
            .ok_or_else(|| "the machine row returned no id; no cursor advanced".to_owned())?;
        filed.insert(
            key,
            json!({"seat": seat, "daemon_pid": dpid, "daemon_version": dver, "since_iso": since_iso, "row": row_id, "at": now_s}),
        );
        summary.filed += 1;
        changed = true;
    }

    if changed {
        state.insert("schema".into(), json!(1));
        state.insert("filed_old_daemons".into(), Value::Object(filed));
        save_state(&state_path, &state)?;
    }

    Ok(summary)
}

/// Discover live `(seat, pid)` pairs under `<fleet_global>`, preferring `<fleet_global>/fleetd-front/seats`
/// (`session_pid` or `pid`), then `<fleet_global>/fleetd-front/harness-sessions`, then legacy `<fleet_global>/seats`,
/// verifying PID liveness against `/proc`.
pub fn read_seat_pids_under(fleet_global: &Path) -> Vec<(String, u32)> {
    read_seat_pids_under_proc(fleet_global, Path::new("/proc"))
}

/// Discover live `(seat, pid)` pairs under `<fleet_global>` against `proc_root` (`/proc` in production,
/// or a synthetic procfs root in tests). Dead or PID-reused entries are skipped; among multiple live
/// `harness-sessions/*.json` entries for one seat, the highest `at` timestamp wins (tie-broken by highest PID).
pub fn read_seat_pids_under_proc(fleet_global: &Path, proc_root: &Path) -> Vec<(String, u32)> {
    let mut by_seat: std::collections::BTreeMap<String, u32> = std::collections::BTreeMap::new();
    let front = fleet_global.join("fleetd-front");
    for (seat, pid) in read_seat_pids(&front.join("seats")) {
        if proc_root.join(pid.to_string()).is_dir() {
            by_seat.entry(seat).or_insert(pid);
        }
    }
    for (seat, pid) in read_harness_session_pids(&front.join("harness-sessions"), proc_root) {
        by_seat.entry(seat).or_insert(pid);
    }
    for (seat, pid) in read_seat_pids(&fleet_global.join("seats")) {
        if proc_root.join(pid.to_string()).is_dir() {
            by_seat.entry(seat).or_insert(pid);
        }
    }
    by_seat.into_iter().collect()
}

fn read_seat_pids(seats_dir: &Path) -> Vec<(String, u32)> {
    let Ok(entries) = fs::read_dir(seats_dir) else { return Vec::new() };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Ok((bytes, _)) = read_no_follow(&path, 256 * 1024, false) else { continue };
        let Ok(Value::Object(map)) = serde_json::from_slice::<Value>(&bytes) else { continue };
        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("").to_owned();
        let seat = map.get("seat").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or(&stem).to_owned();
        let pid = map
            .get("session_pid")
            .and_then(Value::as_u64)
            .or_else(|| map.get("pid").and_then(Value::as_u64))
            .and_then(|p| u32::try_from(p).ok())
            .filter(|p| *p > 0);
        if let Some(pid) = pid {
            out.push((seat, pid));
        }
    }
    out
}

fn json_start_ticks(map: &Map<String, Value>) -> Option<String> {
    match map.get("start") {
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        }
        Some(Value::Number(n)) => n.as_u64().map(|v| v.to_string()),
        _ => None,
    }
}

fn proc_start_ticks(proc_root: &Path, pid: u32) -> Option<String> {
    let stat_path = proc_root.join(pid.to_string()).join("stat");
    let (bytes, _) = read_no_follow(&stat_path, 4096, false).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let after = text.rsplit_once(')')?.1;
    let ticks = after.split_whitespace().nth(19)?.trim();
    (!ticks.is_empty()).then(|| ticks.to_owned())
}

fn harness_session_pid_alive(proc_root: &Path, pid: u32, expected_start: Option<&str>) -> bool {
    if !proc_root.join(pid.to_string()).is_dir() {
        return false;
    }
    if let Some(expected) = expected_start.map(str::trim).filter(|s| !s.is_empty()) {
        if proc_start_ticks(proc_root, pid).is_some_and(|actual| actual != expected) {
            return false;
        }
    }
    true
}

fn read_harness_session_pids(hs_dir: &Path, proc_root: &Path) -> Vec<(String, u32)> {
    let Ok(entries) = fs::read_dir(hs_dir) else { return Vec::new() };
    let mut best: std::collections::BTreeMap<String, (f64, u32)> = std::collections::BTreeMap::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Ok((bytes, _)) = read_no_follow(&path, 256 * 1024, false) else { continue };
        let Ok(Value::Object(map)) = serde_json::from_slice::<Value>(&bytes) else { continue };
        let Some(seat) = map.get("seat").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        let Some(pid) = map
            .get("pid")
            .and_then(Value::as_u64)
            .and_then(|p| u32::try_from(p).ok())
            .or_else(|| path.file_stem().and_then(|s| s.to_str()).and_then(|s| s.parse::<u32>().ok()))
            .filter(|p| *p > 0)
        else {
            continue;
        };
        let start = json_start_ticks(&map);
        if !harness_session_pid_alive(proc_root, pid, start.as_deref()) {
            continue;
        }
        let at = map
            .get("at")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite())
            .unwrap_or(f64::NEG_INFINITY);
        let replace = match best.get(seat) {
            None => true,
            Some(&(best_at, best_pid)) => match at.total_cmp(&best_at) {
                std::cmp::Ordering::Greater => true,
                std::cmp::Ordering::Equal => pid > best_pid,
                std::cmp::Ordering::Less => false,
            },
        };
        if replace {
            best.insert(seat.to_owned(), (at, pid));
        }
    }
    best.into_iter().map(|(seat, (_, pid))| (seat, pid)).collect()
}
