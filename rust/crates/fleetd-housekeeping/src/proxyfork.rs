//! Composes directly over `fleetd_bones::health_passes::proxyfork` (`framed`,
//! `fab_job`, `parse_checker`, `fingerprint`, `report_line`) and `fleetd_infra`.

use fleetd_bones::clock::{Body, Ctx, Mount, Outcome};
use fleetd_bones::health_passes::proxyfork::{
    fab_job, fingerprint, framed, parse_checker, report_line, CheckerRow, ProxyForkReport,
    WatchError,
};
use fleetd_bones::Bones;
use fleetd_infra::child;
use fleetd_infra::fs::{read_no_follow, LockGuard};
use fleetd_infra::time::{safe_duration_secs, UtcTimestamp};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Ledger registration id in `ledger/duty5.jsonl` (`bones.proxyfork.look_s`, producer duty 13).
pub const TICK: &str = "timer:kernel:tick:proxyfork";
/// State file written atomically under `<global>/.state/`.
pub const STATE_NAME: &str = "proxy-fork-watch.json";
/// Machine sender registered in `fleetd-chat/src/store.rs`.
pub const SENDER: &str = "proxy-fork-watch";

const ENABLED_KEY: &str = "bones.proxyfork.enabled";
const LOOK_S_KEY: &str = "bones.proxyfork.look_s";
const EVERY_S_KEY: &str = "bones.proxyfork.every_s";
const MAX_SKIP_S_KEY: &str = "bones.proxyfork.max_skip_s";
const CHECK_TIMEOUT_S_KEY: &str = "bones.proxyfork.check_timeout_s";
const GIT_TIMEOUT_S_KEY: &str = "bones.proxyfork.git_timeout_s";
const CLONE_DIR_KEY: &str = "bones.proxyfork.clone_dir";
const CHECKER_KEY: &str = "bones.proxyfork.checker";
const UNIT_KEY: &str = "bones.proxyfork.unit";
const FAB_KEY: &str = "bones.proxyfork.fab";
const HUB_FALLBACK_KEY: &str = "bones.proxyfork.hub_fallback";
const ALERTS_ROOM_KEY: &str = "chat.alerts_room";

const DEFAULT_LOOK_S: f64 = 600.0;
const MIN_LOOK_S: f64 = 60.0;
const MAX_LOOK_S: f64 = 86_400.0;
const DEFAULT_EVERY_S: f64 = 86_400.0;
const MIN_EVERY_S: f64 = 3_600.0;
const MAX_EVERY_S: f64 = 2_592_000.0;
const DEFAULT_MAX_SKIP_S: f64 = 259_200.0;
const MAX_MAX_SKIP_S: f64 = 2_592_000.0;
const DEFAULT_CHECK_TIMEOUT_S: u64 = 2_400;
const MIN_CHECK_TIMEOUT_S: u64 = 60;
const MAX_CHECK_TIMEOUT_S: u64 = 14_400;
const DEFAULT_GIT_TIMEOUT_S: u64 = 30;
const MIN_GIT_TIMEOUT_S: u64 = 5;
const MAX_GIT_TIMEOUT_S: u64 = 600;
const DEFAULT_ALERTS_ROOM: &str = "#alerts";

const CHECKER_SUFFIX: &str = "-upstream-check";
const BRANCH_SUFFIX: &str = "/upstream-tracking";
const STATE_CAP_BYTES: u64 = 2 << 20;
const CMD_OUTPUT_CAP_BYTES: usize = 8 << 20;

const DEFAULT_FAB: &[&str] = &[
    "fab",
    "run",
    "--repo",
    "{dir}",
    "--ref",
    "{commit}",
    "--wall-min",
    "{wall_min}",
    "--cores",
    "4",
    "--memory-gb",
    "6",
    "--",
];

const DEFAULT_UNIT: &[&str] = &[
    "systemd-run",
    "--user",
    "--wait",
    "--pipe",
    "--collect",
    "--slice=agents-tools.slice",
    "--property=Nice=19",
    "--property=IOSchedulingClass=idle",
    "--property=CPUWeight=20",
    "--property=CPUQuota=200%",
    "--property=MemoryMax=6G",
    "--property=RuntimeMaxSec={timeout}",
    "--working-directory={dir}",
    "--setenv=GOWORK=off",
    "--setenv=PATH",
    "--setenv=HOME",
    "--",
];

const JOB: &str = r#"set -u
checker=$1 cache=$2 origin=$3 upstream=$4
export GOWORK=off
if [ -z "$cache" ]; then
  if [ -n "${CARGO_HOME:-}" ]; then
    cache=$CARGO_HOME/go
  else
    cache=${TMPDIR:-/tmp}/proxyfork-go
  fi
  export GOCACHE="$cache/build" GOMODCACHE="$cache/mod" GOFLAGS=-modcacherw
fi
mkdir -p "$cache/bin" || exit 3
git remote get-url origin >/dev/null 2>&1 || git remote add origin "$origin" || exit 3
git remote get-url upstream >/dev/null 2>&1 || git remote add upstream "$upstream" || exit 3
if ! git config user.email >/dev/null 2>&1; then
  export GIT_AUTHOR_NAME=proxyfork-check GIT_AUTHOR_EMAIL=proxyfork-check@localhost
  export GIT_COMMITTER_NAME=proxyfork-check GIT_COMMITTER_EMAIL=proxyfork-check@localhost
fi
if git diff --quiet HEAD -- "cmd/$checker" go.mod go.sum; then
  key=$(printf '%s %s %s %s
' "$(git rev-parse "HEAD:cmd/$checker")" "$(git rev-parse HEAD:go.mod)" "$(git rev-parse HEAD:go.sum 2>/dev/null)" "$(go env GOVERSION)" | sha256sum | cut -c1-16)
  bin="$cache/bin/$checker-$key"
else
  key=dirty bin="${TMPDIR:-/tmp}/$checker-dirty-$$"
fi
built=0
if [ ! -x "$bin" ]; then
  go build -mod=readonly -trimpath -o "$bin.tmp.$$" "./cmd/$checker" || exit 4
  mv -f "$bin.tmp.$$" "$bin" || exit 4
  built=1
fi
echo "@@proxyfork begin key=$key built=$built"
"$bin"
rc=$?
echo "@@proxyfork end rc=$rc"
exit "$rc"
"#;

/// Setting lookup closure (`fleet` catalog fold -> JSON value, or `Null`).
pub type Setting = Arc<dyn Fn(&str) -> Value + Send + Sync>;

/// Room post seam `(room, text, key) -> Result<(), String>`.
pub type Post = Arc<dyn Fn(&str, &str, &str) -> Result<(), String> + Send + Sync>;

/// Git command seam `(repo_dir, args, timeout) -> Result<String, WatchError>`.
pub type GitFn = Arc<dyn Fn(&Path, &[&str], Duration) -> Result<String, WatchError> + Send + Sync>;

/// Outcome of one checker execution (fab or hub fallback unit).
#[derive(Clone, Debug, Default)]
pub struct RunResult {
    pub rc: Option<i32>,
    pub out: String,
    pub err: String,
    pub wall_s: f64,
    pub timed_out: bool,
}

/// Command runner seam `(argv, timeout, cwd) -> Result<RunResult, String>`.
pub type RunFn =
    Arc<dyn Fn(&[String], Duration, &Path) -> Result<RunResult, String> + Send + Sync>;

/// Resolved proxy-fork configuration read from `bones.proxyfork.*` and `chat.alerts_room`.
#[derive(Clone, Debug, PartialEq)]
pub struct ProxyForkConfig {
    pub enabled: bool,
    pub look_s: f64,
    pub every_s: f64,
    pub max_skip_s: f64,
    pub check_timeout_s: u64,
    pub git_timeout_s: u64,
    pub clone_dir: String,
    pub checker: String,
    pub unit: Vec<String>,
    pub fab: Vec<String>,
    pub hub_fallback: bool,
    pub alerts_room: String,
}

impl ProxyForkConfig {
    pub fn from_setting(setting: &Setting) -> Self {
        let bool_of = |key: &str, def: bool| setting(key).as_bool().unwrap_or(def);
        let num_of = |key: &str, def: f64| {
            setting(key).as_f64().filter(|v| v.is_finite()).unwrap_or(def)
        };
        let u64_of = |key: &str, def: u64, min: u64, max: u64| -> u64 {
            let v = setting(key);
            let n = v
                .as_u64()
                .or_else(|| v.as_i64().and_then(|x| u64::try_from(x).ok()))
                .or_else(|| {
                    v.as_f64()
                        .filter(|x| x.is_finite() && *x >= 0.0)
                        .map(|x| x as u64)
                })
                .unwrap_or(def);
            n.clamp(min, max)
        };
        let text_of = |key: &str, def: &str| {
            setting(key)
                .as_str()
                .map(|s| s.trim().to_owned())
                .unwrap_or_else(|| def.to_owned())
        };
        let words_of = |key: &str, def: &[&str]| -> Vec<String> {
            match setting(key) {
                Value::Array(arr) => arr
                    .into_iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect(),
                _ => def.iter().map(|s| (*s).to_owned()).collect(),
            }
        };
        let alerts = text_of(ALERTS_ROOM_KEY, DEFAULT_ALERTS_ROOM);
        Self {
            enabled: bool_of(ENABLED_KEY, true),
            look_s: num_of(LOOK_S_KEY, DEFAULT_LOOK_S).clamp(MIN_LOOK_S, MAX_LOOK_S),
            every_s: num_of(EVERY_S_KEY, DEFAULT_EVERY_S).clamp(MIN_EVERY_S, MAX_EVERY_S),
            max_skip_s: num_of(MAX_SKIP_S_KEY, DEFAULT_MAX_SKIP_S).clamp(0.0, MAX_MAX_SKIP_S),
            check_timeout_s: u64_of(
                CHECK_TIMEOUT_S_KEY,
                DEFAULT_CHECK_TIMEOUT_S,
                MIN_CHECK_TIMEOUT_S,
                MAX_CHECK_TIMEOUT_S,
            ),
            git_timeout_s: u64_of(
                GIT_TIMEOUT_S_KEY,
                DEFAULT_GIT_TIMEOUT_S,
                MIN_GIT_TIMEOUT_S,
                MAX_GIT_TIMEOUT_S,
            ),
            clone_dir: text_of(CLONE_DIR_KEY, ""),
            checker: text_of(CHECKER_KEY, ""),
            unit: words_of(UNIT_KEY, DEFAULT_UNIT),
            fab: words_of(FAB_KEY, DEFAULT_FAB),
            hub_fallback: bool_of(HUB_FALLBACK_KEY, true),
            alerts_room: if alerts.is_empty() {
                DEFAULT_ALERTS_ROOM.to_owned()
            } else {
                alerts
            },
        }
    }
}

fn safe_detail(text: &str, limit: usize) -> String {
    let flat: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    flat.chars().take(limit).collect()
}

fn expand_tilde(raw: &str) -> PathBuf {
    if raw == "~" {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home);
        }
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home).join(rest);
        }
    }
    PathBuf::from(raw)
}

fn format_utc(epoch_s: f64) -> String {
    UtcTimestamp::from_unix_parts(epoch_s.floor() as i64, 0)
        .map(|t| t.format_utc_seconds())
        .unwrap_or_else(|| "1970-01-01T00:00:00Z".into())
}

fn parse_iso_epoch(raw: Option<&str>) -> Option<f64> {
    let text = raw?.trim();
    if text.is_empty() {
        return None;
    }
    UtcTimestamp::parse_rfc3339(text)
        .or_else(|| UtcTimestamp::parse_iso_utc(text))
        .map(UtcTimestamp::as_unix_f64)
}

fn resolve_command(word: &str) -> String {
    if word.contains('/') {
        return word.to_owned();
    }
    let check_in = |dir: &Path| -> Option<String> {
        let cand = dir.join(word);
        cand.is_file().then(|| cand.to_string_lossy().into_owned())
    };
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            if let Some(hit) = check_in(&dir) {
                return hit;
            }
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        if let Some(hit) = check_in(&PathBuf::from(home).join(".local/bin")) {
            return hit;
        }
    }
    word.to_owned()
}

/// Live git runner over `fleetd_infra::child::capped`.
pub fn live_git(path: &Path, args: &[&str], timeout: Duration) -> Result<String, WatchError> {
    let sub = args.first().copied().unwrap_or("");
    let mut cmd = Command::new("git");
    cmd.args(child::QUIET_GIT).arg("-C").arg(path).args(args);
    match child::capped(&mut cmd, None, timeout, CMD_OUTPUT_CAP_BYTES) {
        Ok(out) if out.status.is_none() => Err(WatchError {
            category: "clone-timeout".into(),
            detail: format!("git {sub} timed out"),
        }),
        Ok(out) if out.code() == Some(0) => Ok(String::from_utf8_lossy(&out.out).into_owned()),
        Ok(out) => {
            let err_text = if !out.err.is_empty() {
                String::from_utf8_lossy(&out.err).into_owned()
            } else if !out.out.is_empty() {
                String::from_utf8_lossy(&out.out).into_owned()
            } else {
                format!("exit {}", out.code().unwrap_or(-1))
            };
            Err(WatchError {
                category: "invalid-clone".into(),
                detail: format!("git {sub} failed: {}", safe_detail(&err_text, 300)),
            })
        }
        Err(e) => Err(WatchError {
            category: "clone-check".into(),
            detail: format!("git {sub} could not start: {e}"),
        }),
    }
}

/// Live checker command runner over `fleetd_infra::child::capped`.
pub fn live_run(argv: &[String], timeout: Duration, cwd: &Path) -> Result<RunResult, String> {
    let Some((head, tail)) = argv.split_first() else {
        return Err("empty command argv".into());
    };
    let began = Instant::now();
    let mut cmd = Command::new(head);
    cmd.args(tail).current_dir(cwd);
    let out = child::capped(&mut cmd, None, timeout, CMD_OUTPUT_CAP_BYTES)
        .map_err(|e| e.to_string())?;
    let err_str = String::from_utf8_lossy(&out.err).into_owned();
    let timed_out = out.status.is_none()
        || (head == "systemd-run" && err_str.contains("Finished with result: timeout"));
    Ok(RunResult {
        rc: out.code(),
        out: String::from_utf8_lossy(&out.out).into_owned(),
        err: err_str,
        wall_s: (began.elapsed().as_secs_f64() * 1000.0).round() / 1000.0,
        timed_out,
    })
}

struct ReportData {
    report: ProxyForkReport,
    checker_exit: Option<i32>,
    checker_commit: Option<String>,
    upstream: Option<String>,
    error_detail: Option<String>,
}

impl ReportData {
    fn error(
        category: impl Into<String>,
        detail: impl Into<String>,
        checker_exit: Option<i32>,
        checker_commit: Option<String>,
    ) -> Self {
        let cat = category.into();
        let det = safe_detail(&detail.into(), 300);
        Self {
            report: ProxyForkReport {
                overall: "ERROR".into(),
                results: Vec::new(),
                error_category: Some(cat),
            },
            checker_exit,
            checker_commit,
            upstream: None,
            error_detail: Some(det),
        }
    }

    fn success(rows: Vec<CheckerRow>, exit_code: i32, commit: String) -> Self {
        let overall = if rows.iter().all(|r| r.status == "CLEAN") {
            "CLEAN"
        } else {
            "DEBT"
        };
        let upstream = rows.first().map(|r| r.upstream_tip.clone());
        Self {
            report: ProxyForkReport {
                overall: overall.into(),
                results: rows,
                error_category: None,
            },
            checker_exit: Some(exit_code),
            checker_commit: Some(commit),
            upstream,
            error_detail: None,
        }
    }
}

struct Tips {
    upstream: String,
    branches: BTreeMap<String, String>,
}

/// Core proxy-fork watcher owning `<global>/.state/proxy-fork-watch.json`.
#[derive(Clone)]
pub struct ForkWatch {
    global: PathBuf,
    setting: Setting,
    post: Post,
    run: RunFn,
    git: GitFn,
    worker: Arc<Mutex<Option<JoinHandle<()>>>>,
}

impl ForkWatch {
    pub fn new(global: PathBuf, setting: Setting, post: Post, run: RunFn, git: GitFn) -> Self {
        Self {
            global,
            setting,
            post,
            run,
            git,
            worker: Arc::new(Mutex::new(None)),
        }
    }

    pub fn state_path(&self) -> PathBuf {
        self.global.join(".state").join(STATE_NAME)
    }

    pub fn clone_dir(&self, cfg: &ProxyForkConfig) -> PathBuf {
        if cfg.clone_dir.is_empty() {
            self.global.join("proxy-fork").join("CLIProxyAPI")
        } else {
            expand_tilde(&cfg.clone_dir)
        }
    }

    fn cache_dir(&self) -> PathBuf {
        self.global.join("proxy-fork").join("cache")
    }

    pub fn read_state(&self) -> Map<String, Value> {
        let Ok((bytes, _)) = read_no_follow(&self.state_path(), STATE_CAP_BYTES, false) else {
            return Map::new();
        };
        serde_json::from_slice::<Value>(&bytes)
            .ok()
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default()
    }

    fn write_state(&self, state: &Map<String, Value>) -> Result<(), String> {
        let bytes = serde_json::to_vec_pretty(&Value::Object(state.clone()))
            .map_err(|e| format!("encode proxy-fork state: {e}"))?;
        crate::atomic_write_bytes(&self.state_path(), &bytes)
            .map_err(|e| format!("write {}: {e}", self.state_path().display()))
    }

    /// Newest timestamp across `last_run.finished_at` and `last_check.at`.
    pub fn last_at(state: &Map<String, Value>) -> Option<f64> {
        let run_at = state
            .get("last_run")
            .and_then(Value::as_object)
            .and_then(|r| parse_iso_epoch(r.get("finished_at").and_then(Value::as_str)));
        let check_at = state
            .get("last_check")
            .and_then(Value::as_object)
            .and_then(|c| parse_iso_epoch(c.get("at").and_then(Value::as_str)));
        match (run_at, check_at) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (Some(a), None) | (None, Some(a)) => Some(a),
            (None, None) => None,
        }
    }

    /// True if enabled, no worker is running, and at least `every_s` has passed since last check.
    pub fn is_due(&self, cfg: &ProxyForkConfig, now: f64) -> bool {
        if !cfg.enabled {
            return false;
        }
        let state = self.read_state();
        match Self::last_at(&state) {
            Some(last) => now - last >= cfg.every_s,
            None => true,
        }
    }

    /// Non-blocking clock tick: spawns a background worker thread if due. Returns `true` if spawned.
    pub fn tick(&self, now: f64) -> bool {
        let cfg = ProxyForkConfig::from_setting(&self.setting);
        if !cfg.enabled {
            return false;
        }
        let mut slot = self
            .worker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if slot.as_ref().is_some_and(|h| !h.is_finished()) {
            return false;
        }
        if !self.is_due(&cfg, now) {
            return false;
        }
        let me = self.clone();
        match std::thread::Builder::new()
            .name("bones-proxyfork".into())
            .spawn(move || {
                let _ = me.check_once(now);
            }) {
            Ok(handle) => {
                *slot = Some(handle);
                true
            }
            Err(_) => false,
        }
    }

    fn inspect_clone(
        &self,
        cfg: &ProxyForkConfig,
        path: &Path,
    ) -> Result<(String, String), WatchError> {
        if !path.is_dir() {
            return Err(WatchError {
                category: "missing-clone".into(),
                detail: format!("durable clone is missing: {}", path.display()),
            });
        }
        let cmd_dir = path.join("cmd");
        let found: Vec<String> = if !cfg.checker.is_empty() {
            vec![cfg.checker.clone()]
        } else {
            let mut names: Vec<String> = std::fs::read_dir(&cmd_dir)
                .into_iter()
                .flatten()
                .flatten()
                .filter_map(|e| {
                    let name = e.file_name().to_string_lossy().into_owned();
                    name.ends_with(CHECKER_SUFFIX).then_some(name)
                })
                .collect();
            names.sort();
            names
        };
        if found.len() != 1 || !cmd_dir.join(&found[0]).is_dir() {
            let wanted = if found.len() == 1 {
                found[0].as_str()
            } else {
                "* -upstream-check"
            };
            return Err(WatchError {
                category: "missing-checker".into(),
                detail: format!(
                    "checker directory is missing: {}",
                    cmd_dir.join(wanted).display()
                ),
            });
        }
        let checker = found[0].clone();
        let timeout = Duration::from_secs(cfg.git_timeout_s);
        let out = (self.git)(
            path,
            &["status", "--porcelain=v2", "--branch", "--untracked-files=no"],
            timeout,
        )?;
        let mut branch: Option<String> = None;
        let mut commit: Option<String> = None;
        for line in out.lines() {
            if let Some(rest) = line.strip_prefix("# branch.") {
                if let Some((k, v)) = rest.split_once(' ') {
                    if k == "head" {
                        branch = Some(v.trim().to_owned());
                    } else if k == "oid" {
                        commit = Some(v.trim().to_owned());
                    }
                }
            }
        }
        let (Some(branch), Some(commit)) = (branch, commit) else {
            return Err(WatchError {
                category: "invalid-clone".into(),
                detail: "git clone validation returned an incomplete identity".into(),
            });
        };
        if branch.is_empty() || commit.is_empty() || commit == "(initial)" {
            return Err(WatchError {
                category: "invalid-clone".into(),
                detail: "git clone validation returned an incomplete identity".into(),
            });
        }
        let prefix = checker.strip_suffix(CHECKER_SUFFIX).unwrap_or(&checker);
        let want = format!("{prefix}{BRANCH_SUFFIX}");
        if branch != want {
            return Err(WatchError {
                category: "wrong-branch".into(),
                detail: format!("clone branch is {branch}; want {want}"),
            });
        }
        Ok((checker, commit))
    }

    fn tips(&self, cfg: &ProxyForkConfig, path: &Path, branches: &[String]) -> Option<Tips> {
        if branches.is_empty() {
            return None;
        }
        let timeout = Duration::from_secs(cfg.git_timeout_s);
        let up_out = (self.git)(path, &["ls-remote", "upstream", "refs/heads/main"], timeout).ok()?;
        let up_sha = up_out.split_whitespace().next()?.to_owned();
        let ref_args: Vec<String> = branches.iter().map(|b| format!("refs/heads/{b}")).collect();
        let mut args: Vec<&str> = Vec::with_capacity(ref_args.len() + 2);
        args.push("ls-remote");
        args.push("origin");
        for r in &ref_args {
            args.push(r.as_str());
        }
        let br_out = (self.git)(path, &args, timeout).ok()?;
        let mut found = BTreeMap::new();
        for line in br_out.lines() {
            if let Some((sha, refname)) = line.split_once('\t') {
                if let Some(b) = refname.strip_prefix("refs/heads/") {
                    found.insert(b.to_owned(), sha.trim().to_owned());
                }
            }
        }
        let want_set: BTreeSet<&str> = branches.iter().map(String::as_str).collect();
        let got_set: BTreeSet<&str> = found.keys().map(String::as_str).collect();
        if want_set != got_set {
            return None;
        }
        Some(Tips {
            upstream: up_sha,
            branches: found,
        })
    }

    fn unmoved(
        cfg: &ProxyForkConfig,
        state: &Map<String, Value>,
        commit: &str,
        tips: Option<&Tips>,
        now: f64,
    ) -> bool {
        let Some(tips) = tips else { return false };
        let Some(run) = state.get("last_run").and_then(Value::as_object) else {
            return false;
        };
        let overall = run.get("overall").and_then(Value::as_str).unwrap_or("");
        if overall != "CLEAN" && overall != "DEBT" {
            return false;
        }
        if state
            .get("pending_fingerprint")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
        {
            return false;
        }
        let Some(ran) = parse_iso_epoch(run.get("finished_at").and_then(Value::as_str)) else {
            return false;
        };
        if now - ran >= cfg.max_skip_s {
            return false;
        }
        let checker = run.get("checker").and_then(Value::as_object);
        let prev_commit = checker.and_then(|c| c.get("commit")).and_then(Value::as_str);
        let prev_up = checker.and_then(|c| c.get("upstream")).and_then(Value::as_str);
        if prev_commit != Some(commit) || prev_up != Some(tips.upstream.as_str()) {
            return false;
        }
        let mut judged = BTreeMap::new();
        if let Some(arr) = run.get("results").and_then(Value::as_array) {
            for r in arr {
                if let (Some(b), Some(t)) = (
                    r.get("branch").and_then(Value::as_str),
                    r.get("branch_tip").and_then(Value::as_str),
                ) {
                    judged.insert(b.to_owned(), t.to_owned());
                }
            }
        }
        judged == tips.branches
    }

    fn remotes(&self, cfg: &ProxyForkConfig, path: &Path) -> Result<(String, String), WatchError> {
        let timeout = Duration::from_secs(cfg.git_timeout_s);
        let origin = (self.git)(path, &["remote", "get-url", "origin"], timeout)?
            .trim()
            .to_owned();
        let upstream = (self.git)(path, &["remote", "get-url", "upstream"], timeout)?
            .trim()
            .to_owned();
        Ok((origin, upstream))
    }

    fn job_argv(checker: &str, cache: &str, origin: &str, upstream: &str) -> Vec<String> {
        vec![
            "sh".into(),
            "-c".into(),
            JOB.into(),
            "proxyfork".into(),
            checker.into(),
            cache.into(),
            origin.into(),
            upstream.into(),
        ]
    }

    pub fn unit_argv(cfg: &ProxyForkConfig, path: &Path) -> Vec<String> {
        if cfg.unit.is_empty() {
            return vec!["env".into(), "GOWORK=off".into()];
        }
        let timeout_s = cfg.check_timeout_s.to_string();
        let dir_s = path.to_string_lossy();
        cfg.unit
            .iter()
            .map(|w| w.replace("{timeout}", &timeout_s).replace("{dir}", &dir_s))
            .collect()
    }

    pub fn fab_argv(cfg: &ProxyForkConfig, path: &Path, commit: &str) -> Vec<String> {
        let wall_min = cfg.check_timeout_s.div_ceil(60).max(1).to_string();
        let dir_s = path.to_string_lossy();
        let mut argv: Vec<String> = cfg
            .fab
            .iter()
            .map(|w| {
                w.replace("{wall_min}", &wall_min)
                    .replace("{dir}", &dir_s)
                    .replace("{commit}", commit)
            })
            .collect();
        if let Some(first) = argv.first_mut() {
            *first = resolve_command(first);
        }
        argv
    }

    fn run_checker(
        &self,
        cfg: &ProxyForkConfig,
        path: &Path,
        checker: &str,
        commit: &str,
    ) -> (ReportData, Map<String, Value>) {
        let (origin, upstream) = match self.remotes(cfg, path) {
            Ok(r) => r,
            Err(e) => {
                return (
                    ReportData::error(e.category, e.detail, None, Some(commit.to_owned())),
                    Map::new(),
                );
            }
        };
        let timeout = Duration::from_secs(cfg.check_timeout_s);
        let mut cost = Map::new();
        let mut got: Option<RunResult> = None;
        let mut frame = None;
        let mut why: Option<String> = None;
        let mut ran = false;

        if !cfg.fab.is_empty() {
            let mut argv = Self::fab_argv(cfg, path, commit);
            argv.extend(Self::job_argv(checker, "", &origin, &upstream));
            match (self.run)(&argv, timeout + Duration::from_secs(600), path) {
                Ok(res) => {
                    frame = framed(&res.out);
                    let fj = fab_job(&res.out);
                    ran = fj.ran;
                    cost.insert("where".into(), json!("fab"));
                    if let Some(j) = fj.job {
                        cost.insert("job".into(), json!(j));
                    }
                    if let Some(cpu) = fj.cpu_s {
                        cost.insert("node_cpu_s".into(), json!(cpu));
                    }
                    cost.insert("wall_s".into(), json!(res.wall_s));
                    if frame.is_none() {
                        let tail = safe_detail(&format!("{}\n{}", res.out, res.err), 300);
                        why = Some(format!(
                            "fab {} no checker (rc {:?}): {tail}",
                            if ran { "ran the job but it began" } else { "ran" },
                            res.rc
                        ));
                    }
                    got = Some(res);
                }
                Err(e) => {
                    why = Some(format!("fab could not start: {e}"));
                }
            }
        }

        if frame.is_none() && !ran && (cfg.fab.is_empty() || cfg.hub_fallback) {
            let mut argv = Self::unit_argv(cfg, path);
            let cache_s = self.cache_dir().to_string_lossy().into_owned();
            argv.extend(Self::job_argv(checker, &cache_s, &origin, &upstream));
            match (self.run)(&argv, timeout + Duration::from_secs(60), path) {
                Ok(res) => {
                    frame = framed(&res.out);
                    cost.clear();
                    cost.insert("where".into(), json!("hub"));
                    cost.insert("wall_s".into(), json!(res.wall_s));
                    if let Some(ref w) = why {
                        cost.insert("fab_refused".into(), json!(w));
                    }
                    if res.timed_out {
                        return (
                            ReportData::error(
                                "checker-timeout",
                                format!("checker exceeded {}s", cfg.check_timeout_s),
                                None,
                                Some(commit.to_owned()),
                            ),
                            cost,
                        );
                    }
                    got = Some(res);
                }
                Err(e) => {
                    return (
                        ReportData::error(
                            "checker-launch",
                            format!("checker could not start: {e}"),
                            None,
                            Some(commit.to_owned()),
                        ),
                        cost,
                    );
                }
            }
        }

        let Some(fr) = frame else {
            let detail = why.unwrap_or_else(|| {
                let err = got.as_ref().map(|g| g.err.as_str()).unwrap_or("");
                format!("checker never began: {}", safe_detail(err, 300))
            });
            return (
                ReportData::error("checker-launch", detail, None, Some(commit.to_owned())),
                cost,
            );
        };
        cost.insert("built".into(), json!(fr.built));
        if let Some(ref k) = fr.key {
            cost.insert("key".into(), json!(k));
        }
        let Some(rc) = fr.rc else {
            return (
                ReportData::error(
                    "checker-timeout",
                    format!("checker ended without its exit (killed or past {}s)", cfg.check_timeout_s),
                    None,
                    Some(commit.to_owned()),
                ),
                cost,
            );
        };
        match parse_checker(&fr.out, rc) {
            Ok(rows) => (ReportData::success(rows, rc, commit.to_owned()), cost),
            Err(e) => {
                let mut detail = e.detail;
                if let Some(stderr) = got.as_ref().map(|g| safe_detail(&g.err, 300)).filter(|s| !s.is_empty()) {
                    detail.push_str("; stderr: ");
                    detail.push_str(&stderr);
                }
                (
                    ReportData::error(e.category, detail, Some(rc), Some(commit.to_owned())),
                    cost,
                )
            }
        }
    }

    fn decide_and_post(
        &self,
        cfg: &ProxyForkConfig,
        mut state: Map<String, Value>,
        data: ReportData,
        started: &str,
        finished_at: f64,
        mut cost: Map<String, Value>,
    ) -> Map<String, Value> {
        let fp = fingerprint(&data.report);
        let announced = state
            .get("announced_fingerprint")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let prev_pending = state
            .get("pending_fingerprint")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let prev_decision = state
            .get("pending_decision")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let decision = if prev_pending.as_deref() == Some(fp.as_str())
            && matches!(prev_decision.as_deref(), Some("FIRST" | "CHANGED" | "FORCED"))
        {
            prev_decision.unwrap_or_else(|| "FIRST".into())
        } else if announced.is_none() {
            "FIRST".into()
        } else if announced.as_deref() != Some(fp.as_str()) {
            "CHANGED".into()
        } else {
            "UNCHANGED".into()
        };

        let attempt = if prev_pending.as_deref() == Some(fp.as_str()) {
            state
                .get("pending_started")
                .and_then(Value::as_str)
                .map(str::to_owned)
        } else {
            None
        }
        .unwrap_or_else(|| started.to_owned());

        let mut outcome = "SKIPPED";
        let mut post_error: Option<String> = None;
        let mut next_announced = announced;
        let mut next_pending: Option<(String, String, String)> = None;

        if decision != "UNCHANGED" {
            let state_s = self.state_path().to_string_lossy().into_owned();
            let line = report_line(&data.report, Some(&decision), Some(&state_s));
            let key = format!("{SENDER}/{fp}/{attempt}");
            match (self.post)(&cfg.alerts_room, &line, &key) {
                Ok(()) => {
                    outcome = "POSTED";
                    next_announced = Some(fp);
                }
                Err(e) => {
                    outcome = "FAILED";
                    post_error = Some(safe_detail(&e, 300));
                    next_pending = Some((fp, decision.clone(), attempt));
                }
            }
        }

        cost.insert("by".into(), json!("fleetd kernel"));
        state.insert("schema".into(), json!(1));
        state.insert(
            "last_run".into(),
            json!({
                "started_at": started,
                "finished_at": format_utc(finished_at),
                "overall": data.report.overall,
                "checker": {
                    "exit": data.checker_exit,
                    "commit": data.checker_commit,
                    "upstream": data.upstream,
                },
                "results": data.report.results,
                "error_category": data.report.error_category,
                "error_detail": data.error_detail,
                "post": {
                    "decision": decision,
                    "outcome": outcome,
                    "error": post_error,
                },
                "runner": Value::Object(cost),
            }),
        );
        state.remove("last_check");
        match next_announced {
            Some(a) => {
                state.insert("announced_fingerprint".into(), json!(a));
            }
            None => {
                state.remove("announced_fingerprint");
            }
        }
        match next_pending {
            Some((pfp, pdec, pstart)) => {
                state.insert("pending_fingerprint".into(), json!(pfp));
                state.insert("pending_decision".into(), json!(pdec));
                state.insert("pending_started".into(), json!(pstart));
            }
            None => {
                state.remove("pending_fingerprint");
                state.remove("pending_decision");
                state.remove("pending_started");
            }
        }
        state
    }

    /// Exclusive check / decide / post / atomic write transaction under `<state>.lock`.
    pub fn check_once(&self, now: f64) -> Result<Map<String, Value>, String> {
        let cfg = ProxyForkConfig::from_setting(&self.setting);
        let state_path = self.state_path();
        if let Some(parent) = state_path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
        }
        let lock_path = PathBuf::from(format!("{}.lock", state_path.display()));
        let _guard = LockGuard::try_exclusive(&lock_path)
            .map_err(|e| format!("lock {}: {e}", lock_path.display()))?;

        let started = format_utc(now);
        let mut state = self.read_state();
        let clone = self.clone_dir(&cfg);

        let (data, cost) = match self.inspect_clone(&cfg, &clone) {
            Err(e) => (ReportData::error(e.category, e.detail, None, None), Map::new()),
            Ok((checker, commit)) => {
                let branches: Vec<String> = state
                    .get("last_run")
                    .and_then(Value::as_object)
                    .and_then(|r| r.get("results"))
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(|row| row.get("branch").and_then(Value::as_str).map(str::to_owned))
                    .collect();
                let tips = self.tips(&cfg, &clone, &branches);
                if Self::unmoved(&cfg, &state, &commit, tips.as_ref(), now) {
                    if let Some(t) = tips {
                        state.insert(
                            "last_check".into(),
                            json!({
                                "at": started,
                                "skipped": true,
                                "checker_commit": commit,
                                "upstream": t.upstream,
                                "why": "tips unmoved since the last report",
                            }),
                        );
                        self.write_state(&state)?;
                        return Ok(state);
                    }
                }
                state.insert(
                    "last_check".into(),
                    json!({
                        "at": started,
                        "running": true,
                        "checker_commit": commit,
                    }),
                );
                self.write_state(&state)?;
                self.run_checker(&cfg, &clone, &checker, &commit)
            }
        };

        let next = self.decide_and_post(&cfg, state, data, &started, now, cost);
        self.write_state(&next)?;
        Ok(next)
    }
}

struct ProxyForkTick {
    watch: ForkWatch,
    setting: Setting,
}

fn look_duration(setting: &Setting) -> Duration {
    let raw = setting(LOOK_S_KEY)
        .as_f64()
        .filter(|v| v.is_finite())
        .unwrap_or(DEFAULT_LOOK_S);
    safe_duration_secs(raw.clamp(MIN_LOOK_S, MAX_LOOK_S))
}

impl Body for ProxyForkTick {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        ctx.wake_in(look_duration(&self.setting));
        let now = UtcTimestamp::from_system_time(ctx.now)
            .map(UtcTimestamp::as_unix_f64)
            .unwrap_or(0.0);
        if self.watch.tick(now) {
            Outcome::Changed
        } else {
            Outcome::Unchanged
        }
    }
}

/// Mount `timer:kernel:tick:proxyfork` on duty 5's clock with live defaults.
pub fn mount(
    bones: &Bones,
    global: PathBuf,
    setting: Setting,
    post: Post,
) -> Result<(), String> {
    mount_with(
        bones,
        global,
        setting,
        post,
        Arc::new(live_run),
        Arc::new(live_git),
    )
}

/// Mount `timer:kernel:tick:proxyfork` on duty 5's clock with injected seams for testing.
pub fn mount_with(
    bones: &Bones,
    global: PathBuf,
    setting: Setting,
    post: Post,
    run: RunFn,
    git: GitFn,
) -> Result<(), String> {
    let due_in = Some(look_duration(&setting));
    let watch = ForkWatch::new(global, Arc::clone(&setting), post, run, git);
    bones
        .mount(
            TICK,
            Mount {
                inputs: Vec::new(),
                due_in,
                at_start: false,
                doc: "proxy fork upstream-debt check on its own worker thread (fleetd/bones/proxyfork.py)".into(),
                body: Box::new(ProxyForkTick { watch, setting }),
            },
        )
        .map_err(|e| format!("duty 13 proxyfork: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn tmp_dir(tag: &str) -> PathBuf {
        let nanos = UtcTimestamp::now()
            .map(|t| t.unix_parts())
            .map(|(s, n)| format!("{s}-{n}"))
            .unwrap_or_else(|| "0".into());
        let dir = std::env::temp_dir().join(format!(
            "g5-proxyfork-{tag}-{}-{nanos}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn settings_map(entries: Vec<(&str, Value)>) -> Setting {
        let map: BTreeMap<String, Value> = entries
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v))
            .collect();
        Arc::new(move |k: &str| map.get(k).cloned().unwrap_or(Value::Null))
    }

    fn clean_framed_output() -> String {
        let row = json!({
            "schema": 1,
            "branch": "fix/a",
            "branch_tip": "bbbb1111bbbb1111",
            "upstream_tip": "aaaa0000aaaa0000",
            "status": "CLEAN",
            "conflict_files": [],
            "failing_packages": [],
            "test_targets": ["./pkg/..."]
        });
        format!("fab: id=job_1\n@@proxyfork begin key=k1 built=0\n{row}\n@@proxyfork end rc=0\nfabd-node: exit=0 cpu_s=3.2\n")
    }

    fn stub_git_for(branch: &str, commit: &str) -> GitFn {
        let branch = branch.to_owned();
        let commit = commit.to_owned();
        Arc::new(move |_path, args, _timeout| {
            match args.first().copied() {
                Some("status") => Ok(format!("# branch.oid {commit}\n# branch.head {branch}\n")),
                Some("remote") => Ok("https://example.invalid/repo.git\n".into()),
                Some("ls-remote") if args.get(1) == Some(&"upstream") => {
                    Ok("aaaa0000aaaa0000\trefs/heads/main\n".into())
                }
                Some("ls-remote") => Ok("bbbb1111bbbb1111\trefs/heads/fix/a\n".into()),
                _ => Ok(String::new()),
            }
        })
    }

    #[test]
    fn config_reads_all_eleven_proxyfork_settings_and_clamps_bounds() {
        let s = settings_map(vec![
            (ENABLED_KEY, json!(false)),
            (LOOK_S_KEY, json!(120)),
            (EVERY_S_KEY, json!(7200)),
            (MAX_SKIP_S_KEY, json!(14400)),
            (CHECK_TIMEOUT_S_KEY, json!(900)),
            (GIT_TIMEOUT_S_KEY, json!(15)),
            (CLONE_DIR_KEY, json!("/custom/clone")),
            (CHECKER_KEY, json!("custom-upstream-check")),
            (UNIT_KEY, json!(["env", "TIMEOUT={timeout}", "DIR={dir}"])),
            (FAB_KEY, json!(["/bin/fab", "--wall-min", "{wall_min}", "{dir}", "{commit}"])),
            (HUB_FALLBACK_KEY, json!(false)),
        ]);
        let cfg = ProxyForkConfig::from_setting(&s);
        assert!(!cfg.enabled);
        assert_eq!(cfg.look_s, 120.0);
        assert_eq!(cfg.every_s, 7200.0);
        assert_eq!(cfg.max_skip_s, 14400.0);
        assert_eq!(cfg.check_timeout_s, 900);
        assert_eq!(cfg.git_timeout_s, 15);
        assert_eq!(cfg.clone_dir, "/custom/clone");
        assert_eq!(cfg.checker, "custom-upstream-check");
        assert!(!cfg.hub_fallback);

        let unit = ForkWatch::unit_argv(&cfg, Path::new("/repo"));
        assert_eq!(unit, vec!["env", "TIMEOUT=900", "DIR=/repo"]);
        let fab = ForkWatch::fab_argv(&cfg, Path::new("/repo"), "deadbeef");
        assert_eq!(fab, vec!["/bin/fab", "--wall-min", "15", "/repo", "deadbeef"]);
    }

    #[test]
    fn enabled_and_every_s_gate_due_checks_and_clone_dir_checker_git_timeout_apply() {
        let root = tmp_dir("flow");
        let custom_clone = root.join("my-clone");
        std::fs::create_dir_all(custom_clone.join("cmd/myfork-upstream-check")).unwrap();

        let git_timeouts = Arc::new(Mutex::new(Vec::<u64>::new()));
        let git_timeouts_c = Arc::clone(&git_timeouts);
        let base_git = stub_git_for("myfork/upstream-tracking", "cccc2222cccc2222");
        let git: GitFn = Arc::new(move |p, args, timeout| {
            git_timeouts_c.lock().unwrap().push(timeout.as_secs());
            base_git(p, args, timeout)
        });

        let posted = Arc::new(Mutex::new(Vec::<(String, String, String)>::new()));
        let posted_c = Arc::clone(&posted);
        let post: Post = Arc::new(move |room, text, key| {
            posted_c
                .lock()
                .unwrap()
                .push((room.into(), text.into(), key.into()));
            Ok(())
        });

        let runs = Arc::new(AtomicUsize::new(0));
        let runs_c = Arc::clone(&runs);
        let run: RunFn = Arc::new(move |argv, timeout, _cwd| {
            runs_c.fetch_add(1, Ordering::SeqCst);
            assert_eq!(argv[0], "/usr/bin/fake-fab");
            assert_eq!(timeout, Duration::from_secs(600 + 600));
            Ok(RunResult {
                rc: Some(0),
                out: clean_framed_output(),
                err: String::new(),
                wall_s: 1.5,
                timed_out: false,
            })
        });

        // Disabled: never due.
        let s_off = settings_map(vec![(ENABLED_KEY, json!(false))]);
        let watch_off = ForkWatch::new(root.clone(), Arc::clone(&s_off), Arc::clone(&post), Arc::clone(&run), Arc::clone(&git));
        assert!(!watch_off.is_due(&ProxyForkConfig::from_setting(&s_off), 1_700_000_000.0));

        // Enabled with custom clone_dir, checker, git_timeout_s, check_timeout_s, every_s, max_skip_s.
        let s_on = settings_map(vec![
            (ENABLED_KEY, json!(true)),
            (EVERY_S_KEY, json!(3600)),
            (MAX_SKIP_S_KEY, json!(7200)),
            (CHECK_TIMEOUT_S_KEY, json!(600)),
            (GIT_TIMEOUT_S_KEY, json!(12)),
            (CLONE_DIR_KEY, json!(custom_clone.to_string_lossy())),
            (CHECKER_KEY, json!("myfork-upstream-check")),
            (FAB_KEY, json!(["/usr/bin/fake-fab", "--wall-min", "{wall_min}"])),
        ]);
        let watch = ForkWatch::new(root.clone(), Arc::clone(&s_on), Arc::clone(&post), Arc::clone(&run), git);
        let cfg = ProxyForkConfig::from_setting(&s_on);
        let t0 = 1_700_000_000.0;
        assert!(watch.is_due(&cfg, t0));
        let st1 = watch.check_once(t0).unwrap();
        assert_eq!(st1["last_run"]["overall"], json!("CLEAN"));
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        assert_eq!(posted.lock().unwrap().len(), 1);
        assert!(git_timeouts.lock().unwrap().iter().all(|&s| s == 12));

        // Inside every_s: not due.
        assert!(!watch.is_due(&cfg, t0 + 1800.0));
        // Past every_s, inside max_skip_s with unmoved tips: skipped without invoking checker.
        assert!(watch.is_due(&cfg, t0 + 4000.0));
        let st2 = watch.check_once(t0 + 4000.0).unwrap();
        assert_eq!(st2["last_check"]["skipped"], json!(true));
        assert_eq!(runs.load(Ordering::SeqCst), 1);

        // Past max_skip_s: checker runs again even with unmoved tips.
        let st3 = watch.check_once(t0 + 8000.0).unwrap();
        assert_eq!(st3["last_run"]["overall"], json!("CLEAN"));
        assert_eq!(runs.load(Ordering::SeqCst), 2);
        // Unchanged fingerprint posts nothing a second time.
        assert_eq!(posted.lock().unwrap().len(), 1);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn hub_fallback_uses_unit_when_fab_refuses_and_errors_when_hub_fallback_off() {
        let root = tmp_dir("fallback");
        let clone = root.join("proxy-fork/CLIProxyAPI");
        std::fs::create_dir_all(clone.join("cmd/helm-upstream-check")).unwrap();
        let git = stub_git_for("helm/upstream-tracking", "dddd3333dddd3333");
        let post: Post = Arc::new(|_, _, _| Ok(()));

        // Fab fails to start; hub_fallback=false records checker-launch error.
        let run_fail_fab: RunFn = Arc::new(|argv, _, _| {
            if argv[0].contains("fake-fab") {
                Err("fab missing".into())
            } else {
                assert_eq!(argv[0], "/bin/hub-unit");
                Ok(RunResult {
                    rc: Some(0),
                    out: clean_framed_output(),
                    err: String::new(),
                    wall_s: 2.0,
                    timed_out: false,
                })
            }
        });
        let s_no_fb = settings_map(vec![
            (FAB_KEY, json!(["/bin/fake-fab"])),
            (UNIT_KEY, json!(["/bin/hub-unit", "{timeout}", "{dir}"])),
            (HUB_FALLBACK_KEY, json!(false)),
        ]);
        let w_no_fb = ForkWatch::new(root.clone(), s_no_fb, Arc::clone(&post), Arc::clone(&run_fail_fab), Arc::clone(&git));
        let st = w_no_fb.check_once(1_700_000_000.0).unwrap();
        assert_eq!(st["last_run"]["overall"], json!("ERROR"));
        assert_eq!(st["last_run"]["error_category"], json!("checker-launch"));

        // hub_fallback=true falls back to bones.proxyfork.unit and succeeds.
        let s_fb = settings_map(vec![
            (FAB_KEY, json!(["/bin/fake-fab"])),
            (UNIT_KEY, json!(["/bin/hub-unit", "{timeout}", "{dir}"])),
            (HUB_FALLBACK_KEY, json!(true)),
        ]);
        let w_fb = ForkWatch::new(root.clone(), s_fb, post, run_fail_fab, git);
        let st_ok = w_fb.check_once(1_700_010_000.0).unwrap();
        assert_eq!(st_ok["last_run"]["overall"], json!("CLEAN"));
        assert_eq!(st_ok["last_run"]["runner"]["where"], json!("hub"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn mount_arms_look_s_cadence_on_bones_clock() {
        let root = tmp_dir("mount");
        let s = settings_map(vec![
            (ENABLED_KEY, json!(false)),
            (LOOK_S_KEY, json!(180)),
        ]);
        let bones = Bones::start(&root).unwrap();
        mount_with(
            &bones,
            root.clone(),
            s,
            Arc::new(|_, _, _| Ok(())),
            Arc::new(|_, _, _| Ok(RunResult::default())),
            Arc::new(|_, _, _| Ok(String::new())),
        )
        .unwrap();
        bones.ask(TICK).unwrap();
        while !bones.job(TICK).is_some_and(|j| j.runs >= 1) {
            std::hint::spin_loop();
        }
        bones.stop();
        let _ = std::fs::remove_dir_all(&root);
    }
}
