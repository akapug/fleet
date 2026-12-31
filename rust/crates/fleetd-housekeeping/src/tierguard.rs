//! A unit `systemd-run` started with no name lands in the user manager's default slice,
//! `app.slice` (the desktop). This sweep moves that unit's processes into one
//! scope under a capped ancestor in `agents-tools.slice`. The manager call is the `run`
//! argument: the tooth records it and never makes it.
//!
//! A move does not transfer memory already charged. The lines are a limit on what may be
//! charged in the destination from then on.
//!
//! The inotify watch is not this sweep. The 5s sweep is the backstop, and it is the
//! look the tooth calls.

use fleetd_store::settings::val;
use serde_json::{json, Value as SerdeValue};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

const PIECE: &str = "slice-limits";
const TO_SLICE: &str = "agents-tools.slice";
/// Seconds between two full looks at `app.slice`, the backstop to the inotify watch.
pub const SWEEP_S: f64 = 5.0;
/// Seconds between two writes of a status in which only the time moved: its sign of life.
const STATUS_KEEP_S: f64 = 60.0;
/// Unit-name prefix for escaped processes moved into `agents-tools.slice` (matches Go `ownkey.MovedScope`).
const UNIT_PREFIX: &str = "fleet-escape-";
const ENV_PIDS: usize = 3;
const FREEZE_WAIT: Duration = Duration::from_millis(50);
const MOVE_WAIT: Duration = Duration::from_millis(500);
const STALE: [&str; 2] = ["No such process", "already loaded"];

pub type SettingsRef = Arc<dyn Fn(&str) -> Option<fleetd_store::settings::val::Value> + Send + Sync>;

/// One look at the desktop slice.
pub struct Guard {
    settings: SettingsRef,
    global_dir: PathBuf,
    manager: PathBuf,
    proc_root: PathBuf,
    moved: u64,
    /// Named scopes judged clean, so a later look with the same processes does not re-read them.
    clean: BTreeMap<String, (u64, u64, BTreeSet<u32>)>,
    rounds: BTreeMap<String, u32>,
    /// Cleared when this systemd turns down OOMPolicy for a scope (before 253).
    window_outlives_oom: bool,
    started: f64,
    /// The status on the disk: units moved by then, and when it was written.
    wrote: Option<(u64, f64)>,
}

impl Guard {
    pub fn new(
        settings: SettingsRef,
        global_dir: impl Into<PathBuf>,
        manager: impl Into<PathBuf>,
        proc_root: impl Into<PathBuf>,
    ) -> Self {
        Self {
            settings,
            global_dir: global_dir.into(),
            manager: manager.into(),
            proc_root: proc_root.into(),
            moved: 0,
            clean: BTreeMap::new(),
            rounds: BTreeMap::new(),
            window_outlives_oom: true,
            started: crate::unix_now_f64(),
            wrote: None,
        }
    }

    pub(crate) fn matches_roots(&self, manager: &Path, proc_root: &Path) -> bool {
        self.manager == manager && self.proc_root == proc_root
    }

    pub(crate) fn set_settings(&mut self, settings: SettingsRef) {
        self.settings = settings;
    }

    #[cfg(test)]
    pub(crate) fn clean_len(&self) -> usize {
        self.clean.len()
    }

    /// How many units this look moved.
    pub fn sweep(&mut self, run: &mut dyn FnMut(&[String]) -> (i32, String)) -> u32 {
        if self.piece_off().is_some() {
            return 0;
        }
        let watched_dir = self.watched_dir();
        let names = match fs::read_dir(&watched_dir) {
            Ok(rd) => rd
                .flatten()
                .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect::<Vec<_>>(),
            Err(_) => return 0,
        };
        const AGENT_ENV: &[&str] = &["FLEET_CHAT_NAME", "CLAUDECODE"];
        let prefixes = self.prefixes();
        let marks: BTreeSet<String> = AGENT_ENV.iter().map(|s| (*s).to_owned()).collect();
        let live: BTreeSet<&str> = names.iter().map(String::as_str).collect();
        self.clean.retain(|name, _| live.contains(name.as_str()));
        self.rounds.retain(|name, _| live.contains(name.as_str()));
        let mut got = 0u32;
        for name in &names {
            if self.wanted_with(name, &watched_dir, &prefixes, &marks) && self.adopt(name, run) == Some(true) {
                got += 1;
            }
        }
        got
    }

    /// Units moved across looks.
    pub fn moved(&self) -> u64 {
        self.moved
    }

    pub fn watched(&self) -> Option<PathBuf> {
        let dir = self.watched_dir();
        dir.is_dir().then_some(dir)
    }

    pub fn save(&mut self) {
        let now = crate::unix_now_f64();
        if self.wrote.is_some_and(|(moved, at)| moved == self.moved && (0.0..STATUS_KEEP_S).contains(&(now - at))) {
            return;
        }
        let doc = json!({
            "moved": self.moved,
            "from": "app.slice",
            "to": TO_SLICE,
            "last_pass": now,
            "since": self.started,
            "every": SWEEP_S,
        });
        let dir = self.global_dir.join(".state");
        let Ok(body) = fleetd_infra::json::encode(&doc) else { return };
        let mode = fleetd_infra::fs::ReplaceOptions { mode: 0o600 };
        if fs::create_dir_all(&dir).is_ok() && fleetd_infra::fs::replace_unsynced(&dir.join("tierguard.json"), &body, mode).is_ok() {
            self.wrote = Some((self.moved, now));
        }
    }

    fn watched_dir(&self) -> PathBuf {
        self.manager.join(slice_path("app.slice"))
    }

    pub fn from_fold(fold: &fleetd_store::SettingsDuty) -> SettingsRef {
        let product = Arc::new(fold.fold().get("fleet").cloned().expect("the fleet product is held"));
        Arc::new(move |key: &str| product.lookup(key, None).map(|(v, _)| v))
    }

    fn int(&self, key: &str) -> i64 {
        (self.settings)(key).and_then(|v| val::as_i64(&v)).unwrap_or(0)
    }

    /// Why the slice-limits piece is off, or None when it is installed.
    /// A missing document is installed. An unreadable one moves nothing.
    fn piece_off(&self) -> Option<String> {
        let path = self.global_dir.join("pieces").join("off.json");
        if !path.exists() {
            return None;
        }
        let text = match fs::read_to_string(&path) {
            Ok(t) => t,
            Err(_) => return Some("the pieces off document is unreadable; nothing moves".to_owned()),
        };
        let doc: SerdeValue = match serde_json::from_str(&text) {
            Ok(v) => v,
            Err(_) => return Some("the pieces off document is unreadable; nothing moves".to_owned()),
        };
        let Some(obj) = doc.as_object() else {
            return Some("the pieces off document is unreadable; nothing moves".to_owned());
        };
        if obj.contains_key(PIECE) {
            Some(format!("the {PIECE} piece is uninstalled; nothing moves"))
        } else {
            None
        }
    }

    fn prefixes(&self) -> Vec<String> {
        const PREFIXES: &[&str] = &["run-"];
        PREFIXES.iter().map(|p| (*p).to_owned()).collect()
    }

    fn wanted_with(
        &mut self,
        name: &str,
        watched_dir: &Path,
        prefixes: &[String],
        marks: &BTreeSet<String>,
    ) -> bool {
        if !is_unit(name) {
            return false;
        }
        if prefixes.iter().any(|p| name.starts_with(p)) {
            return true;
        }
        name.ends_with(".scope") && self.marked_with(name, watched_dir, marks)
    }

    /// A named scope whose first processes carry `tierguard.agent_env`. A service is the
    /// manager's child and is never judged this way.
    fn marked_with(&mut self, name: &str, watched_dir: &Path, marks: &BTreeSet<String>) -> bool {
        let path = watched_dir.join(name);
        let pids = members(&path);
        if marks.is_empty() || pids.is_empty() {
            return false;
        }
        let Ok(meta) = fs::metadata(&path) else { return false };
        let identity = (meta.dev(), meta.ino(), pids.iter().copied().collect::<BTreeSet<_>>());
        if self.clean.get(name) == Some(&identity) {
            return false;
        }
        let mut readable = true;
        for pid in pids.iter().take(ENV_PIDS) {
            let env_path = self.proc_root.join(pid.to_string()).join("environ");
            let bytes = match fs::read(&env_path) {
                Ok(b) => b,
                Err(_) => {
                    readable = false;
                    continue;
                }
            };
            let names = env_names(&bytes);
            if names.iter().any(|n| marks.contains(n)) {
                return true;
            }
        }
        if readable {
            self.clean.insert(name.to_owned(), identity);
        }
        false
    }

    /// True moved, false failed, None nothing to move.
    fn adopt(&mut self, name: &str, run: &mut dyn FnMut(&[String]) -> (i32, String)) -> Option<bool> {
        let path = self.watched_dir().join(name);
        let stem = format!("{UNIT_PREFIX}{}", name.rsplit_once('.').map(|(s, _)| s).unwrap_or(name));
        let to_slice = TO_SLICE;
        let mut result: Option<bool> = None;
        let frozen = freeze(&path, true);
        let max_rounds: u32 = 8;
        // The capped slice goes in the call that puts the first scope in it. Asked for alone it is an empty slice, and
        // the manager stopped 4 in 5 of them before the scope's call came: the unit stayed, and every look tried again.
        let parent = ancestor_name(&stem, to_slice);
        let mut lines = Some(carried(&path));
        for _ in 0..max_rounds {
            let pids = members(&path);
            if pids.is_empty() {
                break;
            }
            let n = self.rounds.get(name).copied().unwrap_or(0);
            self.rounds.insert(name.to_owned(), n + 1);
            let unit = if n == 0 { format!("{stem}.scope") } else { format!("{stem}-{}.scope", n + 1) };
            /// Globs of systemd scope names that carry the tool-call cgroup line.
            const TOOL_SCOPES: [&str; 2] = ["fleet-call-*.scope", "fleet-escape-run-*.scope"];
            let line = if is_tool_scope(&TOOL_SCOPES, &unit) {
                tool_props(self.int("box_weight.tool_memory_high_mb"), self.int("box_weight.tool_io_weight"))
            } else if self.window_outlives_oom {
                // An agent's window: systemd's default ends the whole scope, the agent with it, when the kernel ends one program
                // in it for want of memory.
                vec![("OOMPolicy".to_owned(), "s".to_owned(), "continue".to_owned())]
            } else {
                Vec::new()
            };
            let argv = adopt_argv(&unit, &pids, &parent, &line, lines.as_deref());
            let (rc, err) = run(&argv);
            // A slice that stands is refused by name when it is asked for again; the next round moves into it.
            if rc == 0 || err.contains("already loaded") {
                lines = None;
            }
            if rc == 0 {
                result = Some(true);
                gone(&path, &pids, MOVE_WAIT);
            } else if err.contains("OOMPolicy") {
                self.window_outlives_oom = false;
            } else if !STALE.iter().any(|w| err.contains(w)) {
                result = Some(result.unwrap_or(false));
                break;
            }
        }
        if frozen {
            freeze(&path, false);
        }
        if result == Some(true) {
            self.moved += 1;
        }
        result
    }
}

pub fn run_argv(argv: &[String]) -> (i32, String) {
    let mut cmd = Command::new(argv.first().map(String::as_str).unwrap_or(""));
    cmd.args(&argv[1..]).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::piped());
    match fleetd_infra::child::bounded(&mut cmd, None, Duration::from_secs(10)) {
        Ok(got) => (got.code().unwrap_or(1), tail(&got.err_text(), 300)),
        Err(e) => (1, e.to_string()),
    }
}

fn tail(s: &str, n: usize) -> String {
    if s.len() <= n {
        s.to_owned()
    } else {
        s[s.len() - n..].to_owned()
    }
}

fn is_unit(name: &str) -> bool {
    let Some((stem, kind)) = name.rsplit_once('.') else { return false };
    (kind == "scope" || kind == "service")
        && !stem.is_empty()
        && stem.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'_' | b'.' | b'\\' | b'-'))
}

fn slice_path(name: &str) -> String {
    let stem = name.strip_suffix(".slice").unwrap_or(name);
    let parts: Vec<&str> = stem.split('-').collect();
    (0..parts.len())
        .map(|i| format!("{}.slice", parts[..=i].join("-")))
        .collect::<Vec<_>>()
        .join("/")
}

fn members(path: &Path) -> Vec<u32> {
    let mut out = Vec::new();
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        for ent in rd.flatten() {
            let p = ent.path();
            if ent.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                stack.push(p);
                continue;
            }
            if ent.file_name() == std::ffi::OsStr::new("cgroup.procs") {
                if let Ok(text) = fs::read_to_string(&p) {
                    for word in text.split_whitespace() {
                        if let Ok(pid) = word.parse() {
                            out.push(pid);
                        }
                    }
                }
            }
        }
    }
    out
}

fn carried(path: &Path) -> Vec<(String, String, String)> {
    let mut props = Vec::new();
    if let Ok(text) = fs::read_to_string(path.join("cpu.max")) {
        let mut words = text.split_whitespace();
        if let (Some(quota), Some(period)) = (words.next(), words.next()) {
            if quota != "max" {
                if let (Ok(q), Ok(p)) = (quota.parse::<u64>(), period.parse::<u64>()) {
                    if let Some(per_sec) = q.checked_mul(1_000_000).and_then(|v| v.checked_div(p)) {
                        props.push(("CPUQuotaPerSecUSec".to_owned(), "t".to_owned(), per_sec.to_string()));
                        props.push(("CPUQuotaPeriodUSec".to_owned(), "t".to_owned(), period.to_owned()));
                    }
                }
            }
        }
    }
    if let Ok(text) = fs::read_to_string(path.join("memory.max")) {
        let cap = text.trim();
        if cap.bytes().all(|b| b.is_ascii_digit()) && !cap.is_empty() {
            props.push(("MemoryMax".to_owned(), "t".to_owned(), cap.to_owned()));
        }
    }
    props
}

fn freeze(path: &Path, on: bool) -> bool {
    if fs::write(path.join("cgroup.freeze"), if on { "1" } else { "0" }).is_err() {
        return false;
    }
    if !on {
        return true;
    }
    let end = Instant::now() + FREEZE_WAIT;
    while Instant::now() < end {
        if fs::read_to_string(path.join("cgroup.events")).ok().is_some_and(|t| t.contains("frozen 1")) {
            return true;
        }
        thread::sleep(Duration::from_millis(1));
    }
    true
}

fn gone(path: &Path, pids: &[u32], wait: Duration) {
    let want: BTreeSet<u32> = pids.iter().copied().collect();
    let end = Instant::now() + wait;
    while Instant::now() < end {
        let have: BTreeSet<u32> = members(path).into_iter().collect();
        if want.is_disjoint(&have) {
            return;
        }
        thread::sleep(Duration::from_millis(2));
    }
}

fn env_names(bytes: &[u8]) -> Vec<String> {
    bytes
        .split(|b| *b == 0)
        .filter(|v| !v.is_empty())
        .map(|v| {
            let name = v.split(|b| *b == b'=').next().unwrap_or(v);
            String::from_utf8_lossy(name).into_owned()
        })
        .collect()
}

fn ancestor_name(stem: &str, to_slice: &str) -> String {
    let component = stem.replace('-', "\\x2d");
    let parent = if to_slice == "-.slice" {
        String::new()
    } else {
        format!("{}-", to_slice.trim_end_matches(".slice"))
    };
    format!("{parent}{component}.slice")
}

fn bus_head(method: &str, signature: &str) -> Vec<String> {
    ["busctl", "--user", "--timeout=5", "call", "org.freedesktop.systemd1", "/org/freedesktop/systemd1", "org.freedesktop.systemd1.Manager", method, signature]
        .into_iter()
        .map(str::to_owned)
        .collect()
}

fn push_one(argv: &mut Vec<String>, name: &str, sig: &str, value: &str) {
    argv.push(name.to_owned());
    argv.push(sig.to_owned());
    argv.push(value.to_owned());
}

/// One call: the scope `unit` over `pids` in the slice `parent`, and, with `slice_lines`, that slice made by the same call.
fn adopt_argv(
    unit: &str,
    pids: &[u32],
    parent: &str,
    props: &[(String, String, String)],
    slice_lines: Option<&[(String, String, String)]>,
) -> Vec<String> {
    let mut argv = bus_head("StartTransientUnit", "ssa(sv)a(sa(sv))");
    argv.push(unit.to_owned());
    argv.push("fail".to_owned());
    argv.push((3 + props.len()).to_string());
    argv.push("PIDs".to_owned());
    argv.push("au".to_owned());
    argv.push(pids.len().to_string());
    for pid in pids {
        argv.push(pid.to_string());
    }
    push_one(&mut argv, "Slice", "s", parent);
    push_one(&mut argv, "CollectMode", "s", "inactive-or-failed");
    for (name, sig, value) in props {
        push_one(&mut argv, name, sig, value);
    }
    let Some(slice_lines) = slice_lines else {
        argv.push("0".to_owned());
        return argv;
    };
    argv.extend(["1".to_owned(), parent.to_owned(), (1 + slice_lines.len()).to_string()]);
    push_one(&mut argv, "CollectMode", "s", "inactive-or-failed");
    for (name, sig, value) in slice_lines {
        push_one(&mut argv, name, sig, value);
    }
    argv
}

fn is_tool_scope(globs: &[&str], name: &str) -> bool {
    globs.iter().any(|g| glob_one(g, name))
}

fn glob_one(pat: &str, name: &str) -> bool {
    let Some((pre, suf)) = pat.split_once('*') else { return pat == name };
    name.starts_with(pre) && name.len() >= pre.len() + suf.len() && name[pre.len()..].ends_with(suf)
}

fn tool_props(memory_high_mb: i64, io_weight: i64) -> Vec<(String, String, String)> {
    let mut props = Vec::new();
    if memory_high_mb > 0 {
        props.push(("MemoryHigh".to_owned(), "t".to_owned(), (memory_high_mb as u64 * 1_048_576).to_string()));
    }
    if io_weight > 0 {
        props.push(("IOWeight".to_owned(), "t".to_owned(), io_weight.to_string()));
    }
    props
}
