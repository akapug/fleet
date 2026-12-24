//! `fab mirror ensure|status|timer` + `fab src` bare-mirror owner and readers.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, UNIX_EPOCH};

use fleetd_infra::crypto::sha256_hex;
use fleetd_infra::fs::{read_regular, replace_atomic, LockGuard, ReplaceOptions};
use fleetd_infra::regex::python as py_regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

pub const RECORD: &str = "fab-store.json";
pub const SUFFIX: &str = ".git";
pub const USAGE: &str = "fab mirror ensure [--repo R [--json] | --all] | status [--repo R] [--probe] [--json] | timer";
const SRC_USAGE: &str = "fab src [--repo R] diff|show|blame|log|cat|ls <args>";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct MirrorConfig {
    pub root: PathBuf,
    pub probe_ledger: PathBuf,
    pub read_branches: Vec<String>,
    pub lane_prefix: String,
    pub refresh_s: u64,
    pub stale_s: u64,
    pub git_timeout_s: u64,
    pub refresh_timeout_s: u64,
    pub low_speed_limit_bytes: u64,
    pub low_speed_time_s: u64,
    pub ref_max_age_days: u64,
    pub ship_grace_min: u64,
    pub service_slice: String,
    pub cpu_quota_percent: u64,
    pub memory_max_gb: u64,
    pub fab_bin: String,
    pub systemd_user_dir: PathBuf,
}

fn which_fab() -> String {
    if let Ok(path) = std::env::var("PATH") {
        for dir in path.split(':') {
            if dir.is_empty() {
                continue;
            }
            let cand = Path::new(dir).join("fab");
            let ok = cand
                .metadata()
                .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
                .unwrap_or(false);
            if ok {
                return cand.to_string_lossy().into_owned();
            }
        }
    }
    "fab".into()
}

fn default_systemd_user_dir() -> PathBuf {
    let base = std::env::var("XDG_CONFIG_HOME")
        .ok()
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            Path::new(&std::env::var("HOME").unwrap_or_default())
                .join(".config")
        });
    base.join("systemd").join("user")
}

impl MirrorConfig {
    pub fn for_state_dir(state_dir: &Path) -> Self {
        Self {
            root: state_dir.join("store"),
            probe_ledger: state_dir.join("store-src-probe.jsonl"),
            read_branches: vec!["main".into()],
            lane_prefix: "refs/heads/lane/".into(),
            refresh_s: 300,
            stale_s: 1800,
            git_timeout_s: 900,
            refresh_timeout_s: 120,
            low_speed_limit_bytes: 1000,
            low_speed_time_s: 60,
            ref_max_age_days: 7,
            ship_grace_min: 60,
            service_slice: "fleet.slice".into(),
            cpu_quota_percent: 200,
            memory_max_gb: 2,
            fab_bin: which_fab(),
            systemd_user_dir: default_systemd_user_dir(),
        }
    }

    pub(crate) fn from_env_or(fallback_state_dir: &Path) -> Result<Self, String> {
        Self::from_fab_home_or(fleetd_infra::fabhome::fab_home(), fallback_state_dir)
    }

    pub(crate) fn from_fab_home_or(fab_home: Option<PathBuf>, fallback_state_dir: &Path) -> Result<Self, String> {
        let state_dir = fab_home
            .as_ref()
            .map(|h| h.join("_global").join(".state"))
            .unwrap_or_else(|| fallback_state_dir.to_path_buf());
        let mut cfg = Self::for_state_dir(&state_dir);
        let Some(fab) = fab_home else { return Ok(cfg); };
        let path = fab.join("_global").join("settings.json");
        let bytes = match read_regular(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(cfg),
            Err(e) => return Err(format!("reading {}: {e}", path.display())),
        };
        let doc: Value = serde_json::from_slice(&bytes)
            .map_err(|e| format!("{}: invalid JSON: {e}", path.display()))?;
        let Some(obj) = doc.as_object() else {
            return Err(format!("{}: settings file is not a JSON object", path.display()));
        };
        let home = std::env::var("HOME").ok();
        let cwd = std::env::current_dir().ok();
        let state_str = state_dir.to_string_lossy();
        let expand = |v: &str| {
            let replaced = v.replace("{state}", &state_str);
            fleetd_infra::fabhome::absolute(&replaced, home.as_deref(), cwd.as_deref())
        };
        if let Some(v) = obj.get("fab.store.root").and_then(Value::as_str) { cfg.root = expand(v); }
        if let Some(v) = obj.get("fab.store.probe_ledger").and_then(Value::as_str) { cfg.probe_ledger = expand(v); }
        if let Some(v) = obj.get("fab.store.lane_prefix").and_then(Value::as_str) { cfg.lane_prefix = v.to_string(); }
        if let Some(arr) = obj.get("fab.store.read_branches").and_then(Value::as_array) {
            let words: Vec<String> = arr.iter().filter_map(Value::as_str).map(str::to_string).collect();
            if !words.is_empty() { cfg.read_branches = words; }
        }
        if let Some(v) = obj.get("fab.store.refresh_s").and_then(Value::as_u64) { cfg.refresh_s = v; }
        if let Some(v) = obj.get("fab.store.stale_s").and_then(Value::as_u64) { cfg.stale_s = v; }
        if let Some(v) = obj.get("fab.store.git_timeout_s").and_then(Value::as_u64) { cfg.git_timeout_s = v; }
        if let Some(v) = obj.get("fab.store.refresh_timeout_s").and_then(Value::as_u64) { cfg.refresh_timeout_s = v; }
        if let Some(v) = obj.get("fab.store.low_speed_limit_bytes").and_then(Value::as_u64) { cfg.low_speed_limit_bytes = v; }
        if let Some(v) = obj.get("fab.store.low_speed_time_s").and_then(Value::as_u64) { cfg.low_speed_time_s = v; }
        if let Some(v) = obj.get("fab.store.ref_max_age_days").and_then(Value::as_u64) { cfg.ref_max_age_days = v; }
        if let Some(v) = obj.get("fab.store.ship_grace_min").and_then(Value::as_u64) { cfg.ship_grace_min = v; }
        if let Some(v) = obj.get("servicetier.slice").and_then(Value::as_str).filter(|s| !s.is_empty()) { cfg.service_slice = v.to_string(); }
        if let Some(v) = obj.get("fabunits.cpu_quota_percent").and_then(Value::as_u64).filter(|&n| (10..=1600).contains(&n)) {
            cfg.cpu_quota_percent = v;
        }
        if let Some(v) = obj.get("fabunits.memory_max_gb").and_then(Value::as_u64).filter(|&n| (1..=64).contains(&n)) {
            cfg.memory_max_gb = v;
        }
        Ok(cfg)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ResolvedMirror {
    pub name: String,
    pub path: PathBuf,
    pub url: String,
    pub repo: Option<PathBuf>,
    pub ensure: String,
}

pub fn mirror_name(url: &str) -> String {
    let trimmed = url.trim_end_matches('/');
    let tail = trimmed.strip_suffix(".git").unwrap_or(trimmed);
    let last = tail.rsplit(['/', ':']).next().unwrap_or("");
    let cleaned: String = last
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') { c } else { '-' })
        .collect();
    let base = if cleaned.is_empty() { "repo" } else { &cleaned };
    let digest = sha256_hex(url.as_bytes());
    format!("{base}-{}", &digest[..10])
}

pub fn mirrors(cfg: &MirrorConfig) -> BTreeMap<String, PathBuf> {
    let mut out = BTreeMap::new();
    let Ok(rd) = fs::read_dir(&cfg.root) else { return out };
    for entry in rd.flatten() {
        let Ok(name) = entry.file_name().into_string() else { continue };
        let path = entry.path();
        if let Some(stem) = name.strip_suffix(SUFFIX) {
            if !name.contains(".tmp-") && path.is_dir() {
                out.insert(stem.to_string(), path);
            }
        }
    }
    out
}

const GIT_ENV_DROP: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_NAMESPACE",
];

const MIRROR_GIT_MAX_BYTES: usize = 32 << 20;
const MIRROR_LOCAL_GIT_TIMEOUT: Duration = Duration::from_secs(60);
const MIRROR_NETWORK_GIT_TIMEOUT: Duration = Duration::from_secs(900);
const MISSING_REFS_TIMEOUT: Duration = Duration::from_secs(30);

#[cfg(test)]
thread_local! {
    static TEST_GIT_BIN: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
    static TEST_GIT_MAX_BYTES: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

fn git_program() -> std::ffi::OsString {
    #[cfg(test)]
    if let Some(p) = TEST_GIT_BIN.with(|c| c.borrow().clone()) {
        return p.into_os_string();
    }
    std::ffi::OsString::from("git")
}

fn git_max_bytes() -> usize {
    #[cfg(test)]
    if let Some(n) = TEST_GIT_MAX_BYTES.with(std::cell::Cell::get) {
        return n;
    }
    MIRROR_GIT_MAX_BYTES
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum GitCmdError {
    Spawn(String),
    TimedOut(u64),
    Overflow { stream: &'static str, max_bytes: usize },
}

impl std::fmt::Display for GitCmdError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Spawn(e) => write!(f, "git failed: {e}"),
            Self::TimedOut(secs) => write!(f, "git timed out after {secs}s"),
            Self::Overflow { stream, max_bytes } => {
                write!(f, "git {stream} exceeded {max_bytes}-byte cap (truncated)")
            }
        }
    }
}

fn git_cmd_io(
    args: &[String],
    git_dir: Option<&Path>,
    cwd: Option<&Path>,
    stdin: Option<&[u8]>,
    timeout: Duration,
    network: bool,
) -> Result<(i32, String, String), GitCmdError> {
    let mut cmd = Command::new(git_program());
    if let Some(gd) = git_dir {
        cmd.arg(format!("--git-dir={}", gd.display()));
    }
    cmd.args(args);
    if let Some(d) = cwd {
        cmd.current_dir(d);
    }
    if network {
        cmd.env_remove("GIT_HTTP_LOW_SPEED_LIMIT");
        cmd.env_remove("GIT_HTTP_LOW_SPEED_TIME");
    } else {
        cmd.env("GIT_CONFIG_GLOBAL", "/dev/null");
    }
    cmd.env("GIT_TERMINAL_PROMPT", "0");
    for name in GIT_ENV_DROP {
        cmd.env_remove(name);
    }
    let max_bytes = git_max_bytes();
    let read_cap = max_bytes.saturating_add(1);
    let out = fleetd_infra::child::capped(&mut cmd, stdin, timeout, read_cap)
        .map_err(|e| GitCmdError::Spawn(e.to_string()))?;
    if !out.finished() {
        return Err(GitCmdError::TimedOut(timeout.as_secs()));
    }
    if out.out.len() > max_bytes {
        return Err(GitCmdError::Overflow { stream: "stdout", max_bytes });
    }
    if out.err.len() > max_bytes {
        return Err(GitCmdError::Overflow { stream: "stderr", max_bytes });
    }
    Ok((out.code().unwrap_or(1), out.out_text(), out.err_text()))
}

fn git_cmd_capped(
    args: &[String],
    git_dir: Option<&Path>,
    cwd: Option<&Path>,
    timeout: Duration,
    _max_bytes: usize,
) -> Result<(i32, String, String), GitCmdError> {
    git_cmd_io(args, git_dir, cwd, None, timeout, false)
}

fn git_cmd(
    args: &[String],
    git_dir: Option<&Path>,
    cwd: Option<&Path>,
    timeout: Duration,
) -> Result<(i32, String, String), String> {
    git_cmd_io(args, git_dir, cwd, None, timeout, false).map_err(|e| e.to_string())
}

pub fn read_record(path: &Path) -> Map<String, Value> {
    read_regular(&path.join(RECORD))
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

fn looks_like_url(target: &str) -> bool {
    for pfx in ["http://", "https://", "ssh://", "git://", "file://"] {
        if target.starts_with(pfx) {
            return true;
        }
    }
    if let Some((left, _)) = target.split_once(':') {
        if let Some((u, h)) = left.split_once('@') {
            return !u.is_empty()
                && !h.is_empty()
                && !u.chars().any(|c| c == '/' || c.is_whitespace())
                && !h.chars().any(|c| c == '/' || c.is_whitespace());
        }
    }
    false
}

pub fn resolve(cfg: &MirrorConfig, target: Option<&str>, cwd: Option<&Path>) -> Result<ResolvedMirror, String> {
    if let Some(t) = target.filter(|s| looks_like_url(s)) {
        let name = mirror_name(t);
        return Ok(ResolvedMirror {
            path: cfg.root.join(format!("{name}{SUFFIX}")),
            name,
            url: t.to_string(),
            repo: None,
            ensure: format!("fab mirror ensure --repo {}", fleetd_infra::shell::quote(t)),
        });
    }
    let dir_target = match target {
        None => Some(cwd.map(Path::to_path_buf).unwrap_or_else(|| std::env::current_dir().unwrap_or_default())),
        Some(t) if Path::new(t).is_dir() => Some(PathBuf::from(t)),
        Some(_) => None,
    };
    if let Some(dir) = dir_target {
        let (rc, stdout, _) = git_cmd(&["rev-parse".into(), "--show-toplevel".into()], None, Some(&dir), MIRROR_LOCAL_GIT_TIMEOUT)?;
        if rc != 0 {
            if let Some(t) = target {
                let (_, bare_out, _) = git_cmd(&["rev-parse".into(), "--is-bare-repository".into()], None, Some(&dir), MIRROR_LOCAL_GIT_TIMEOUT)?;
                if bare_out.trim() == "true" {
                    let abs = std::path::absolute(&dir).unwrap_or_else(|_| dir.clone());
                    let url = read_record(&abs)
                        .get("url")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .unwrap_or_else(|| abs.to_string_lossy().into_owned());
                    let name = mirror_name(&url);
                    return Ok(ResolvedMirror {
                        path: cfg.root.join(format!("{name}{SUFFIX}")),
                        name,
                        url,
                        repo: None,
                        ensure: format!("fab mirror ensure --repo {}", fleetd_infra::shell::quote(t)),
                    });
                }
                return Err(format!("{t} is not a git checkout"));
            }
            return Err("not inside a git checkout; name one: --repo PATH, or a mirror `fab mirror status` lists".into());
        }
        let repo = PathBuf::from(stdout.trim());
        let (rc2, url_out, _) = git_cmd(&["remote".into(), "get-url".into(), "origin".into()], None, Some(&repo), MIRROR_LOCAL_GIT_TIMEOUT)?;
        let url = url_out.trim().to_string();
        if rc2 != 0 || url.is_empty() {
            return Err(format!("{} has no origin remote; a store mirror refreshes from origin", repo.display()));
        }
        let name = mirror_name(&url);
        return Ok(ResolvedMirror {
            path: cfg.root.join(format!("{name}{SUFFIX}")),
            name,
            url,
            ensure: format!("fab mirror ensure --repo {}", fleetd_infra::shell::quote(&repo.to_string_lossy())),
            repo: Some(repo),
        });
    }
    let t = target.unwrap_or("");
    let have = mirrors(cfg);
    let exact: Vec<&String> = have.keys().filter(|n| n.as_str() == t).collect();
    let hits: Vec<&String> = if !exact.is_empty() {
        exact
    } else {
        have.keys().filter(|n| n.starts_with(t)).collect()
    };
    if hits.len() != 1 {
        let listed: Vec<&str> = if !hits.is_empty() {
            hits.iter().map(|s| s.as_str()).collect()
        } else {
            have.keys().map(String::as_str).collect()
        };
        return Err(format!(
            "{t} is neither a checkout nor {} mirror under {} ({})",
            if hits.is_empty() { "one" } else { "a unique" },
            cfg.root.display(),
            if listed.is_empty() { "none yet".into() } else { listed.join(", ") }
        ));
    }
    let name = hits[0].clone();
    let path = have.get(&name).cloned().unwrap_or_default();
    let url = read_record(&path).get("url").and_then(Value::as_str).unwrap_or("").to_string();
    Ok(ResolvedMirror {
        ensure: format!("fab mirror ensure --repo {}", fleetd_infra::shell::quote(&name)),
        name,
        path,
        url,
        repo: None,
    })
}

fn dir_blocks_bytes(path: &Path) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        for entry in rd.flatten() {
            let p = entry.path();
            if let Ok(meta) = fs::symlink_metadata(&p) {
                if meta.is_dir() {
                    stack.push(p);
                } else {
                    total = total.saturating_add(meta.blocks().saturating_mul(512));
                }
            }
        }
    }
    total
}

fn human_bytes(bytes: u64) -> String {
    let mut n = bytes as f64;
    for unit in ["B", "KiB", "MiB", "GiB"] {
        if n < 1024.0 || unit == "GiB" {
            return if unit == "B" { format!("{bytes} B") } else { format!("{n:.1} {unit}") };
        }
        n /= 1024.0;
    }
    format!("{bytes} B")
}

fn parse_complete_ref_map(stdout: &str) -> Result<BTreeMap<String, String>, String> {
    let mut out = BTreeMap::new();
    if stdout.is_empty() {
        return Ok(out);
    }
    let Some(body) = stdout.strip_suffix('\n') else {
        return Err("incomplete ref output (missing trailing newline)".into());
    };
    for line in body.split('\n') {
        let Some((oid, r)) = line.split_once(' ') else {
            return Err(format!("malformed ref record: {line:?}"));
        };
        if oid.is_empty() || r.is_empty() {
            return Err(format!("malformed ref record: {line:?}"));
        }
        out.insert(r.to_string(), oid.to_string());
    }
    Ok(out)
}

pub fn refs_of(path: &Path) -> Result<BTreeMap<String, String>, String> {
    let (rc, stdout, stderr) = git_cmd_capped(
        &[
            "for-each-ref".into(),
            "--format=%(objectname) %(refname)".into(),
            "refs/heads/".into(),
            "refs/tags/".into(),
        ],
        Some(path),
        None,
        MIRROR_LOCAL_GIT_TIMEOUT,
        MIRROR_GIT_MAX_BYTES,
    )
    .map_err(|e| format!("refs_of {}: {e}", path.display()))?;
    if rc != 0 {
        let detail = stderr.trim();
        return Err(if detail.is_empty() {
            format!("refs_of {}: git for-each-ref exited {rc}", path.display())
        } else {
            format!("refs_of {}: git for-each-ref exited {rc}: {detail}", path.display())
        });
    }
    parse_complete_ref_map(&stdout).map_err(|e| format!("refs_of {}: {e}", path.display()))
}

pub fn describe(name: &str, path: &Path, now: Option<f64>) -> Value {
    let rec = read_record(path);
    let at_raw = rec.get("refreshed").cloned();
    let at = rec.get("refreshed").and_then(Value::as_f64);
    let age_s = at.map(|t| (now.unwrap_or_else(fleetd_infra::time::now_epoch) - t) as i64);
    let mut row = json!({
        "name": name,
        "path": path.to_string_lossy(),
        "origin": rec.get("url").and_then(Value::as_str).unwrap_or(""),
        "size_bytes": dir_blocks_bytes(path),
        "refreshed": at_raw,
        "age_s": age_s,
    });
    match refs_of(path) {
        Ok(refs) => {
            row["refs"] = json!(refs.len());
        }
        Err(why) => {
            row["refs"] = Value::Null;
            row["refs_status"] = json!("UNKNOWN");
            row["refs_error"] = json!(why);
        }
    }
    row
}

pub fn probe_rows(cfg: &MirrorConfig) -> Vec<Map<String, Value>> {
    let Ok(bytes) = read_regular(&cfg.probe_ledger) else { return Vec::new() };
    let Ok(raw) = String::from_utf8(bytes) else { return Vec::new() };
    raw.lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok().and_then(|v| v.as_object().cloned()))
        .collect()
}

pub fn probe_summary(cfg: &MirrorConfig, rows: &[Map<String, Value>]) -> Value {
    let mut walls: Vec<f64> = rows.iter().filter_map(|r| r.get("ms").and_then(Value::as_f64)).collect();
    walls.sort_by(f64::total_cmp);
    let median = if walls.is_empty() {
        None
    } else if walls.len() % 2 == 1 {
        Some(walls[walls.len() / 2])
    } else {
        Some((walls[walls.len() / 2 - 1] + walls[walls.len() / 2]) / 2.0)
    };
    let mut verbs: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    let mut failed = 0u64;
    for r in rows {
        let v = r.get("verb").and_then(Value::as_str).unwrap_or("None").to_string();
        let bad = r.get("outcome").and_then(Value::as_str) != Some("ok");
        if bad { failed += 1; }
        let entry = verbs.entry(v).or_insert((0, 0));
        entry.0 += 1;
        if bad { entry.1 += 1; }
    }
    let verb_doc: Map<String, Value> = verbs.into_iter().map(|(k, (c, f))| (k, json!({"calls": c, "failed": f}))).collect();
    json!({
        "ledger": cfg.probe_ledger.to_string_lossy(),
        "calls": rows.len(),
        "failed": failed,
        "median_ms": median,
        "verbs": verb_doc,
    })
}

pub fn status(cfg: &MirrorConfig, target: Option<&str>, probe: bool, as_json: bool, now: Option<f64>, cwd: Option<&Path>) -> (i32, Vec<String>) {
    let found = if let Some(t) = target {
        let where_m = match resolve(cfg, Some(t), cwd) {
            Ok(w) => w,
            Err(why) => return (1, vec![format!("fab mirror: {why}")]),
        };
        if !where_m.path.is_dir() {
            return (1, vec![format!("fab mirror: no mirror at {}; create it: {}", where_m.path.display(), where_m.ensure)]);
        }
        BTreeMap::from([(where_m.name, where_m.path)])
    } else {
        mirrors(cfg)
    };
    let rows: Vec<Value> = found.iter().map(|(n, p)| describe(n, p, now)).collect();
    let mut doc = json!({"root": cfg.root.to_string_lossy(), "mirrors": rows});
    if probe {
        doc["probe"] = probe_summary(cfg, &probe_rows(cfg));
    }
    if as_json {
        let mut buf = Vec::new();
        let mut ser = serde_json::Serializer::with_formatter(
            &mut buf,
            serde_json::ser::PrettyFormatter::with_indent(b" "),
        );
        return match doc.serialize(&mut ser) {
            Ok(()) => (0, vec![String::from_utf8_lossy(&buf).into_owned()]),
            Err(_) => (0, vec!["{}".into()]),
        };
    }
    let plural = if rows.len() == 1 { "" } else { "s" };
    let mut lines = vec![format!("fab mirror: root {} (fab.store.root), {} mirror{plural}", cfg.root.display(), rows.len())];
    for r in &rows {
        let age = r.get("age_s").and_then(Value::as_i64).map(|a| format!("{a}s ago")).unwrap_or_else(|| "never".into());
        let origin = r.get("origin").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("?");
        let refs = r
            .get("refs")
            .and_then(Value::as_u64)
            .map(|n| n.to_string())
            .unwrap_or_else(|| "UNKNOWN".into());
        lines.push(format!(
            "  {}  {}  size {}  refreshed {age}  refs {refs}  origin {origin}",
            r["name"].as_str().unwrap_or(""),
            r["path"].as_str().unwrap_or(""),
            human_bytes(r["size_bytes"].as_u64().unwrap_or(0)),
        ));
    }
    if probe {
        let p = &doc["probe"];
        let calls = p["calls"].as_u64().unwrap_or(0);
        let med = p["median_ms"].as_f64().map(|m| format!("{m:.0} ms")).unwrap_or_else(|| "-".into());
        lines.push(format!(
            "fab mirror probe: {calls} fab src call{}, {} failed, median {med} (ledger {})",
            if calls == 1 { "" } else { "s" },
            p["failed"].as_u64().unwrap_or(0),
            p["ledger"].as_str().unwrap_or(""),
        ));
        if let Some(vs) = p["verbs"].as_object() {
            for (verb, v) in vs {
                lines.push(format!("  {verb}  {} calls, {} failed", v["calls"].as_u64().unwrap_or(0), v["failed"].as_u64().unwrap_or(0)));
            }
        }
    }
    (0, lines)
}

pub fn timer_units(cfg: &MirrorConfig) -> (PathBuf, String, PathBuf, String) {
    let service = format!(
        "[Unit]\nDescription=fab mirror refresh: every mirror on this host from its origin\n\n[Service]\nType=oneshot\nExecStart={} mirror ensure --all\nNice=15\nSlice={}\nCPUQuota={}%\nMemoryMax={}G\nMemorySwapMax=0\n",
        cfg.fab_bin, cfg.service_slice, cfg.cpu_quota_percent, cfg.memory_max_gb
    );
    let timer = format!(
        "[Unit]\nDescription=fab mirror refresh cadence (fab.store.refresh_s)\n\n[Timer]\nOnBootSec={}s\nOnUnitActiveSec={}s\n\n[Install]\nWantedBy=timers.target\n",
        cfg.refresh_s, cfg.refresh_s
    );
    (
        cfg.systemd_user_dir.join("fab-mirror-refresh.service"),
        service,
        cfg.systemd_user_dir.join("fab-mirror-refresh.timer"),
        timer,
    )
}

// ── fab src parser ──────────────────────────────────────────────────────────

const DIFF_FLAGS: &[&str] = &[
    r"--(stat|numstat|shortstat|name-only|name-status|summary|raw|patch|no-patch|patch-with-stat|patch-with-raw|no-color|minimal|patience|histogram|no-renames|full-index|binary|ignore-all-space|ignore-space-change|ignore-blank-lines|function-context|no-ext-diff|no-textconv|no-abbrev|compact-summary|no-prefix|find-renames|find-copies)",
    r"--(stat|abbrev|find-renames|find-copies|diff-filter|unified|color|word-diff|relative|dirstat|src-prefix|dst-prefix|inter-hunk-context|diff-algorithm)=\S*",
    r"-[pswbWR]",
    r"-U[0-9]+",
    r"-[CM][0-9]*%?",
];

const COMMIT_FLAGS: &[&str] = &[
    r"--(oneline|abbrev-commit|no-abbrev-commit|no-decorate|parents|first-parent|no-merges|merges|reverse|topo-order|date-order|graph|follow|full-diff|left-right|cherry-pick|boundary|all-match|regexp-ignore-case|invert-grep|children|show-signature)",
    r"--(format|pretty|date|max-count|skip|since|until|after|before|author|committer|grep|min-parents|max-parents)=.*",
    r"-n[0-9]+",
    r"-[0-9]+",
    r"-[SG].+",
    r"-i",
];

const BLAME_FLAGS: &[&str] = &[
    r"-[wsetlnfpcb]+",
    r"-[CM][0-9]*",
    r"-L.+",
    r"--(porcelain|line-porcelain|root|show-stats|show-name|show-number|show-email|incremental|minimal|abbrev=[0-9]+)",
];

const LS_FLAGS: &[&str] = &[
    r"-[rtdlz]+",
    r"--(long|name-only|name-status|full-name|full-tree|object-only|abbrev(=[0-9]+)?|format=.*)",
];

fn regex_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if ".+*?()|[]{}^$\\".contains(c) { out.push('\\'); }
        out.push(c);
    }
    out
}

fn rev_pattern(branches: &[String]) -> String {
    let names: Vec<String> = branches.iter().map(|b| regex_escape(b)).collect();
    let prefix = if names.is_empty() { String::new() } else { format!("{}|", names.join("|")) };
    format!(r"(?:{prefix}lane/[A-Za-z0-9._][A-Za-z0-9._/-]*|[0-9a-fA-F]{{4,64}})(?:[~^][0-9]*)*")
}

fn fullmatch(pat: &str, text: &str) -> bool {
    py_regex(&format!(r"\A(?:{pat})\z")).is_ok_and(|re| re.is_match(text))
}

pub fn parse_src(verb: &str, args: &[String], read_branches: &[String]) -> Result<(Vec<String>, Vec<String>), String> {
    let (head, flag_pats, takes, shape): (&[&str], Vec<&str>, &[&str], &str) = match verb {
        "diff" => (&["diff"], DIFF_FLAGS.to_vec(), &[], "revs"),
        "show" => (&["show"], [DIFF_FLAGS, COMMIT_FLAGS].concat(), &[], "revs"),
        "log" => (&["log"], [DIFF_FLAGS, COMMIT_FLAGS].concat(), &["-n"], "revs"),
        "blame" => (&["blame"], BLAME_FLAGS.to_vec(), &["-L"], "one"),
        "cat" => (&["cat-file", "-p"], Vec::new(), &[], "object"),
        "ls" => (&["ls-tree"], LS_FLAGS.to_vec(), &[], "one"),
        _ => return Err(format!("unknown verb '{verb}' (diff|show|log|blame|cat|ls)")),
    };
    let rev = rev_pattern(read_branches);
    let (mut flags, mut positional, mut paths) = (Vec::new(), Vec::new(), Vec::new());
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a.contains('\n') || a.contains('\0') {
            return Err("an argument carries a newline or NUL".into());
        }
        if a == "--" {
            paths.extend(it.cloned());
            break;
        }
        if takes.contains(&a.as_str()) {
            let Some(val) = it.next().filter(|v| !v.contains('\n')) else {
                return Err(format!("{a} takes a value"));
            };
            if a == "-n" && (val.is_empty() || !val.bytes().all(|b| b.is_ascii_digit())) {
                return Err("-n takes a whole number".into());
            }
            flags.push(a.clone());
            flags.push(val.clone());
        } else if a.starts_with('-') {
            if !flag_pats.iter().any(|p| fullmatch(p, a)) {
                return Err(format!("{verb} does not take {a} here (a read-only flag subset; see fab src --help)"));
            }
            flags.push(a.clone());
        } else {
            positional.push(a.clone());
        }
    }
    if paths.iter().any(|p| p.is_empty()) {
        return Err("an empty path after --".into());
    }
    let mut out: Vec<String> = head.iter().map(|s| (*s).to_string()).collect();
    if shape == "object" {
        if positional.len() == 2 && paths.is_empty() {
            let pair = format!("{}:{}", positional[0], positional[1]);
            positional = vec![pair];
        }
        if positional.len() != 1 || !paths.is_empty() {
            return Err("cat takes one REV:PATH (or REV PATH)".into());
        }
        if !fullmatch(&format!(r"{rev}:.*"), &positional[0]) {
            return Err(format!("'{}' is not REV:PATH with REV main, lane/<name> or a sha", positional[0]));
        }
        out.extend(positional.iter().cloned());
        return Ok((out, positional));
    }
    if shape == "one" {
        let Some((r, extra)) = positional.split_first() else {
            return Err(format!("{verb} needs a ref (main, lane/<name> or a sha)"));
        };
        if !fullmatch(&rev, r) {
            return Err(format!("'{r}' is not a ref fab src reads (main, lane/<name>, a sha, each with ~N/^N)"));
        }
        let mut all_paths: Vec<String> = extra.to_vec();
        all_paths.extend(paths);
        if verb == "blame" && all_paths.len() != 1 {
            return Err("blame takes one ref and one path".into());
        }
        out.extend(flags);
        out.push(r.clone());
        if !all_paths.is_empty() {
            out.push("--".into());
            out.extend(all_paths);
        }
        return Ok((out, vec![r.clone()]));
    }
    if positional.is_empty() {
        return Err(format!("{verb} needs a ref (main, lane/<name> or a sha)"));
    }
    let range_re = py_regex(&format!(r"\A({rev})(\.\.\.?)({rev})\z")).ok();
    let mut verify = Vec::new();
    for p in &positional {
        if let Some(caps) = range_re.as_ref().and_then(|re| re.captures(p)) {
            if let (Some(a), Some(b)) = (caps.get(1), caps.get(3)) {
                verify.push(a.as_str().to_string());
                verify.push(b.as_str().to_string());
                continue;
            }
        }
        if fullmatch(&rev, p) || (verb == "show" && fullmatch(&format!(r"{rev}:.*"), p)) {
            verify.push(p.clone());
        } else {
            return Err(format!("'{p}' is not a ref fab src reads (main, lane/<name>, a sha, A..B or A...B)"));
        }
    }
    if verb == "diff" && !(positional.len() == 2 || (positional.len() == 1 && positional[0].contains(".."))) {
        return Err("diff takes two refs or one A..B / A...B range".into());
    }
    out.extend(flags);
    out.extend(positional);
    if !paths.is_empty() {
        out.push("--".into());
        out.extend(paths);
    }
    Ok((out, verify))
}

fn is_resolved_batch_check_line(line: &str) -> bool {
    let mut parts = line.split_ascii_whitespace();
    matches!(
        (parts.next(), parts.next(), parts.next(), parts.next()),
        (Some(oid), Some(kind), Some(size), None)
            if !oid.is_empty()
                && matches!(kind, "commit" | "tree" | "blob" | "tag")
                && !size.is_empty()
                && size.bytes().all(|b| b.is_ascii_digit())
    )
}

fn missing_refs(path: &Path, names: &[String]) -> Vec<String> {
    if names.is_empty() { return Vec::new(); }
    let mut cmd = Command::new(git_program());
    cmd.arg(format!("--git-dir={}", path.display()))
        .args(["cat-file", "--batch-check"])
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0");
    for name in GIT_ENV_DROP {
        cmd.env_remove(name);
    }
    let mut input = String::new();
    for n in names {
        input.push_str(n);
        input.push('\n');
    }
    let max_bytes = git_max_bytes();
    let read_cap = max_bytes.saturating_add(1);
    let Ok(out) = fleetd_infra::child::capped(
        &mut cmd,
        Some(input.as_bytes()),
        MISSING_REFS_TIMEOUT,
        read_cap,
    ) else {
        return names.to_vec();
    };
    if !out.ok() || out.out.len() > max_bytes || out.err.len() > max_bytes {
        return names.to_vec();
    }
    let Ok(stdout) = std::str::from_utf8(&out.out) else {
        return names.to_vec();
    };
    let Some(body) = stdout.strip_suffix('\n') else {
        return names.to_vec();
    };
    let lines: Vec<&str> = body.split('\n').collect();
    if lines.len() != names.len() {
        return names.to_vec();
    }
    names
        .iter()
        .zip(lines)
        .filter(|(_, line)| {
            line.ends_with(" missing")
                || line.ends_with(" ambiguous")
                || !is_resolved_batch_check_line(line)
        })
        .map(|(n, _)| n.clone())
        .collect()
}

fn dump_sorted_row(row: &Value) -> String {
    fleetd_infra::pyjson::dumps_value(row, None, true)
}

// writes: fleet's own
fn append_probe(cfg: &MirrorConfig, row: &Value) {
    if let Some(p) = cfg.probe_ledger.parent() {
        let _ = fs::create_dir_all(p);
    }
    // fail-open-allow: append-only fab src probe measurement ledger
    if let Ok(mut fh) = OpenOptions::new().create(true).append(true).open(&cfg.probe_ledger) {
        let mut line = dump_sorted_row(row);
        line.push('\n');
        let _ = fh.write_all(line.as_bytes());
    }
}

pub struct SrcResult {
    pub rc: i32,
    pub verb: String,
    pub mirror: Option<String>,
    pub stdout: String,
    pub stderr: String,
}

impl SrcResult {
    fn fail(rc: i32, verb: String, mirror: Option<String>, stderr: String) -> Self {
        Self { rc, verb, mirror, stdout: String::new(), stderr }
    }
}

fn run_src(cfg: &MirrorConfig, argv: &[String], now: Option<f64>, cwd: Option<&Path>) -> SrcResult {
    let mut rest = argv;
    let mut target: Option<&str> = None;
    if rest.first().map(String::as_str) == Some("--repo") {
        if rest.len() < 2 {
            return SrcResult::fail(2, String::new(), None, format!("fab src: --repo takes a path or a mirror name ({SRC_USAGE})"));
        }
        target = Some(&rest[1]);
        rest = &rest[2..];
    }
    let Some((verb, args)) = rest.split_first() else {
        return SrcResult::fail(2, String::new(), None, format!("usage: {SRC_USAGE}"));
    };
    let (git_args, verify) = match parse_src(verb, args, &cfg.read_branches) {
        Ok(x) => x,
        Err(why) => return SrcResult::fail(2, verb.clone(), None, format!("fab src: {why}")),
    };
    let where_m = match resolve(cfg, target, cwd) {
        Ok(w) => w,
        Err(why) => return SrcResult::fail(1, verb.clone(), None, format!("fab src: {why}")),
    };
    if !where_m.path.is_dir() {
        let label = if where_m.url.is_empty() { where_m.name.clone() } else { where_m.url.clone() };
        return SrcResult::fail(1, verb.clone(), Some(where_m.name), format!("fab src: no store mirror for {label} at {}; create it: {}", where_m.path.display(), where_m.ensure));
    }
    let at = read_record(&where_m.path).get("refreshed").and_then(Value::as_f64);
    let ts = now.unwrap_or_else(fleetd_infra::time::now_epoch);
    let age = at.map(|t| ts - t);
    if age.is_none_or(|a| a > cfg.stale_s as f64) {
        let age_s = age.map(|a| format!("{}s ago", a as i64)).unwrap_or_else(|| "never".into());
        return SrcResult::fail(1, verb.clone(), Some(where_m.name), format!("fab src: the store mirror {} is stale (last refreshed {age_s}, fab.store.stale_s {}s); refresh it: {}", where_m.path.display(), cfg.stale_s, where_m.ensure));
    }
    let check_names: Vec<String> = verify.iter().map(|v| if v.contains(':') { v.clone() } else { format!("{v}^{{commit}}") }).collect();
    let lost = missing_refs(&where_m.path, &check_names);
    if !lost.is_empty() {
        return SrcResult::fail(1, verb.clone(), Some(where_m.name), format!("fab src: {} does not resolve in the store mirror {} (refreshed {}s ago); if it was pushed since, refresh: {}", lost.join(", "), where_m.path.display(), age.unwrap_or(0.0) as i64, where_m.ensure));
    }
    let mut full = vec!["--no-pager".into()];
    full.extend(git_args);
    let timeout = Duration::from_secs(cfg.git_timeout_s.max(1));
    match git_cmd(&full, Some(&where_m.path), None, timeout) {
        Ok((rc, stdout, stderr)) => SrcResult { rc, verb: verb.clone(), mirror: Some(where_m.name), stdout, stderr },
        Err(e) => SrcResult::fail(1, verb.clone(), Some(where_m.name), e),
    }
}

pub fn cmd_src(cfg: &MirrorConfig, argv: &[String], seat: &str, now: Option<f64>, cwd: Option<&Path>) -> SrcResult {
    let t0 = Instant::now();
    let res = run_src(cfg, argv, now, cwd);
    let ms = ((t0.elapsed().as_secs_f64() * 1000.0) * 10.0).round() / 10.0;
    append_probe(
        cfg,
        &json!({
            "mirror": res.mirror,
            "ms": ms,
            "outcome": if res.rc == 0 { "ok" } else { "failed" },
            "rc": res.rc,
            "seat": seat,
            "ts": now.unwrap_or_else(fleetd_infra::time::now_epoch),
            "verb": res.verb,
        }),
    );
    res
}

fn take_flag(argv: &[String], flag: &str) -> Result<(Option<String>, Vec<String>), String> {
    let Some(i) = argv.iter().position(|a| a == flag) else {
        return Ok((None, argv.to_vec()));
    };
    let Some(val) = argv.get(i + 1).filter(|v| !v.starts_with('-')) else {
        return Err(format!("{flag} takes a value"));
    };
    let mut rest = Vec::with_capacity(argv.len() - 2);
    rest.extend_from_slice(&argv[..i]);
    rest.extend_from_slice(&argv[i + 2..]);
    Ok((Some(val.clone()), rest))
}

pub fn mirror_holds(local: &BTreeMap<String, String>, remote: &BTreeMap<String, String>) -> bool {
    remote.iter().all(|(r, sha)| local.get(r).map(String::as_str) == Some(sha.as_str()))
}

pub fn mirror_head_is(path: &Path, head: &str) -> bool {
    match read_regular(&path.join("HEAD")) {
        Ok(raw) => std::str::from_utf8(&raw).is_ok_and(|s| s.trim() == format!("ref: {head}")),
        Err(_) => false,
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RefreshStats { pub fetched: bool, pub config_writes: usize, pub head_written: bool }

fn parse_ls_remote_refs(lout: &str) -> Option<(BTreeMap<String, String>, String)> {
    if !lout.is_empty() && !lout.ends_with('\n') {
        return None;
    }
    let mut remote = BTreeMap::new();
    let mut head = String::new();
    if let Some(body) = lout.strip_suffix('\n') {
        for line in body.split('\n') {
            let (left, r) = line.split_once('\t')?;
            if let Some(target) = left.strip_prefix("ref: ") {
                if r == "HEAD" && target.starts_with("refs/heads/") {
                    head = target.to_owned();
                }
            } else if (r.starts_with("refs/heads/") || r.starts_with("refs/tags/")) && !r.ends_with("^{}") {
                remote.insert(r.to_owned(), left.to_owned());
            }
        }
    }
    Some((remote, head))
}

const MIRROR_LOCK_WAIT: Duration = Duration::from_secs(30);
const MIRROR_LOCK_POLL: Duration = Duration::from_millis(10);

struct RefreshOutcome { stats: RefreshStats, refs: usize, origin: usize, pruned: usize }
struct RefreshError { why: String, unreachable: bool }
struct NetBudget { key: &'static str, timeout: Duration, config: Vec<String> }

impl NetBudget {
    fn default_refresh() -> Self {
        Self { key: "fab.store.refresh_timeout_s", timeout: MIRROR_NETWORK_GIT_TIMEOUT, config: Vec::new() }
    }

    fn for_ensure(cfg: &MirrorConfig, made: bool) -> Self {
        let (key, secs) = if made { ("fab.store.git_timeout_s", cfg.git_timeout_s) } else { ("fab.store.refresh_timeout_s", cfg.refresh_timeout_s) };
        Self {
            key,
            timeout: fleetd_infra::time::safe_duration_secs(secs.max(1) as f64),
            config: vec!["-c".into(), format!("http.lowSpeedLimit={}", cfg.low_speed_limit_bytes), "-c".into(), format!("http.lowSpeedTime={}", cfg.low_speed_time_s)],
        }
    }

    fn net(&self, path: &Path, args: &[&str]) -> Result<(i32, String, String), GitCmdError> {
        let mut full = self.config.clone();
        full.extend(args.iter().map(|s| (*s).to_string()));
        git_cmd_io(&full, Some(path), None, None, self.timeout, true)
    }

    fn net_err(&self, op: &str, err: GitCmdError) -> RefreshError {
        let detail = match err {
            GitCmdError::TimedOut(s) => format!("timed out after {s}s ({})", self.key),
            other => other.to_string(),
        };
        RefreshError { why: format!("{op} failed: {detail}"), unreachable: true }
    }
}

// writes: fleet's own
fn write_record(path: &Path, rec: &Map<String, Value>) -> Result<(), String> {
    let mut text = fleetd_infra::pyjson::dumps_value(&Value::Object(rec.clone()), Some(1), true);
    text.push('\n');
    replace_atomic(&path.join(RECORD), text.as_bytes(), ReplaceOptions { mode: 0o644 })
        .map_err(|e| format!("writing {}: {e}", path.join(RECORD).display()))
}

fn is_valid_ref_prefix(prefix: &str) -> bool {
    let Some(body) = prefix.strip_prefix("refs/").and_then(|s| s.strip_suffix('/')) else { return false };
    !body.is_empty() && body.split('/').all(|seg| !seg.is_empty() && seg.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')))
}

fn mirror_hook_text(shown: &Path, prefix: &str) -> String {
    let short = prefix.strip_prefix("refs/heads/").unwrap_or(prefix);
    let why = format!("this mirror accepts pushes only to {prefix}<name>, because every other ref is refreshed from origin by fab mirror ensure and is what every reader on this host reads. Next: git push {} HEAD:{short}<name>", shown.display());
    format!(
        "#!/bin/sh\n# fab mirror pre-receive (task/7137). This mirror is shared by every reader on\n# the host: a push may write only {prefix}<name>. main and every other ref\n# move only when `fab mirror ensure` refreshes them from origin.\nrc=0\nwhile read -r old new ref; do\n  case \"$ref\" in\n    {prefix}?*) ;;\n    *) echo \"fab mirror: refused $ref:\" {} >&2; rc=1 ;;\n  esac\ndone\nexit $rc\n",
        fleetd_infra::shell::quote(&why)
    )
}

// writes: fleet's own
fn configure_mirror(path: &Path, url: &str, shown: &Path, hook_prefix: Option<&str>) -> Result<usize, String> {
    let mut have = BTreeMap::new();
    match git_cmd_capped(&["config".into(), "--local".into(), "--list".into()], Some(path), None, MIRROR_LOCAL_GIT_TIMEOUT, MIRROR_GIT_MAX_BYTES) {
        Ok((0, out, _)) if out.is_empty() || out.ends_with('\n') => {
            for line in out.lines() {
                if let Some((k, v)) = line.split_once('=') { have.insert(k.to_ascii_lowercase(), v.to_owned()); }
            }
        }
        Ok(_) | Err(GitCmdError::Overflow { .. }) => {}
        Err(e) => return Err(e.to_string()),
    }
    let hooks = shown.join("hooks").to_string_lossy().into_owned();
    let mut writes = 0usize;
    for (k, v) in [("gc.pruneExpire", "never"), ("gc.worktreePruneExpire", "never"), ("core.hooksPath", hooks.as_str()), ("remote.origin.url", url)] {
        if have.get(&k.to_ascii_lowercase()).map(String::as_str) == Some(v) { continue; }
        let (crc, _, cerr) = git_cmd(&["config".into(), k.into(), v.into()], Some(path), None, MIRROR_LOCAL_GIT_TIMEOUT)?;
        if crc != 0 { return Err(format!("git config {k} failed: {}", cerr.trim())); }
        writes += 1;
    }
    if let Some(prefix) = hook_prefix {
        let hook = path.join("hooks").join("pre-receive");
        let text = mirror_hook_text(shown, prefix);
        let unchanged = match read_regular(&hook) {
            Ok(was) => was == text.as_bytes(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => false,
            Err(e) => return Err(format!("reading {}: {e}", hook.display())),
        };
        if !unchanged {
            if let Some(parent) = hook.parent() { fs::create_dir_all(parent).map_err(|e| e.to_string())?; }
            replace_atomic(&hook, text.as_bytes(), ReplaceOptions { mode: 0o755 }).map_err(|e| format!("writing {}: {e}", hook.display()))?;
        } else if fs::symlink_metadata(&hook).map_err(|e| e.to_string())?.permissions().mode() & 0o777 != 0o755 {
            fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
        }
    }
    Ok(writes)
}

fn mtime_unix_secs(path: &Path) -> Option<i64> {
    i64::try_from(fs::symlink_metadata(path).ok()?.modified().ok()?.duration_since(UNIX_EPOCH).ok()?.as_secs()).ok()
}

fn ship_times(path: &Path, local: &BTreeMap<String, String>) -> BTreeMap<String, i64> {
    let mut times = BTreeMap::new();
    let mut stack = vec![path.join("refs")];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        for entry in rd.flatten() {
            let full = entry.path();
            let Ok(meta) = fs::symlink_metadata(&full) else { continue };
            if meta.file_type().is_dir() { stack.push(full); continue; }
            if meta.file_type().is_symlink() && full.is_dir() { continue; }
            let Ok(rel) = full.strip_prefix(path) else { continue };
            let r = rel.to_string_lossy();
            if !r.starts_with("refs/heads/") && !r.starts_with("refs/tags/") { continue; }
            if let Some(ts) = meta.modified().ok().and_then(|m| m.duration_since(UNIX_EPOCH).ok()).and_then(|d| i64::try_from(d.as_secs()).ok()) {
                times.insert(r.into_owned(), ts);
            }
        }
    }
    if let Some(packed_ts) = mtime_unix_secs(&path.join("packed-refs")) {
        for r in local.keys() { times.entry(r.clone()).or_insert(packed_ts); }
    }
    times
}

fn aged_refs(cfg: &MirrorConfig, path: &Path, covered: &BTreeMap<String, String>, remote: &BTreeMap<String, String>, local: &BTreeMap<String, String>, now: f64) -> Vec<String> {
    if cfg.ref_max_age_days == 0 { return Vec::new(); }
    let grace_s = cfg.ship_grace_min.saturating_mul(60) as f64;
    let max_age_s = cfg.ref_max_age_days.saturating_mul(86_400) as f64;
    let times = ship_times(path, local);
    local.keys()
        .filter(|r| !remote.contains_key(*r) && !covered.contains_key(*r))
        .filter(|r| times.get(*r).is_some_and(|&s| { let age = now - s as f64; age >= grace_s && age >= max_age_s }))
        .cloned()
        .collect()
}

fn read_origin_head(path: &Path, budget: &NetBudget) -> Result<String, RefreshError> {
    let (hrc, hout, herr) = budget.net(path, &["ls-remote", "--symref", "origin", "HEAD"]).map_err(|e| budget.net_err("ls-remote origin HEAD", e))?;
    if hrc != 0 { return Err(RefreshError { why: format!("ls-remote origin HEAD failed: {}", herr.trim()), unreachable: true }); }
    let (_, head) = parse_ls_remote_refs(&hout).ok_or_else(|| RefreshError { why: "ls-remote origin HEAD returned incomplete ref output".into(), unreachable: true })?;
    Ok(head)
}

fn refresh_core(path: &Path, url: &str, budget: &NetBudget, config_writes: usize, ensure_ctx: Option<(&MirrorConfig, f64, Option<&Path>)>) -> Result<RefreshOutcome, RefreshError> {
    let mut stats = RefreshStats { config_writes, ..RefreshStats::default() };
    let (remote, head, mut need_fetch, remote_complete) = match budget.net(path, &["ls-remote", "--symref", "origin", "HEAD", "refs/heads/*", "refs/tags/*"]) {
        Ok((lrc, lout, lerr)) => {
            if lrc != 0 { return Err(RefreshError { why: format!("ls-remote origin failed: {}", lerr.trim()), unreachable: true }); }
            match parse_ls_remote_refs(&lout) {
                Some((remote, head)) => (remote, head, false, true),
                None => (BTreeMap::new(), read_origin_head(path, budget)?, true, false),
            }
        }
        Err(GitCmdError::Overflow { .. }) => (BTreeMap::new(), read_origin_head(path, budget)?, true, false),
        Err(e) => return Err(budget.net_err("ls-remote origin", e)),
    };
    if !need_fetch {
        need_fetch = match git_cmd_capped(&["show-ref".into()], Some(path), None, MIRROR_LOCAL_GIT_TIMEOUT, MIRROR_GIT_MAX_BYTES) {
            Ok((0, rout, _)) => match parse_complete_ref_map(&rout) { Ok(local) => !mirror_holds(&local, &remote), Err(_) => true },
            Ok((1, rout, rerr)) if rout.is_empty() && rerr.trim().is_empty() => !mirror_holds(&BTreeMap::new(), &remote),
            Ok((rrc, _, rerr)) => return Err(RefreshError { why: format!("show-ref failed (rc {rrc}): {}", rerr.trim()), unreachable: false }),
            Err(GitCmdError::Overflow { .. }) => true,
            Err(e) => return Err(RefreshError { why: e.to_string(), unreachable: false }),
        };
    }
    if need_fetch {
        let (frc, _, ferr) = budget.net(path, &["fetch", "--quiet", "--no-tags", "--no-write-fetch-head", "origin", "+refs/heads/*:refs/heads/*", "+refs/tags/*:refs/tags/*"]).map_err(|e| budget.net_err("fetch origin", e))?;
        if frc != 0 { return Err(RefreshError { why: format!("fetch origin failed: {}", ferr.trim()), unreachable: true }); }
        stats.fetched = true;
    }
    if !head.is_empty() && !mirror_head_is(path, &head) {
        let (hrc, _, herr) = git_cmd(&["symbolic-ref".into(), "HEAD".into(), head], Some(path), None, MIRROR_LOCAL_GIT_TIMEOUT).map_err(|why| RefreshError { why, unreachable: false })?;
        if hrc != 0 { return Err(RefreshError { why: format!("setting origin HEAD failed: {}", herr.trim()), unreachable: false }); }
        stats.head_written = true;
    }
    let Some((cfg, ts, repo)) = ensure_ctx else {
        return Ok(RefreshOutcome { stats, refs: 0, origin: remote.len(), pruned: 0 });
    };
    let mut local = refs_of(path).map_err(|why| RefreshError { why, unreachable: false })?;
    let mut rec = read_record(path);
    let before: BTreeMap<String, String> = rec.get("origin_refs").and_then(Value::as_object)
        .map(|m| m.iter().filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string()))).collect())
        .unwrap_or_default();
    let (gone, aged) = if remote_complete {
        let gone: Vec<String> = before.iter().filter(|(r, sha)| !remote.contains_key(*r) && local.get(*r) == Some(*sha)).map(|(r, _)| r.clone()).collect();
        (gone, aged_refs(cfg, path, &before, &remote, &local, ts))
    } else {
        (Vec::new(), Vec::new())
    };
    if !gone.is_empty() || !aged.is_empty() {
        let batch: String = gone.iter().chain(aged.iter()).filter_map(|r| local.get(r).map(|sha| format!("delete {r} {sha}\n"))).collect();
        let (drc, _, derr) = git_cmd_io(&["update-ref".into(), "--stdin".into()], Some(path), None, Some(batch.as_bytes()), MIRROR_LOCAL_GIT_TIMEOUT, false)
            .map_err(|e| RefreshError { why: format!("pruning refs failed: {e}"), unreachable: false })?;
        if drc != 0 { return Err(RefreshError { why: format!("pruning refs failed: {}", derr.trim()), unreachable: false }); }
        local = refs_of(path).map_err(|why| RefreshError { why, unreachable: false })?;
    }
    if remote_complete {
        let origin_refs: Map<String, Value> = remote.keys().filter_map(|r| local.get(r).map(|sha| (r.clone(), Value::String(sha.clone())))).collect();
        rec.insert("origin_refs".into(), Value::Object(origin_refs));
    }
    rec.insert("url".into(), Value::String(url.to_string()));
    if let Some(rp) = repo { rec.insert("repo".into(), Value::String(rp.to_string_lossy().into_owned())); }
    rec.insert("refreshed".into(), json!(ts));
    rec.insert("pruned".into(), json!(gone.len()));
    rec.insert("aged".into(), json!(aged.len()));
    write_record(path, &rec).map_err(|why| RefreshError { why, unreachable: false })?;
    Ok(RefreshOutcome { stats, refs: local.len(), origin: remote.len(), pruned: gone.len() })
}

pub fn refresh_mirror(path: &Path, url: &str) -> Result<RefreshStats, String> {
    let config_writes = configure_mirror(path, url, path, None)?;
    refresh_core(path, url, &NetBudget::default_refresh(), config_writes, None).map(|out| out.stats).map_err(|e| e.why)
}

// writes: fleet's own
fn ensure_at(cfg: &MirrorConfig, where_m: &ResolvedMirror, now: Option<f64>) -> (i32, Vec<String>, bool) {
    if !is_valid_ref_prefix(&cfg.lane_prefix) {
        return (1, vec![format!("fab mirror: fab.store.lane_prefix {:?} is not a ref prefix like refs/heads/lane/", cfg.lane_prefix)], false);
    }
    if where_m.url.is_empty() {
        return (1, vec![format!("fab mirror: {} records no origin url; recreate it from a checkout: fab mirror ensure --repo PATH", where_m.path.display())], false);
    }
    if let Err(e) = fs::create_dir_all(&cfg.root) { return (1, vec![format!("fab mirror: {e}")], false); }
    let lock_path = cfg.root.join(format!("{}.lock", where_m.name));
    let _guard = match LockGuard::exclusive_until(&lock_path, Instant::now() + MIRROR_LOCK_WAIT, MIRROR_LOCK_POLL) {
        Ok(g) => g,
        Err(e) if e.kind() == io::ErrorKind::TimedOut => return (1, vec![format!("fab mirror: exclusive lock timed out after 30.00s ({}.lock)", where_m.name)], false),
        Err(e) => return (1, vec![format!("fab mirror: {e}")], false),
    };
    let path = &where_m.path;
    let made = !path.is_dir();
    let work = if made {
        let tmp = cfg.root.join(format!("{}{SUFFIX}.tmp-{}", where_m.name, std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        match git_cmd(&["init".into(), "--quiet".into(), "--bare".into(), tmp.to_string_lossy().into_owned()], None, None, MIRROR_LOCAL_GIT_TIMEOUT) {
            Ok((0, _, _)) => {}
            Ok((_, _, err)) => return (1, vec![format!("fab mirror: git init failed: {}", err.trim())], false),
            Err(e) => return (1, vec![format!("fab mirror: git init failed: {e}")], false),
        }
        let mut first = Map::new();
        first.insert("url".into(), Value::String(where_m.url.clone()));
        if let Err(e) = write_record(&tmp, &first) { let _ = fs::remove_dir_all(&tmp); return (1, vec![format!("fab mirror: {e}")], false); }
        tmp
    } else {
        path.clone()
    };
    let ts = now.unwrap_or_else(fleetd_infra::time::now_epoch);
    let budget = NetBudget::for_ensure(cfg, made);
    let outcome = configure_mirror(&work, &where_m.url, path, Some(&cfg.lane_prefix))
        .map_err(|why| RefreshError { why, unreachable: false })
        .and_then(|cw| refresh_core(&work, &where_m.url, &budget, cw, Some((cfg, ts, where_m.repo.as_deref()))));
    let out = match outcome {
        Ok(o) => o,
        Err(err) => {
            let doing = if made { let _ = fs::remove_dir_all(&work); "creating" } else { "refreshing" };
            return (1, vec![format!("fab mirror: {doing} {}: {}", path.display(), err.why)], err.unreachable);
        }
    };
    let done = if made {
        if let Err(e) = fs::rename(&work, path) { let _ = fs::remove_dir_all(&work); return (1, vec![format!("fab mirror: {e}")], false); }
        "created"
    } else {
        "refreshed"
    };
    (0, vec![format!("fab mirror: {done} {} ({} refs, {} from origin, {} pruned)", path.display(), out.refs, out.origin, out.pruned)], false)
}

fn ensure_verb(cfg: &MirrorConfig, rest: &[String], now: Option<f64>, cwd: Option<&Path>) -> (i32, Vec<String>) {
    let (target, rest) = match take_flag(rest, "--repo") {
        Ok(x) => x,
        Err(why) => return (2, vec![format!("fab mirror: {why}")]),
    };
    let (mut everything, mut as_json, mut left) = (false, false, Vec::new());
    for a in &rest {
        match a.as_str() {
            "--all" => everything = true,
            "--json" => as_json = true,
            _ => left.push(a.as_str()),
        }
    }
    if !left.is_empty() || (everything && (target.as_deref().is_some_and(|s| !s.is_empty()) || as_json)) {
        let said = if !left.is_empty() { left.join(" ") } else if as_json { "--all with --json".into() } else { "--all with --repo".into() };
        return (2, vec![format!("fab mirror ensure: unexpected {said} ({USAGE})")]);
    }
    if everything {
        let have = mirrors(cfg);
        let (mut rc, mut failed, mut lines) = (0i32, 0usize, Vec::new());
        for (name, path) in &have {
            let url = read_record(path).get("url").and_then(Value::as_str).unwrap_or("").to_string();
            let where_m = ResolvedMirror { ensure: format!("fab mirror ensure --repo {}", fleetd_infra::shell::quote(name)), name: name.clone(), path: path.clone(), url, repo: None };
            let (one, mut out, unreachable) = ensure_at(cfg, &where_m, now);
            if one != 0 { failed += 1; }
            if one != 0 && unreachable {
                for line in &mut out { *line = format!("fab mirror: DEGRADED {name}: {}", line.strip_prefix("fab mirror: ").unwrap_or(line)); }
            } else {
                rc = rc.max(one);
            }
            lines.extend(out);
        }
        if failed > 0 && failed == have.len() { rc = 1; }
        if lines.is_empty() { lines.push(format!("fab mirror: no mirror under {} yet; create one: fab mirror ensure --repo PATH", cfg.root.display())); }
        return (rc, lines);
    }
    let (rc, lines, where_m) = match resolve(cfg, target.as_deref(), cwd) {
        Ok(w) => { let (rc, lines, _) = ensure_at(cfg, &w, now); (rc, lines, Some(w)) }
        Err(why) => (1, vec![format!("fab mirror: {why}")], None),
    };
    if as_json {
        let mirror_val = match where_m {
            Some(w) => json!({"name": w.name, "path": w.path.to_string_lossy(), "url": w.url}),
            None => Value::Null,
        };
        let text = serde_json::to_string(&json!({"rc": rc, "lines": lines, "mirror": mirror_val})).unwrap_or_else(|_| "{}".into());
        return (rc, vec![text]);
    }
    (rc, lines)
}

pub fn cmd_mirror(cfg: &MirrorConfig, argv: &[String], now: Option<f64>, cwd: Option<&Path>) -> (i32, Vec<String>) {
    let Some((sub, rest)) = argv.split_first() else {
        return (2, vec![format!("usage: {USAGE}")]);
    };
    if sub == "-h" || sub == "--help" {
        return (0, vec![format!("usage: {USAGE}")]);
    }
    if sub == "ensure" {
        return ensure_verb(cfg, rest, now, cwd);
    }
    let (target, rest) = match take_flag(rest, "--repo") {
        Ok(x) => x,
        Err(why) => return (2, vec![format!("fab mirror: {why}")]),
    };
    match sub.as_str() {
        "status" => {
            let flags: BTreeSet<&str> = rest.iter().map(String::as_str).collect();
            let extra: Vec<&str> = flags.iter().copied().filter(|f| *f != "--probe" && *f != "--json").collect();
            if !extra.is_empty() {
                return (2, vec![format!("fab mirror status: unexpected {} ({USAGE})", extra.join(" "))]);
            }
            status(cfg, target.as_deref(), flags.contains("--probe"), flags.contains("--json"), now, cwd)
        }
        "timer" if rest.is_empty() && target.is_none() => {
            let (sp, svc, tp, tmr) = timer_units(cfg);
            let tname = tp.file_name().and_then(|n| n.to_str()).unwrap_or("fab-mirror-refresh.timer");
            (0, vec![
                format!("# fab mirror timer: the refresh unit text. NOT installed: write these two files and run `systemctl --user enable --now {tname}` to install it."),
                format!("# {}", sp.display()), svc, format!("# {}", tp.display()), tmr,
            ])
        }
        "refresh" => match resolve(cfg, target.as_deref(), cwd).and_then(|w| refresh_mirror(&w.path, &w.url)) {
            Ok(st) => (0, vec![format!("fetched={} config_writes={} head_written={}", st.fetched, st.config_writes, st.head_written)]),
            Err(why) => (1, vec![format!("fab mirror refresh: {why}")]),
        },
        _ => (2, vec![format!("fab mirror: unknown '{}' ({USAGE})", argv.join(" "))]),
    }
}

#[cfg(test)]
mod hang_timeout_cure_teeth {
    use super::*;
    use crate::wire::verify_ssh_signature_with;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    pub(super) struct TempDir(PathBuf);

    impl TempDir {
        pub(super) fn new(tag: &str) -> Self {
            static SEQ: AtomicUsize = AtomicUsize::new(0);
            let dir = std::env::temp_dir().join(format!(
                "fleetd-fab-hang-{tag}-{}-{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::SeqCst)
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        pub(super) fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    pub(super) struct GitTestGuard {
        prev_bin: Option<PathBuf>,
        prev_cap: Option<usize>,
    }

    impl GitTestGuard {
        pub(super) fn new(git_bin: PathBuf, max_bytes: Option<usize>) -> Self {
            let prev_bin = TEST_GIT_BIN.with(|c| c.borrow_mut().replace(git_bin));
            let prev_cap = TEST_GIT_MAX_BYTES.with(|c| c.replace(max_bytes));
            Self { prev_bin, prev_cap }
        }
    }

    impl Drop for GitTestGuard {
        fn drop(&mut self) {
            TEST_GIT_BIN.with(|c| *c.borrow_mut() = self.prev_bin.take());
            TEST_GIT_MAX_BYTES.with(|c| c.set(self.prev_cap));
        }
    }

    pub(super) fn write_exec(path: &Path, script: &str) {
        fs::write(path, script).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn read_pid(path: &Path, wait_for: Duration) -> Option<i32> {
        let deadline = Instant::now() + wait_for;
        while Instant::now() < deadline {
            if let Ok(text) = fs::read_to_string(path) {
                if let Ok(pid) = text.trim().parse::<i32>() {
                    return Some(pid);
                }
            }
            thread::park_timeout(Duration::from_millis(5));
        }
        None
    }

    fn proc_dead(pid: i32, wait_for: Duration) -> bool {
        let deadline = Instant::now() + wait_for;
        loop {
            let state = fs::read_to_string(format!("/proc/{pid}/stat"))
                .ok()
                .and_then(|s| s.rsplit_once(") ").and_then(|(_, rest)| rest.chars().next()));
            if matches!(state, None | Some('Z') | Some('X')) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            thread::park_timeout(Duration::from_millis(5));
        }
    }

    fn kill_pid_if_present(pid_file: &Path) {
        if let Some(pid) = read_pid(pid_file, Duration::from_millis(200)) {
            let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
        }
    }

    #[test]
    fn missing_refs_does_not_deadlock_on_large_batch_pipe() {
        let tmp = TempDir::new("missing-refs-pipe");
        let bare = tmp.path().join("repo.git");
        let init = Command::new("git")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args(["init", "--bare", "--quiet"])
            .arg(&bare)
            .status()
            .expect("git init --bare");
        assert!(init.success(), "git init --bare failed");

        let kept = Command::new("git")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .arg(format!("--git-dir={}", bare.display()))
            .args(["hash-object", "-w", "--stdin"])
            .stdin(std::process::Stdio::null())
            .output()
            .expect("git hash-object");
        assert!(kept.status.success(), "git hash-object failed");
        let kept = String::from_utf8(kept.stdout).expect("an object name").trim().to_owned();

        // Both ways the batch is past a pipe's 64 KiB. missing_refs calls every name missing when git never answered, so the
        // one object that is there tells an answer from a pipe that stood still, however long a loaded node takes.
        let absent: Vec<String> = (1..=3000).map(|i| format!("{i:040x}")).collect();
        let names: Vec<String> = absent.iter().cloned().chain([kept]).collect();
        assert_eq!(missing_refs(&bare, &names), absent, "git answered for every name, and only the absent ones are missing");
    }

    #[test]
    fn mirror_run_src_honors_git_timeout_s() {
        let tmp = TempDir::new("mirror-timeout-sentinel");
        let state = tmp.path().join("state");
        let mut cfg = MirrorConfig::for_state_dir(&state);
        cfg.git_timeout_s = 1;
        let mirror_dir = cfg.root.join("demo.git");
        fs::create_dir_all(&mirror_dir).unwrap();
        fs::write(
            mirror_dir.join(RECORD),
            json!({"refreshed": 1_000.0, "url": "https://example.invalid/demo.git"}).to_string(),
        )
        .unwrap();

        let bin_dir = tmp.path().join("bin");
        fs::create_dir_all(&bin_dir).unwrap();
        let pid_file = tmp.path().join("git.pid");
        let git_stub = bin_dir.join("git");
        write_exec(
            &git_stub,
            &format!(
                "#!/bin/sh\n\
                 case \"$*\" in\n\
                   *mirror-timeout-sentinel*cat-file*) while IFS= read -r line; do printf '%s commit 1\\n' \"$line\"; done; exit 0 ;;\n\
                   *mirror-timeout-sentinel*) echo $$ > {}; exec sleep 60 ;;\n\
                   *) exec /usr/bin/git \"$@\" ;;\n\
                 esac\n",
                pid_file.display()
            ),
        );
        let argv: Vec<String> = ["--repo", "demo", "log", "-n", "1", "main"]
            .into_iter()
            .map(String::from)
            .collect();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let _git = GitTestGuard::new(git_stub, None);
            let _ = tx.send(run_src(&cfg, &argv, Some(1_001.0), None));
        });
        let res = match rx.recv_timeout(Duration::from_secs(3)) {
            Ok(r) => r,
            Err(_) => {
                kill_pid_if_present(&pid_file);
                panic!("mirror::run_src ignored git_timeout_s=1 and hung >3s");
            }
        };
        let pid = read_pid(&pid_file, Duration::from_secs(1)).expect("git stub pid recorded");
        let dead = proc_dead(pid, Duration::from_secs(1));
        if !dead {
            let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
        }
        assert_ne!(
            res.rc, 0,
            "timed-out git command must return non-zero rc (stderr={:?})",
            res.stderr
        );
        assert!(dead, "timed-out git {pid} must be killed");
    }

    #[test]
    fn system_command_runner_kills_grandchild_holding_stdout_at_timeout() {
        let tmp = TempDir::new("docker-gc-grandchild");
        let pid_file = tmp.path().join("sleeper.pid");
        let script = format!("sleep 60 & echo $! > {}; echo early; exit 0", pid_file.display());
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let _ = tx.send(fleetd_infra::child::capped(Command::new("sh").args(["-c", &script]), None, Duration::from_millis(250), 4096));
        });
        let res = match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(r) => r,
            Err(_) => {
                kill_pid_if_present(&pid_file);
                panic!("child::capped hung >2s waiting on grandchild holding stdout");
            }
        };
        let pid = read_pid(&pid_file, Duration::from_secs(1)).expect("grandchild pid recorded");
        let dead = proc_dead(pid, Duration::from_secs(1));
        if !dead {
            let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
        }
        assert!(
            matches!(&res, Ok(got) if got.status.is_none()),
            "grandchild holding stdout past deadline must time out, got: {res:?}"
        );
        assert!(dead, "grandchild {pid} must be killed at timeout");
    }

    #[test]
    fn verify_ssh_signature_bounds_stalling_ssh_keygen() {
        let tmp = TempDir::new("wire-verify-sentinel");
        let pid_file = tmp.path().join("keygen.pid");
        let keygen_stub = tmp.path().join("ssh-keygen");
        write_exec(
            &keygen_stub,
            &format!(
                "#!/bin/sh\n\
                 allowed=\"\"\n\
                 prev=\"\"\n\
                 for a in \"$@\"; do\n\
                   if [ \"$prev\" = \"-f\" ]; then allowed=\"$a\"; break; fi\n\
                   prev=\"$a\"\n\
                 done\n\
                 if [ -n \"$allowed\" ] && grep -q fleet-hang-wire-sentinel \"$allowed\" 2>/dev/null; then\n\
                   echo $$ > {}\n\
                   exec sleep 60\n\
                 fi\n\
                 exec /usr/bin/ssh-keygen \"$@\"\n",
                pid_file.display()
            ),
        );
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let ok = verify_ssh_signature_with(
                &keygen_stub,
                "test-domain",
                "test-challenge",
                "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIPlaceholderKey fleet-hang-wire-sentinel",
                "-----BEGIN SSH SIGNATURE-----\nfake\n-----END SSH SIGNATURE-----\n",
            );
            let _ = tx.send(ok);
        });
        let ok = match rx.recv_timeout(Duration::from_secs(4)) {
            Ok(v) => v,
            Err(_) => {
                kill_pid_if_present(&pid_file);
                panic!("verify_ssh_signature hung >4s on stalling ssh-keygen");
            }
        };
        let pid = read_pid(&pid_file, Duration::from_secs(1)).expect("ssh-keygen stub pid recorded");
        let dead = proc_dead(pid, Duration::from_secs(1));
        if !dead {
            let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
        }
        assert!(!ok, "timed-out ssh-keygen must fail closed (false)");
        assert!(dead, "stalled ssh-keygen {pid} must be killed");
    }
}

#[cfg(test)]
mod mirror_completeness_cure_teeth {
    use super::hang_timeout_cure_teeth::{write_exec, GitTestGuard, TempDir};
    use super::*;

    /// Compact cap for overflow tests so each test exercises the exact `> cap` overflow path with 68 KiB instead of 33 MiB.
    const TEST_OVERFLOW_CAP: usize = 64 << 10;

    fn git_ok(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn write_overflow_chunk(path: &Path, line: &str) {
        let target = TEST_OVERFLOW_CAP + 4096;
        let reps = target / line.len() + 1;
        let mut buf = String::with_capacity(reps * line.len());
        for _ in 0..reps {
            buf.push_str(line);
        }
        fs::write(path, buf).unwrap();
    }

    fn cat_overflow(chunk: &Path) -> String {
        format!("cat '{}' 2>/dev/null; exit 0", chunk.display())
    }

    #[test]
    fn tooth1_git_cmd_and_run_src_reject_truncated_stdout_overflow() {
        let tmp = TempDir::new("mirror-overflow-src");
        let state = tmp.path().join("state");
        let cfg = MirrorConfig::for_state_dir(&state);
        let mirror_dir = cfg.root.join("big-src-sentinel.git");
        fs::create_dir_all(&mirror_dir).unwrap();
        fs::write(
            mirror_dir.join(RECORD),
            json!({"refreshed": 1_000.0, "url": "https://example.invalid/big.git"}).to_string(),
        )
        .unwrap();

        let chunk = tmp.path().join("chunk.txt");
        write_overflow_chunk(&chunk, "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcde\n");
        let bin_dir = tmp.path().join("bin");
        fs::create_dir_all(&bin_dir).unwrap();
        let git_stub = bin_dir.join("git");
        write_exec(
            &git_stub,
            &format!(
                "#!/bin/sh\n\
                 case \"$*\" in\n\
                   *big-src-sentinel*cat-file*) while IFS= read -r line; do printf '%s commit 1\\n' \"$line\"; done; exit 0 ;;\n\
                   *big-src-sentinel*) {} ;;\n\
                   *) exec /usr/bin/git \"$@\" ;;\n\
                 esac\n",
                cat_overflow(&chunk)
            ),
        );
        let _git = GitTestGuard::new(git_stub, Some(TEST_OVERFLOW_CAP));

        let err = match git_cmd(&["log".into()], Some(&mirror_dir), None, Duration::from_secs(30)) {
            Err(e) => e,
            Ok((rc, out, err)) => panic!(
                "git_cmd must reject stdout exceeding MIRROR_GIT_MAX_BYTES instead of returning truncated Ok (rc={rc}, out_len={}, err_len={})",
                out.len(),
                err.len()
            ),
        };
        assert!(
            err.contains("exceeded") || err.contains("truncated"),
            "overflow error should name truncation/cap, got: {err}"
        );

        let argv: Vec<String> = ["--repo", "big-src-sentinel", "log", "-n", "1", "main"]
            .into_iter()
            .map(String::from)
            .collect();
        let res = run_src(&cfg, &argv, Some(1_001.0), None);
        assert_ne!(res.rc, 0, "run_src must fail closed on overflowed git stdout");
        assert!(res.stdout.is_empty(), "run_src must not emit truncated stdout on overflow");
        assert!(
            res.stderr.contains("exceeded") || res.stderr.contains("truncated"),
            "run_src stderr must report truncation, got: {:?}",
            res.stderr
        );
    }

    #[test]
    fn tooth1b_refresh_mirror_falls_back_to_fetch_when_ls_remote_overflows() {
        let tmp = TempDir::new("mirror-overflow-refresh");
        let origin = tmp.path().join("origin.git");
        let work = tmp.path().join("work");
        let mirror = tmp.path().join("overflow-refresh-sentinel.git");
        fs::create_dir_all(&origin).unwrap();
        fs::create_dir_all(&work).unwrap();
        fs::create_dir_all(&mirror).unwrap();

        git_ok(&origin, &["init", "--bare", "-q", "-b", "main"]);
        git_ok(&work, &["init", "-q", "-b", "main"]);
        fs::write(work.join("a.txt"), "v1\n").unwrap();
        git_ok(&work, &["add", "a.txt"]);
        git_ok(&work, &["commit", "-q", "-m", "v1"]);
        let v1_sha = git_ok(&work, &["rev-parse", "HEAD"]);
        git_ok(&work, &["remote", "add", "origin", origin.to_str().unwrap()]);
        git_ok(&work, &["push", "-q", "origin", "main"]);
        git_ok(&mirror, &["init", "--bare", "-q", "-b", "main"]);

        let url = origin.to_str().unwrap();
        let st1 = refresh_mirror(&mirror, url).expect("initial refresh");
        assert!(st1.fetched, "initial refresh fetches v1");

        // Push a new branch to origin, while ls-remote overflows with refs local already holds.
        git_ok(&work, &["checkout", "-q", "-b", "extra"]);
        fs::write(work.join("b.txt"), "v2\n").unwrap();
        git_ok(&work, &["add", "b.txt"]);
        git_ok(&work, &["commit", "-q", "-m", "v2"]);
        let v2_sha = git_ok(&work, &["rev-parse", "HEAD"]);
        git_ok(&work, &["push", "-q", "origin", "extra"]);

        let chunk = tmp.path().join("ls-remote-chunk.txt");
        write_overflow_chunk(&chunk, &format!("{v1_sha}\trefs/heads/main\n"));
        let bin_dir = tmp.path().join("bin");
        fs::create_dir_all(&bin_dir).unwrap();
        let git_stub = bin_dir.join("git");
        write_exec(
            &git_stub,
            &format!(
                "#!/bin/sh\n\
                 case \"$*\" in\n\
                   *overflow-refresh-sentinel*ls-remote*refs/heads/*) {} ;;\n\
                   *) exec /usr/bin/git \"$@\" ;;\n\
                 esac\n",
                cat_overflow(&chunk)
            ),
        );
        let _git = GitTestGuard::new(git_stub.clone(), Some(TEST_OVERFLOW_CAP));

        let st2 = refresh_mirror(&mirror, url).expect("overflow fallback refresh must succeed");
        assert!(
            st2.fetched,
            "refresh_mirror must fall back to fetch when ls-remote overflows instead of skipping: {st2:?}"
        );
        let synced_extra = git_ok(&mirror, &["rev-parse", "refs/heads/extra"]);
        assert_eq!(synced_extra, v2_sha, "fallback fetch must actually bring in refs/heads/extra");

        // Also verify show-ref overflow falls back to fetching instead of skipping.
        let show_ref_mirror = tmp.path().join("overflow-showref-sentinel.git");
        fs::create_dir_all(&show_ref_mirror).unwrap();
        git_ok(&show_ref_mirror, &["init", "--bare", "-q", "-b", "main"]);
        let show_chunk = tmp.path().join("show-ref-chunk.txt");
        write_overflow_chunk(&show_chunk, &format!("{v1_sha} refs/heads/main\n"));
        write_exec(
            &git_stub,
            &format!(
                "#!/bin/sh\n\
                 case \"$*\" in\n\
                   *overflow-showref-sentinel*show-ref*) {} ;;\n\
                   *) exec /usr/bin/git \"$@\" ;;\n\
                 esac\n",
                cat_overflow(&show_chunk)
            ),
        );
        let st_sr = refresh_mirror(&show_ref_mirror, url).expect("show-ref overflow fallback must succeed");
        assert!(st_sr.fetched, "show-ref overflow must fall back to fetch: {st_sr:?}");
        assert_eq!(git_ok(&show_ref_mirror, &["rev-parse", "refs/heads/extra"]), v2_sha);
    }

    #[test]
    fn tooth2_missing_refs_fails_closed_on_incomplete_and_overflowed_output() {
        let tmp = TempDir::new("mirror-missing-refs-complete");
        let bin_dir = tmp.path().join("bin");
        fs::create_dir_all(&bin_dir).unwrap();

        let short_dir = tmp.path().join("short-sentinel.git");
        let mid_dir = tmp.path().join("midline-sentinel.git");
        let over_dir = tmp.path().join("overflow-catfile-sentinel.git");
        fs::create_dir_all(&short_dir).unwrap();
        fs::create_dir_all(&mid_dir).unwrap();
        fs::create_dir_all(&over_dir).unwrap();

        let chunk = tmp.path().join("catfile-chunk.txt");
        write_overflow_chunk(&chunk, "0123456789abcdef0123456789abcdef01234567 commit 123\n");
        let git_stub = bin_dir.join("git");
        write_exec(
            &git_stub,
            &format!(
                "#!/bin/sh\n\
                 case \"$*\" in\n\
                   *short-sentinel*cat-file*) printf '0123456789abcdef0123456789abcdef01234567 commit 1\\n'; exit 0 ;;\n\
                   *midline-sentinel*cat-file*) printf '0123456789abcdef0123456789abcdef01234567 commit 1\\nsecond missing'; exit 0 ;;\n\
                   *overflow-catfile-sentinel*cat-file*) {} ;;\n\
                   *) exec /usr/bin/git \"$@\" ;;\n\
                 esac\n",
                cat_overflow(&chunk)
            ),
        );
        let _git = GitTestGuard::new(git_stub, Some(TEST_OVERFLOW_CAP));

        let names = vec!["first^{commit}".to_string(), "second^{commit}".to_string()];

        let lost_short = missing_refs(&short_dir, &names);
        assert_eq!(
            lost_short, names,
            "missing_refs must fail closed when cat-file returns fewer lines than requested"
        );

        let lost_mid = missing_refs(&mid_dir, &names);
        assert_eq!(
            lost_mid, names,
            "missing_refs must fail closed when cat-file output is truncated without trailing newline"
        );

        let lost_over = missing_refs(&over_dir, &names);
        assert_eq!(
            lost_over, names,
            "missing_refs must fail closed when cat-file output overflows MIRROR_GIT_MAX_BYTES"
        );
    }

    #[test]
    fn tooth3_failed_and_overflowed_refs_of_report_unknown_not_zero() {
        let tmp = TempDir::new("mirror-refs-unknown");
        let state = tmp.path().join("state");
        let cfg = MirrorConfig::for_state_dir(&state);

        // Broken mirror directory (not a valid bare git repo -> for-each-ref exits non-zero).
        let broken_dir = cfg.root.join("broken.git");
        fs::create_dir_all(&broken_dir).unwrap();
        fs::write(
            broken_dir.join(RECORD),
            json!({"refreshed": 1_700_000_000.0, "url": "https://example.invalid/broken.git"}).to_string(),
        )
        .unwrap();

        assert!(
            refs_of(&broken_dir).is_err(),
            "refs_of must return Err on a broken/non-git mirror directory"
        );
        let desc = describe("broken", &broken_dir, Some(1_700_000_100.0));
        assert!(
            desc["refs"].is_null(),
            "failed refs_of must not report refs=0 in describe(): {desc}"
        );
        assert_eq!(desc["refs_status"], json!("UNKNOWN"), "describe must flag UNKNOWN: {desc}");
        assert!(
            desc["refs_error"].as_str().is_some_and(|s| !s.is_empty()),
            "describe must record refs_error: {desc}"
        );

        let (rc_txt, lines_txt) = status(&cfg, Some("broken"), false, false, Some(1_700_000_100.0), None);
        assert_eq!(rc_txt, 0);
        let joined = lines_txt.join("\n");
        assert!(
            joined.contains("refs UNKNOWN"),
            "text status must display `refs UNKNOWN` when refs read fails, got:\n{joined}"
        );
        assert!(
            !joined.contains("refs 0"),
            "text status must never mask failed refs read as `refs 0`, got:\n{joined}"
        );

        let (rc_json, lines_json) = status(&cfg, Some("broken"), false, true, Some(1_700_000_100.0), None);
        assert_eq!(rc_json, 0);
        let doc: Value = serde_json::from_str(&lines_json[0]).expect("status json");
        assert!(doc["mirrors"][0]["refs"].is_null(), "json status must emit refs=null: {doc}");
        assert_eq!(doc["mirrors"][0]["refs_status"], json!("UNKNOWN"), "json status must emit UNKNOWN: {doc}");

        // Genuine healthy empty bare mirror must still report refs=0.
        let empty_dir = cfg.root.join("empty-valid.git");
        fs::create_dir_all(&empty_dir).unwrap();
        git_ok(&empty_dir, &["init", "--bare", "-q", "-b", "main"]);
        assert_eq!(
            refs_of(&empty_dir).expect("healthy empty bare mirror refs_of"),
            BTreeMap::new()
        );
        let empty_desc = describe("empty-valid", &empty_dir, Some(1_700_000_100.0));
        assert_eq!(empty_desc["refs"], json!(0), "healthy empty mirror genuinely has 0 refs: {empty_desc}");
        assert!(empty_desc.get("refs_status").is_none());

        // Overflowed for-each-ref must also report UNKNOWN rather than a partial ref count.
        let over_dir = cfg.root.join("overflow-refs-sentinel.git");
        fs::create_dir_all(&over_dir).unwrap();
        let chunk = tmp.path().join("refs-chunk.txt");
        write_overflow_chunk(&chunk, "0123456789abcdef0123456789abcdef01234567 refs/heads/main\n");
        let bin_dir = tmp.path().join("bin");
        fs::create_dir_all(&bin_dir).unwrap();
        let git_stub = bin_dir.join("git");
        write_exec(
            &git_stub,
            &format!(
                "#!/bin/sh\n\
                 case \"$*\" in\n\
                   *overflow-refs-sentinel*for-each-ref*) {} ;;\n\
                   *) exec /usr/bin/git \"$@\" ;;\n\
                 esac\n",
                cat_overflow(&chunk)
            ),
        );
        let _git = GitTestGuard::new(git_stub, Some(TEST_OVERFLOW_CAP));
        assert!(
            refs_of(&over_dir).is_err(),
            "refs_of must return Err when for-each-ref overflows MIRROR_GIT_MAX_BYTES"
        );
        let over_desc = describe("overflow-refs-sentinel", &over_dir, Some(1_700_000_100.0));
        assert!(
            over_desc["refs"].is_null(),
            "overflowed for-each-ref must report refs=null (UNKNOWN), got: {over_desc}"
        );
        assert_eq!(over_desc["refs_status"], json!("UNKNOWN"), "overflowed describe must flag UNKNOWN: {over_desc}");
    }

    #[test]
    fn fabunits_settings_drive_mirror_timer_units() {
        let root = std::env::temp_dir().join(format!("fab-mirror-fabunits-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let fab_home = root.join("fab");
        fs::create_dir_all(fab_home.join("_global")).unwrap();
        fs::write(
            fab_home.join("_global/settings.json"),
            json!({
                "fabunits.cpu_quota_percent": 350,
                "fabunits.memory_max_gb": 4,
            })
            .to_string(),
        )
        .unwrap();
        let cfg = MirrorConfig::from_fab_home_or(Some(fab_home), &root.join("fallback")).expect("load MirrorConfig");
        assert_eq!(cfg.cpu_quota_percent, 350);
        assert_eq!(cfg.memory_max_gb, 4);
        let (_, service, _, _) = timer_units(&cfg);
        assert!(service.contains("CPUQuota=350%\n"), "service must carry overridden CPUQuota:\n{service}");
        assert!(service.contains("MemoryMax=4G\n"), "service must carry overridden MemoryMax:\n{service}");
        let _ = fs::remove_dir_all(&root);
    }
}
