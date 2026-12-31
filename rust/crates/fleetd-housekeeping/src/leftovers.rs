//! Four patterns over one `/proc` read and the pane host's held list:
//! - `hung-stdin`: a seat's background task blocked in `read(0)` on a socket stdin with an empty
//!   output file for `bones.leftovers.hung_stdin_s` (`act: "stop"`).
//! - `orphan-script`: an init- or systemd-parented process in a gone session's scratchpad for
//!   `bones.leftovers.orphan_s` (`act: "report"`, never stopped).
//! - `seat-probe`: an agent CLI under a seat's `FLEET_CHAT_NAME` with its config in a session's
//!   scratchpad for `bones.leftovers.probe_s` (`act: "stop"` when its maker session is gone,
//!   `act: "report"` while that session lives; topmost only). Never an agent that runs that session itself
//!   (`--resume`/`--session-id`) or is a seat's pane program; report only when panes or records do not read.
//! - `idle-shell-pane`: an unclaimed bare-shell pane whose session holds only that shell, silent
//!   for `bones.leftovers.pane_idle_s` (`act: "close"`).
//!
//! Composes directly over `fleetd_bones::work_passes::find_leftover_candidates` and
//! `fleetd_infra::proc` (`clock_ticks`, `process_starttime`, `term_pid`).

use fleetd_bones::clock::{Body, Ctx, Mount, Outcome};
use fleetd_bones::work_passes::{
    find_leftover_candidates, LeftoversConfig, PaneEntry, ProcEntry,
};
use fleetd_bones::Bones;
use fleetd_infra::fs::{open_no_follow, read_no_follow, read_regular};
use fleetd_infra::peer::effective_uid;
use fleetd_infra::proc::{clock_ticks, process_starttime, term_pid};
use fleetd_infra::regex::{python as compile_python_regex, Regex};
use fleetd_infra::time::{epoch_ts_f64, safe_duration_secs, UtcTimestamp};
use fleetd_seats::host;
use fleetd_seats::record::Register;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Ledger registration id in `ledger/duty5.jsonl` (`bones.leftovers.every_s`, producer duty 13).
pub const TICK: &str = "timer:kernel:tick:leftovers";
/// Short name used as the keyed DM prefix (`leftovers/<key>`).
pub const NAME: &str = "leftovers";
/// Actor name recorded in the fleet intent log (`intent-log.txt`).
pub const WHO: &str = "leftovers-gc";
/// State file written atomically under `<global>/.state/`.
pub const STATE_NAME: &str = "leftovers.json";

const ENABLED_KEY: &str = "bones.leftovers.enabled";
const ACT_FROM_KEY: &str = "bones.leftovers.act_from";

const DEFAULT_EVERY_S: f64 = 600.0;
const DEFAULT_HUNG_STDIN_S: f64 = 1800.0;
const DEFAULT_ORPHAN_S: f64 = 3600.0;
const DEFAULT_PROBE_S: f64 = 1800.0;
/// Seconds a bare-shell pane must be silent before closing; formerly `bones.leftovers.pane_idle_s`.
const DEFAULT_PANE_IDLE_S: f64 = 86_400.0;
const DEFAULT_SCRATCHPAD_RE: &str = r"/claude-\d+/[^/]+/(?P<session>[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12})(?:/|$)";
const DEFAULT_AGENT_NAMES: &[&str] = &[
    "claude",
    "devin",
    "codex",
    "agy",
    "cursor-agent",
    "gemini",
    "opencode",
    "kimi",
    "grok",
    "goose",
];
const DEFAULT_PROBE_ENV: &[&str] = &["HOME", "XDG_CONFIG_HOME", "CLAUDE_CONFIG_DIR", "CODEX_HOME"];
const DEFAULT_SHELLS: &[&str] = &["bash", "sh", "zsh", "dash", "fish"];
const DEFAULT_INTENT_LOG: &str = "intent-log.txt";
const PROC_READ_LIMIT: u64 = 1 << 20;

/// Setting lookup closure (`fleet` catalog fold -> JSON value, or `Null`).
pub type Setting = Arc<dyn Fn(&str) -> Value + Send + Sync>;

pub type Tell = Arc<dyn Fn(&str, &str, &str) -> Result<(), String> + Send + Sync>;

/// Signal seam `(pid, start_ticks) -> Result<(), String>`: default verifies `process_starttime`
/// and sends `SIGTERM` via `fleetd_infra::proc::term_pid`.
pub type Kill = Arc<dyn Fn(u32, u64) -> Result<(), String> + Send + Sync>;

/// Process-table reader seam so tests can inject or observe re-reads without mutating `/proc`.
pub type TableReader = Arc<dyn Fn(&Path) -> ProcTable + Send + Sync>;

/// One pane row as this pass reads it from a pane host.
#[derive(Clone, Debug, PartialEq)]
pub struct PaneRow {
    pub handle: String,
    pub title: Option<String>,
    pub leader: Option<u32>,
    pub shell: bool,
    pub alive: bool,
    pub orphaned: bool,
    pub last_output_s: Option<f64>,
}

/// Pane host seam for `idle-shell-pane` detection and closing.
pub trait PaneSource: Send + Sync {
    fn rows(&self, fresh: bool) -> Result<Vec<PaneRow>, String>;
    /// Pane handles the seat records name; an unreadable record is an error, never "none claimed".
    fn claimed(&self) -> Result<BTreeSet<String>, String>;
    fn close(&self, handle: &str, leader: u32) -> Result<(), String>;
}

/// Live pane source backed by duty 2's pane host adapter and seat register.
pub struct SeatsPaneSource {
    global: PathBuf,
    state_root: PathBuf,
    setting: Setting,
    listed: Mutex<Vec<host::Pane>>,
}

impl SeatsPaneSource {
    pub fn new(global: PathBuf, state_root: PathBuf, setting: Setting) -> Self {
        Self { global, state_root, setting, listed: Mutex::new(Vec::new()) }
    }

    fn host_settings(&self) -> SettingHostAdapter<'_> {
        SettingHostAdapter { setting: &self.setting }
    }
}

struct SettingHostAdapter<'a> {
    setting: &'a Setting,
}

impl host::Settings for SettingHostAdapter<'_> {
    fn get(&self, key: &str) -> Result<Value, String> {
        match (self.setting)(key) {
            Value::Null => Err(format!("setting {key} is unset")),
            v => Ok(v),
        }
    }
}

impl PaneSource for SeatsPaneSource {
    fn rows(&self, _fresh: bool) -> Result<Vec<PaneRow>, String> {
        let Some((host_name, pane_host)) =
            host::detect(&self.host_settings()).map_err(|e| e.to_string())?
        else {
            return Err("no pane host is bound here".into());
        };
        let panes = pane_host.list(Some(5.0)).map_err(|e| e.to_string())?;
        if let Ok(mut guard) = self.listed.lock() {
            *guard = panes.clone();
        }
        let local_tmux = host_name == "tmux";
        Ok(panes
            .into_iter()
            .map(|p| PaneRow {
                handle: p.handle,
                title: p.title,
                leader: p.leader.and_then(|l| u32::try_from(l).ok()),
                shell: p.shell || (local_tmux && p.agent.is_none()),
                alive: p.alive,
                orphaned: p.orphaned,
                last_output_s: p.last_output_s,
            })
            .collect())
    }

    fn claimed(&self) -> Result<BTreeSet<String>, String> {
        let reg = Register::new(self.state_root.join("seats"), self.global.join("seats"))
            .with_global_dir(self.global.clone());
        let members = reg.members_map().map_err(|e| format!("seat records: {e}"))?;
        Ok(members
            .values()
            .filter_map(|rec| rec.get("handle").and_then(Value::as_str).map(str::to_owned))
            .collect())
    }

    fn close(&self, handle: &str, leader: u32) -> Result<(), String> {
        let Some((_, pane_host)) =
            host::detect(&self.host_settings()).map_err(|e| e.to_string())?
        else {
            return Err("no pane host is bound here".into());
        };
        let want_leader = Some(i64::from(leader));
        let listed = self.listed.lock().ok().and_then(|guard| {
            guard
                .iter()
                .find(|p| p.handle == handle && p.leader == want_leader)
                .cloned()
        });
        let pane = match listed {
            Some(pane) => pane,
            None => {
                let panes = pane_host.list(Some(5.0)).map_err(|e| e.to_string())?;
                panes
                    .into_iter()
                    .find(|p| p.handle == handle && p.leader == want_leader)
                    .ok_or_else(|| {
                        format!(
                            "pane {handle} is no longer listed under leader pid {leader}; nothing was closed"
                        )
                    })?
            }
        };
        pane_host.close_proven(&pane).map_err(|e| e.to_string())
    }
}

// ============================================================================
// Lazy /proc table reader
// ============================================================================

#[derive(Clone, Debug, Default)]
struct DeepProc {
    links: Vec<String>,
    syscall: Vec<String>,
    fd0: Option<String>,
    fd1: Option<String>,
    fd1_size: Option<u64>,
}

/// One process's `/proc/<pid>` row. Cheap fields (`stat`, `comm`, `cmdline`, `cwd`) are eager;
/// heavy/deep fields (`environ`, `fd/` walk, `syscall`, `fd0`/`fd1`, `fd1_size`) load lazily on
/// first need so ineligible processes never pull tens of MB of `/proc/<pid>/environ` per tick.
#[derive(Clone, Debug)]
pub struct ProcRow {
    proc_root: PathBuf,
    pub pid: u32,
    pub ppid: u32,
    pub sid: u32,
    pub start: u64,
    pub age_s: f64,
    pub comm: String,
    pub argv: Vec<String>,
    env: OnceCell<BTreeMap<String, String>>,
    pub cwd: Option<String>,
    deep: OnceCell<DeepProc>,
}

impl ProcRow {
    pub fn env(&self) -> &BTreeMap<String, String> {
        self.env.get_or_init(|| load_env(&self.proc_root, self.pid))
    }

    fn fd0_is_socket(&self) -> bool {
        if let Some(deep) = self.deep.get() {
            return deep.fd0.as_deref().is_some_and(|s| s.starts_with("socket:"));
        }
        read_link_string(&self.proc_root.join(self.pid.to_string()).join("fd").join("0"))
            .is_some_and(|s| s.starts_with("socket:"))
    }

    fn deep(&self) -> &DeepProc {
        self.deep.get_or_init(|| load_deep(&self.proc_root, self.pid))
    }

    pub fn syscall(&self) -> &[String] {
        &self.deep().syscall
    }

    pub fn fd0(&self) -> Option<&str> {
        self.deep().fd0.as_deref()
    }

    pub fn fd1(&self) -> Option<&str> {
        self.deep().fd1.as_deref()
    }

    pub fn fd1_size(&self) -> Option<u64> {
        self.deep().fd1_size
    }

    pub fn links(&self) -> &[String] {
        &self.deep().links
    }

    fn seat(&self) -> Option<&str> {
        self.env()
            .get("FLEET_CHAT_NAME")
            .map(String::as_str)
            .filter(|s| !s.is_empty())
    }
}

/// Snapshot of live processes owned by this user under `proc_root`.
pub type ProcTable = BTreeMap<u32, ProcRow>;

fn read_proc_bytes(path: &Path, limit: u64) -> Option<Vec<u8>> {
    match read_no_follow(path, limit, false) {
        Ok((bytes, _)) => Some(bytes),
        // Processes exit concurrently during a /proc walk; an unreadable or gone entry is skipped.
        Err(_) => None,
    }
}

fn read_link_string(path: &Path) -> Option<String> {
    fs::read_link(path).ok().map(|p| p.to_string_lossy().into_owned())
}

fn load_deep(proc_root: &Path, pid: u32) -> DeepProc {
    let base = proc_root.join(pid.to_string());
    let fd_dir = base.join("fd");
    let mut links = Vec::new();
    if let Ok(entries) = fs::read_dir(&fd_dir) {
        for entry in entries.flatten() {
            if let Some(target) = read_link_string(&entry.path()) {
                links.push(target);
            }
        }
    }
    let fd0 = read_link_string(&fd_dir.join("0"));
    let fd1 = read_link_string(&fd_dir.join("1"));
    let fd1_size = fs::metadata(fd_dir.join("1"))
        .ok()
        .filter(|md| md.file_type().is_file())
        .map(|md| md.len());
    let syscall = read_proc_bytes(&base.join("syscall"), 4096)
        .map(|b| {
            String::from_utf8_lossy(&b)
                .split_whitespace()
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    DeepProc { links, syscall, fd0, fd1, fd1_size }
}

fn parse_stat(raw: &[u8]) -> Option<(u32, u32, u64)> {
    let text = String::from_utf8_lossy(raw);
    let close = text.rfind(')')?;
    let mut fields = text.get(close + 2..)?.split_whitespace();
    let state = fields.next()?;
    if matches!(state, "Z" | "X") {
        return None;
    }
    let ppid: u32 = fields.next()?.parse().ok()?;
    let _pgrp = fields.next()?;
    let sid: u32 = fields.next()?.parse().ok()?;
    // After `)`: 0=state, 1=ppid, 2=pgrp, 3=sid, ..., 19=starttime (skip 15 fields after sid).
    let start: u64 = fields.nth(15)?.parse().ok()?;
    Some((ppid, sid, start))
}

fn load_env(proc_root: &Path, pid: u32) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    let path = proc_root.join(pid.to_string()).join("environ");
    if let Some(raw) = read_proc_bytes(&path, PROC_READ_LIMIT) {
        for item in String::from_utf8_lossy(&raw).split('\0') {
            if let Some((k, v)) = item.split_once('=') {
                env.insert(k.to_owned(), v.to_owned());
            }
        }
    }
    env
}

fn read_row(proc_root: &Path, pid: u32, uptime: f64, hz: f64) -> Option<ProcRow> {
    let base = proc_root.join(pid.to_string());
    let stat_raw = read_proc_bytes(&base.join("stat"), 4096)?;
    let (ppid, sid, start) = parse_stat(&stat_raw)?;
    let argv = read_proc_bytes(&base.join("cmdline"), PROC_READ_LIMIT)
        .map(|raw| {
            String::from_utf8_lossy(&raw)
                .split('\0')
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let comm = read_proc_bytes(&base.join("comm"), 256)
        .map(|raw| String::from_utf8_lossy(&raw).trim().to_owned())
        .unwrap_or_default();
    let age_s = (uptime - (start as f64 / hz)).max(0.0);
    Some(ProcRow {
        proc_root: proc_root.to_path_buf(),
        pid,
        ppid,
        sid,
        start,
        age_s,
        comm,
        argv,
        env: OnceCell::new(),
        cwd: read_link_string(&base.join("cwd")),
        deep: OnceCell::new(),
    })
}

/// Read `{pid: ProcRow}` for every live process of the current user under `proc_root`.
/// Leaves out this resident itself when reading the host `/proc`.
pub fn read_table(proc_root: &Path) -> ProcTable {
    let uptime = read_proc_bytes(&proc_root.join("uptime"), 256)
        .and_then(|b| {
            String::from_utf8_lossy(&b)
                .split_whitespace()
                .next()?
                .parse::<f64>()
                .ok()
        })
        .filter(|v| v.is_finite() && *v >= 0.0)
        .unwrap_or(0.0);
    let hz = clock_ticks().unwrap_or(100) as f64;
    let uid = effective_uid();
    let self_pid = std::process::id();
    let is_host_proc = fs::canonicalize(proc_root)
        .ok()
        .is_some_and(|p| p == Path::new("/proc"));

    let mut out = BTreeMap::new();
    let Ok(entries) = fs::read_dir(proc_root) else {
        return out;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(text) = name.to_str() else { continue };
        let Ok(pid) = text.parse::<u32>() else { continue };
        if is_host_proc && pid == self_pid {
            continue;
        }
        let Ok(md) = fs::metadata(entry.path()) else { continue };
        if md.uid() != uid {
            continue;
        }
        if let Some(row) = read_row(proc_root, pid, uptime, hz) {
            out.insert(row.pid, row);
        }
    }
    out
}

// ============================================================================
// Pattern matching (composed over fleetd_bones::work_passes::find_leftover_candidates)
// ============================================================================

pub fn could_be_seat(comm: &str) -> bool {
    let trimmed = comm.trim();
    if trimmed == "claude" || trimmed == "claude.exe" {
        return true;
    }
    let bytes = trimmed.as_bytes();
    let mut i = 0;
    let start_major = i;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i == start_major || i >= bytes.len() || bytes[i] != b'.' {
        return false;
    }
    let mut parts = 0;
    while i < bytes.len() && bytes[i] == b'.' {
        i += 1;
        let seg = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == seg {
            return false;
        }
        parts += 1;
    }
    parts > 0
}

fn is_uuid_slice(b: &[u8]) -> bool {
    if b.len() != 36 {
        return false;
    }
    for (idx, &ch) in b.iter().enumerate() {
        let expect_dash = matches!(idx, 8 | 13 | 18 | 23);
        if expect_dash {
            if ch != b'-' {
                return false;
            }
        } else if !ch.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

fn collect_uuids(text: &str, out: &mut BTreeSet<String>) {
    let b = text.as_bytes();
    let mut i = 0;
    while i + 36 <= b.len() {
        if is_uuid_slice(&b[i..i + 36]) {
            out.insert(text[i..i + 36].to_ascii_lowercase());
            i += 36;
        } else {
            i += 1;
        }
    }
}

fn session_of(path: &str, rx: &Regex) -> Option<String> {
    let caps = rx.captures(path)?;
    caps.name("session")
        .map(|m| m.as_str().to_ascii_lowercase())
}

fn scratch_session(row: &ProcRow, rx: &Regex, env_keys: Option<&[String]>) -> Option<String> {
    if let Some(keys) = env_keys {
        let env = row.env();
        for key in keys {
            if let Some(val) = env.get(key) {
                if let Some(sess) = session_of(val, rx) {
                    return Some(sess);
                }
            }
        }
        return None;
    }
    for arg in &row.argv {
        if let Some(sess) = session_of(arg, rx) {
            return Some(sess);
        }
    }
    row.cwd.as_deref().and_then(|c| session_of(c, rx))
}

fn ancestors(table: &ProcTable, row: &ProcRow) -> Vec<u32> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    let mut cur = table.get(&row.ppid);
    while let Some(r) = cur {
        if !seen.insert(r.pid) {
            break;
        }
        out.push(r.pid);
        cur = table.get(&r.ppid);
    }
    out
}

fn subtree(table: &ProcTable, roots: &[u32]) -> BTreeSet<u32> {
    let mut kids: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
    for row in table.values() {
        kids.entry(row.ppid).or_default().push(row.pid);
    }
    let mut out = BTreeSet::new();
    let mut todo: Vec<u32> = roots.to_vec();
    while let Some(pid) = todo.pop() {
        if !out.insert(pid) {
            continue;
        }
        if let Some(children) = kids.get(&pid) {
            todo.extend(children.iter().copied());
        }
    }
    out
}

fn sessions_named(table: &ProcTable, exclude: &BTreeSet<u32>) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for (&pid, row) in table {
        if exclude.contains(&pid) {
            continue;
        }
        for arg in &row.argv {
            collect_uuids(arg, &mut out);
        }
        for val in row.env().values() {
            collect_uuids(val, &mut out);
        }
        if let Some(cwd) = &row.cwd {
            collect_uuids(cwd, &mut out);
        }
        for link in row.links() {
            collect_uuids(link, &mut out);
        }
    }
    out
}

fn format_what(row: &ProcRow) -> String {
    let joined = row.argv.join(" ");
    let cmd = if joined.is_empty() {
        row.comm.as_str()
    } else {
        let end = joined
            .char_indices()
            .nth(160)
            .map_or(joined.len(), |(idx, _)| idx);
        &joined[..end]
    };
    format!("pid {} `{cmd}`", row.pid)
}

/// Resolved settings snapshot for one leftovers pass.
#[derive(Clone, Debug)]
pub struct ResolvedConfig {
    pub enabled: bool,
    pub every_s: f64,
    pub act_from_raw: String,
    pub hung_stdin_s: f64,
    pub orphan_s: f64,
    pub probe_s: f64,
    pub pane_idle_s: f64,
    pub scratchpad_re: String,
    pub agent_names: BTreeSet<String>,
    pub probe_env: Vec<String>,
    pub shells: BTreeSet<String>,
    pub intent_log_file: String,
}

impl ResolvedConfig {
    pub fn from_setting(setting: &Setting) -> Self {
        let bool_of = |key: &str, default: bool| setting(key).as_bool().unwrap_or(default);
        let text_of = |key: &str, default: &str| {
            setting(key)
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| default.to_owned())
        };
        Self {
            enabled: bool_of(ENABLED_KEY, true),
            every_s: DEFAULT_EVERY_S,
            act_from_raw: text_of(ACT_FROM_KEY, ""),
            hung_stdin_s: DEFAULT_HUNG_STDIN_S,
            orphan_s: DEFAULT_ORPHAN_S,
            probe_s: DEFAULT_PROBE_S,
            pane_idle_s: DEFAULT_PANE_IDLE_S,
            scratchpad_re: DEFAULT_SCRATCHPAD_RE.to_owned(),
            agent_names: DEFAULT_AGENT_NAMES.iter().map(|s| (*s).to_owned()).collect(),
            probe_env: DEFAULT_PROBE_ENV.iter().map(|s| (*s).to_owned()).collect(),
            shells: DEFAULT_SHELLS.iter().map(|s| (*s).to_owned()).collect(),
            intent_log_file: DEFAULT_INTENT_LOG.to_owned(),
        }
    }
}

/// One listed leftover candidate serialized into `<global>/.state/leftovers.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Candidate {
    pub key: String,
    pub pattern: String,
    pub pid: u32,
    pub start: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub handle: Option<String>,
    pub owner: Option<String>,
    pub age_s: u64,
    pub what: String,
    pub act: String,
    pub why: String,
    pub outcome: Option<String>,
}

/// Parse `bones.leftovers.act_from`. Empty or unparseable answers `None` (report-only forever).
pub fn parse_act_from(raw: &str) -> Option<f64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(ts) = UtcTimestamp::parse_iso_utc(trimmed) {
        return Some(ts.as_unix_f64());
    }
    if let Some(stripped) = trimmed.strip_suffix("+00:00") {
        let z = format!("{stripped}Z");
        if let Some(ts) = UtcTimestamp::parse_iso_utc(&z) {
            return Some(ts.as_unix_f64());
        }
    }
    let naive_z = format!("{trimmed}Z");
    UtcTimestamp::parse_iso_utc(&naive_z).map(UtcTimestamp::as_unix_f64)
}

/// Find every leftover candidate in `table` and `panes`, reusing
/// `fleetd_bones::work_passes::find_leftover_candidates` while preserving lazy `/proc` deep reads.
pub fn candidates(
    table: &ProcTable,
    cfg: &ResolvedConfig,
    panes: Option<&dyn PaneSource>,
    fresh_panes: bool,
) -> (Vec<Candidate>, Vec<String>) {
    candidates_in(None, table, cfg, panes, fresh_panes)
}

/// [`candidates`], resolving each process's frozen `FLEET_CHAT_NAME` through `<global>/.state/actors.json` when `global` is known.
pub fn candidates_in(
    global: Option<&Path>,
    table: &ProcTable,
    cfg: &ResolvedConfig,
    panes: Option<&dyn PaneSource>,
    fresh_panes: bool,
) -> (Vec<Candidate>, Vec<String>) {
    let front = global.map(|g| g.join("fleetd-front"));
    let seat_now = |row: &ProcRow| -> Option<String> {
        let raw = row.seat()?;
        Some(match (global, front.as_deref()) {
            (Some(g), Some(f)) => fleetd_seats::record::current_name(g, f, raw.to_owned()),
            _ => raw.to_owned(),
        })
    };
    let mut notes = Vec::new();

    // 1. Cheap-filter hung-stdin candidates and load deep fields only for them + their ancestors.
    let mut deep_pids = BTreeSet::new();
    for row in table.values() {
        if !could_be_seat(&row.comm)
            && row.age_s >= cfg.hung_stdin_s
            && row.fd0_is_socket()
            && row.seat().is_some()
        {
            deep_pids.insert(row.pid);
            for anc in ancestors(table, row) {
                deep_pids.insert(anc);
            }
        }
    }

    // 2. Cheap-filter orphan-script and seat-probe candidates using compiled scratchpad_re.
    let mut raw_orphans: Vec<(u32, String)> = Vec::new();
    let mut raw_probes: BTreeMap<u32, String> = BTreeMap::new();
    match compile_python_regex(&cfg.scratchpad_re) {
        Ok(rx) => {
            for row in table.values() {
                let is_agent = could_be_seat(&row.comm);
                let reparented = row.ppid == 1
                    || table.get(&row.ppid).is_some_and(|p| p.comm == "systemd");
                if reparented && !is_agent && row.age_s >= cfg.orphan_s {
                    if let Some(sess) = scratch_session(row, &rx, None) {
                        raw_orphans.push((row.pid, sess));
                    }
                }
                if row.age_s >= cfg.probe_s {
                    let argv0 = row
                        .argv
                        .first()
                        .and_then(|a| Path::new(a).file_name())
                        .and_then(|n| n.to_str())
                        .unwrap_or("");
                    if (is_agent
                        || cfg.agent_names.contains(&row.comm)
                        || cfg.agent_names.contains(argv0))
                        && row.seat().is_some()
                    {
                        if let Some(sess) = scratch_session(row, &rx, Some(&cfg.probe_env)) {
                            raw_probes.insert(row.pid, sess);
                        }
                    }
                }
            }
        }
        Err(why) => notes.push(format!("scratchpad_re invalid: {why}")),
    }

    // Topmost probes only: a probe's own children carry the same env.
    let probes: Vec<(u32, String)> = raw_probes
        .iter()
        .filter(|(&pid, _)| {
            table
                .get(&pid)
                .is_none_or(|row| !ancestors(table, row).iter().any(|a| raw_probes.contains_key(a)))
        })
        .map(|(&pid, sess)| (pid, sess.clone()))
        .collect();

    // 3. Only pay the fd-walk + UUID scan when at least one orphan or probe candidate exists.
    let named = if !raw_orphans.is_empty() || !probes.is_empty() {
        let mut roots: Vec<u32> = raw_orphans.iter().map(|(pid, _)| *pid).collect();
        roots.extend(probes.iter().map(|(pid, _)| *pid));
        let exclude = subtree(table, &roots);
        sessions_named(table, &exclude)
    } else {
        BTreeSet::new()
    };

    let dead_orphans: BTreeMap<u32, String> = raw_orphans
        .into_iter()
        .filter(|(_, sess)| !named.contains(sess))
        .collect();

    // 4. Build ProcEntry table and PaneEntry list for `find_leftover_candidates` (NNUTS).
    let proc_entries: BTreeMap<u32, ProcEntry> = table
        .values()
        .map(|row| {
            let load_deep_here = deep_pids.contains(&row.pid);
            let entry = ProcEntry {
                pid: row.pid,
                ppid: row.ppid,
                sid: row.sid,
                start: row.start,
                comm: row.comm.clone(),
                argv: row.argv.clone(),
                age_s: row.age_s,
                seat: if load_deep_here || dead_orphans.contains_key(&row.pid) {
                    seat_now(row)
                } else {
                    None
                },
                is_agent: could_be_seat(&row.comm),
                syscall: if load_deep_here { row.syscall().to_vec() } else { Vec::new() },
                fd0: if load_deep_here { row.fd0().map(str::to_owned) } else { None },
                fd1: if load_deep_here { row.fd1().map(str::to_owned) } else { None },
                fd1_size: if load_deep_here { row.fd1_size() } else { None },
                scratch_session: dead_orphans.get(&row.pid).cloned(),
            };
            (row.pid, entry)
        })
        .collect();

    let mut pane_entries = Vec::new();
    let mut pane_meta: BTreeMap<String, (String, u64)> = BTreeMap::new();
    // Leaders of the panes a seat record names; `None` when panes or records did not read.
    let mut seat_leaders: Option<BTreeSet<u32>> = Some(BTreeSet::new());
    match panes {
        None => notes.push("no pane host is bound here".into()),
        Some(host) => match host.rows(fresh_panes).and_then(|rows| Ok((rows, host.claimed()?))) {
            Ok((rows, claimed)) => {
                seat_leaders = Some(rows.iter().filter(|p| claimed.contains(&p.handle)).filter_map(|p| p.leader).collect());
                for p in rows {
                    if p.handle.is_empty() {
                        continue;
                    }
                    let (Some(leader), Some(quiet)) = (p.leader, p.last_output_s) else {
                        continue;
                    };
                    if !quiet.is_finite() {
                        continue;
                    }
                    let title = p.title.unwrap_or_else(|| "shell".into());
                    let key = format!("idle-shell-pane/{}@{leader}", p.handle);
                    pane_meta.insert(
                        key,
                        (
                            format!("pane {} ({title}, pid {leader})", p.handle),
                            quiet.max(0.0) as u64,
                        ),
                    );
                    pane_entries.push(PaneEntry {
                        handle: p.handle.clone(),
                        title,
                        leader,
                        shell: p.shell,
                        alive: p.alive,
                        orphaned: p.orphaned,
                        claimed: claimed.contains(&p.handle),
                        last_output_s: quiet,
                    });
                }
            }
            Err(why) => {
                seat_leaders = None;
                notes.push(format!("pane host: {why}"));
            }
        },
    }

    let bones_cfg = LeftoversConfig {
        hung_stdin_s: cfg.hung_stdin_s,
        orphan_s: cfg.orphan_s,
        probe_s: cfg.probe_s,
        pane_idle_s: cfg.pane_idle_s,
        shells: cfg.shells.clone(),
        agent_names: cfg.agent_names.clone(),
    };

    let base_items = find_leftover_candidates(&proc_entries, &bones_cfg, &pane_entries);
    let mut out = Vec::with_capacity(base_items.len() + probes.len());

    for item in base_items {
        let row = table.get(&item.pid);
        let start = row.map_or(0, |r| r.start);
        match item.pattern.as_str() {
            "hung-stdin" => {
                let age_s = row.map_or(0, |r| r.age_s.max(0.0) as u64);
                let what = row.map_or_else(|| format!("pid {}", item.pid), format_what);
                out.push(Candidate {
                    key: item.key,
                    pattern: item.pattern,
                    pid: item.pid,
                    start,
                    handle: None,
                    owner: item.owner,
                    age_s,
                    what,
                    act: item.act,
                    why: item.why,
                    outcome: None,
                });
            }
            "orphan-script" => {
                let age_s = row.map_or(0, |r| r.age_s.max(0.0) as u64);
                let what = row.map_or_else(|| format!("pid {}", item.pid), format_what);
                let sess = dead_orphans.get(&item.pid).map_or("?", String::as_str);
                out.push(Candidate {
                    key: item.key,
                    pattern: item.pattern,
                    pid: item.pid,
                    start,
                    handle: None,
                    owner: item.owner,
                    age_s,
                    what,
                    act: "report".into(),
                    why: format!(
                        "init-parented, in the scratchpad of session {sess} which no live process holds or names"
                    ),
                    outcome: None,
                });
            }
            "idle-shell-pane" => {
                let handle = item
                    .key
                    .strip_prefix("idle-shell-pane/")
                    .and_then(|s| s.rsplit_once('@'))
                    .map(|(h, _)| h.to_owned());
                let (what, age_s) = pane_meta
                    .get(&item.key)
                    .cloned()
                    .unwrap_or_else(|| (format!("pane (pid {})", item.pid), 0));
                out.push(Candidate {
                    key: item.key,
                    pattern: item.pattern,
                    pid: item.pid,
                    start,
                    handle,
                    owner: None,
                    age_s,
                    what,
                    act: item.act,
                    why: item.why,
                    outcome: None,
                });
            }
            _ => {}
        }
    }

    // 5. Append seat-probe candidates (topmost only): stop if maker session gone, else report.
    for (pid, sess) in probes {
        let Some(row) = table.get(&pid) else { continue };
        let Some(seat) = seat_now(row) else { continue };
        // A live agent is no probe: it runs the session itself, or it is a seat's pane program.
        let runs_it = row.argv.windows(2).any(|w| {
            matches!(w[0].as_str(), "--resume" | "--session-id") && w[1].eq_ignore_ascii_case(&sess)
        });
        let under_shell = table.get(&row.ppid).is_some_and(|p| cfg.shells.contains(&p.comm));
        let in_seat_pane = seat_leaders
            .as_ref()
            .is_some_and(|l| l.contains(&pid) || (under_shell && l.contains(&row.ppid)));
        if runs_it || in_seat_pane {
            continue;
        }
        let live = named.contains(&sess);
        let (act, why) = if seat_leaders.is_none() {
            (
                "report".to_owned(),
                format!(
                    "an agent CLI under seat {seat}'s name with its config in session {sess}'s scratchpad; panes or seat records did not read, so it is told, not stopped"
                ),
            )
        } else if live {
            (
                "report".to_owned(),
                format!(
                    "an agent CLI under seat {seat}'s name with its config in session {sess}'s scratchpad; that session is live, so it is told, not stopped"
                ),
            )
        } else {
            (
                "stop".to_owned(),
                format!(
                    "an agent CLI under seat {seat}'s name with its config in session {sess}'s scratchpad, which no live process holds or names: a probe whose maker is gone"
                ),
            )
        };
        out.push(Candidate {
            key: format!("seat-probe/{}@{}", row.pid, row.start),
            pattern: "seat-probe".into(),
            pid: row.pid,
            start: row.start,
            handle: None,
            owner: Some(seat),
            age_s: row.age_s.max(0.0) as u64,
            what: format_what(row),
            act,
            why,
            outcome: None,
        });
    }

    (out, notes)
}

// ============================================================================
// Acting, intent log, paging, and state persistence
// ============================================================================

/// Default live signaller: verifies `/proc/<pid>/stat` start time matches `start` (PID-reuse
/// guard) and delivers `SIGTERM` through `fleetd_infra::proc::term_pid`.
pub fn live_kill(pid: u32, start: u64) -> Result<(), String> {
    let raw_pid = i32::try_from(pid).map_err(|_| format!("pid {pid} out of range"))?;
    if raw_pid <= 1 {
        return Err(format!("refusing to signal pid {pid}"));
    }
    let want_start = i64::try_from(start).map_err(|_| format!("start {start} out of range"))?;
    if process_starttime(pid) != Some(want_start) {
        return Err("process exited or pid reused before SIGTERM".into());
    }
    if term_pid(raw_pid) {
        Ok(())
    } else {
        Err(format!("SIGTERM to pid {pid} failed"))
    }
}

fn page_text(item: &Candidate, acted: bool) -> String {
    let head = format!(
        "[gc] a leftover under your name, {}: {}, age {}. {}.",
        item.pattern,
        item.what,
        fleetd_infra::time::age_m_hm(item.age_s as f64),
        item.why
    );
    if acted && item.pattern == "hung-stdin" {
        format!(
            "{head} Stopped it (SIGTERM). If its work still matters, re-run it with </dev/null so it cannot wait on stdin."
        )
    } else if acted {
        format!("{head} Stopped it (SIGTERM).")
    } else {
        format!(
            "{head} Not stopped: only you know whether it still has a purpose; stop it if it has none."
        )
    }
}

// writes: fleet's own
fn append_intent(global: &Path, intent_file: &str, line: &str, now: f64) -> Option<String> {
    let expanded = crate::gc_retain::expand_user(intent_file);
    let path = if expanded.is_absolute() {
        expanded
    } else {
        global.join(expanded)
    };
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        if let Err(err) = fs::create_dir_all(parent) {
            return Some(format!("intent log write failed: {err}"));
        }
    }
    let mut opts = OpenOptions::new();
    opts.append(true).create(true);
    let mut fh = match open_no_follow(&path, &mut opts, false) {
        Ok(fh) => fh,
        Err(err) => return Some(format!("intent log write failed: {err}")),
    };
    let clean = line.replace('\n', " ");
    let row = format!("{} {}: {}\n", epoch_ts_f64(now), WHO, clean);
    if let Err(err) = fh.write_all(row.as_bytes()) {
        return Some(format!("intent log write failed: {err}"));
    }
    None
}

fn load_prior_state(path: &Path) -> Result<Map<String, Value>, String> {
    match read_regular(path) {
        Ok(bytes) => match serde_json::from_slice::<Value>(&bytes) {
            Ok(Value::Object(obj)) => Ok(obj),
            Ok(_) => Ok(Map::new()),
            Err(_) => Ok(Map::new()),
        },
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Map::new()),
        Err(err) => Err(format!("leftovers state {} did not read: {err}", path.display())),
    }
}

fn map_field(obj: &Map<String, Value>, key: &str) -> Map<String, Value> {
    obj.get(key)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

/// The `timer:kernel:tick:leftovers` clock body.
pub struct LeftoversTick {
    global: PathBuf,
    proc_root: PathBuf,
    setting: Setting,
    tell: Tell,
    panes: Option<Arc<dyn PaneSource>>,
    kill: Kill,
    read: TableReader,
}

impl LeftoversTick {
    pub fn new(
        global: PathBuf,
        proc_root: PathBuf,
        setting: Setting,
        tell: Tell,
        panes: Option<Arc<dyn PaneSource>>,
        kill: Kill,
        read: TableReader,
    ) -> Self {
        Self { global, proc_root, setting, tell, panes, kill, read }
    }

    fn act_on(&self, item: &Candidate, cfg: &ResolvedConfig, now: f64) -> String {
        let fresh_table = (self.read)(&self.proc_root);
        let (fresh, _) = candidates_in(Some(&self.global), &fresh_table, cfg, self.panes.as_deref(), true);
        let still_matches = fresh
            .iter()
            .any(|c| c.key == item.key && c.act == item.act);
        if !still_matches {
            return "skipped: the re-read no longer matches".into();
        }
        let (verb, undo) = if item.act == "close" {
            let Some(handle) = item.handle.as_deref() else {
                return "failed: missing pane handle".into();
            };
            let Some(panes) = self.panes.as_deref() else {
                return "failed: no pane host bound".into();
            };
            if let Err(err) = panes.close(handle, item.pid) {
                return format!("failed: {err}");
            }
            ("closed", "none needed (a bare shell; open a new pane)")
        } else {
            if let Err(err) = (self.kill)(item.pid, item.start) {
                return format!("failed: {err}");
            }
            let undo = if item.pattern == "hung-stdin" {
                "re-run the task"
            } else {
                "start the probe again"
            };
            ("stopped (SIGTERM)", undo)
        };
        let intent_line = format!(
            "{verb} {} ({}, owner {}, age {}): {}; rollback: {undo}",
            item.what,
            item.pattern,
            item.owner.as_deref().unwrap_or("none"),
            fleetd_infra::time::age_m_hm(item.age_s as f64),
            item.why
        );
        match append_intent(&self.global, &cfg.intent_log_file, &intent_line, now) {
            Some(err) => format!("done; {err}"),
            None => "done".into(),
        }
    }

    /// Execute one pass at Unix epoch `now`. Returns `Ok(false)` when disabled (no `/proc` read
    /// and no state write), `Ok(true)` when the pass ran and wrote `.state/leftovers.json`.
    // writes: fleet's own
    pub fn run_at(&mut self, now: f64) -> Result<bool, String> {
        let cfg = ResolvedConfig::from_setting(&self.setting);
        if !cfg.enabled {
            return Ok(false);
        }
        let state_path = self.global.join(".state").join(STATE_NAME);
        let prior = load_prior_state(&state_path)?;
        let mut paged = map_field(&prior, "paged");
        let mut acted = map_field(&prior, "acted");

        let table = (self.read)(&self.proc_root);
        let (mut items, notes) = candidates_in(Some(&self.global), &table, &cfg, self.panes.as_deref(), false);
        let acting = parse_act_from(&cfg.act_from_raw).is_some_and(|start| now >= start);

        for item in &mut items {
            if acting && item.act != "report" && !acted.contains_key(&item.key) {
                let outcome = self.act_on(item, &cfg, now);
                acted.insert(item.key.clone(), json!({"at": now, "outcome": outcome}));
            }
            item.outcome = acted
                .get(&item.key)
                .and_then(|v| v.get("outcome"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            if acting {
                if let Some(owner) = item.owner.as_deref() {
                    if !paged.contains_key(&item.key) {
                        let done = item
                            .outcome
                            .as_deref()
                            .is_some_and(|o| o.starts_with("done"));
                        let msg = page_text(item, done);
                        let dm_key = format!("{NAME}/{}", item.key);
                        let entry = match (self.tell)(owner, &msg, &dm_key) {
                            Ok(()) => json!({"at": now}),
                            Err(why) => json!({"at": now, "undelivered": why}),
                        };
                        paged.insert(item.key.clone(), entry);
                    }
                }
            }
        }

        let live: BTreeSet<String> = items.iter().map(|i| i.key.clone()).collect();
        paged.retain(|k, _| live.contains(k));
        acted.retain(|k, _| live.contains(k));

        let doc = json!({
            "v": 1,
            "at": now,
            "mode": if acting { "act" } else { "report-only" },
            "act_from": cfg.act_from_raw,
            "notes": notes,
            "candidates": items,
            "paged": paged,
            "acted": acted,
        });
        let bytes = serde_json::to_vec_pretty(&doc)
            .map_err(|e| format!("encode leftovers state: {e}"))?;
        crate::atomic_write_bytes(&state_path, &bytes)
            .map_err(|e| format!("write {}: {e}", state_path.display()))?;
        Ok(true)
    }
}

fn every_duration(_setting: &Setting) -> Duration {
    safe_duration_secs(DEFAULT_EVERY_S)
}

impl Body for LeftoversTick {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let next = every_duration(&self.setting);
        ctx.wake_in(next);
        let now = UtcTimestamp::from_system_time(ctx.now)
            .map(UtcTimestamp::as_unix_f64)
            .unwrap_or(0.0);
        match self.run_at(now) {
            Ok(true) => Outcome::Changed,
            Ok(false) => Outcome::Unchanged,
            Err(why) => Outcome::Failed(why),
        }
    }
}

/// Mount `timer:kernel:tick:leftovers` on duty 5's clock with live defaults (`/proc`,
/// `live_kill`, `read_table`).
pub fn mount(
    bones: &Bones,
    global: PathBuf,
    setting: Setting,
    tell: Tell,
    panes: Option<Arc<dyn PaneSource>>,
) -> Result<(), String> {
    mount_with(
        bones,
        global,
        PathBuf::from("/proc"),
        setting,
        tell,
        panes,
        Arc::new(live_kill),
        Arc::new(read_table),
    )
}

/// Mount `timer:kernel:tick:leftovers` on duty 5's clock with injected seams for testing.
#[allow(clippy::too_many_arguments)]
pub fn mount_with(
    bones: &Bones,
    global: PathBuf,
    proc_root: PathBuf,
    setting: Setting,
    tell: Tell,
    panes: Option<Arc<dyn PaneSource>>,
    kill: Kill,
    read: TableReader,
) -> Result<(), String> {
    let due_in = Some(every_duration(&setting));
    let body = LeftoversTick::new(global, proc_root, setting, tell, panes, kill, read);
    bones
        .mount(
            TICK,
            Mount {
                inputs: Vec::new(),
                due_in,
                at_start: false,
                doc: "what a helper left running after the helper ended: hung-stdin, orphan-script, seat-probe, idle-shell-pane (fleetd/bones/leftovers.py)".into(),
                body: Box::new(body),
            },
        )
        .map_err(|e| format!("duty 13 leftovers: {e}"))
}

#[cfg(test)]
mod atomic_append_tests {
    use super::*;

    // danger: lost-data: multi-argument writeln! on an O_APPEND intent log issues multiple write(2) syscalls and interleaves concurrent entries mid-line
    #[test]
    fn append_intent_issues_one_write_syscall_per_call_and_never_interleaves_concurrent_lines() {
        let dir = std::env::temp_dir().join(format!("leftovers-append-atomic-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        #[cfg(target_os = "linux")]
        {
            let syscw = || -> u64 {
                fs::read_to_string("/proc/thread-self/io")
                    .expect("/proc/thread-self/io")
                    .lines()
                    .find_map(|l| l.strip_prefix("syscw: ")?.parse().ok())
                    .expect("syscw line")
            };
            const N: u64 = 20;
            let before = syscw();
            for i in 0..N {
                assert!(append_intent(&dir, "single.log", &format!("ev-{i}"), 1_700_000_000.0).is_none());
            }
            let delta = syscw().saturating_sub(before);
            assert_eq!(
                delta, N,
                "append_intent must issue 1 write(2) syscall per call (got {delta} for {N} calls)"
            );
        }

        let shared = Arc::new(dir.clone());
        let pad = "p".repeat(48);
        let mut handles = Vec::new();
        for tid in 0..8usize {
            let root = Arc::clone(&shared);
            let pad = pad.clone();
            handles.push(std::thread::spawn(move || {
                for i in 0..100usize {
                    assert!(append_intent(&root, "conc.log", &format!("t{tid}:i{i}:{pad}"), 1_700_000_000.0).is_none());
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let content = fs::read_to_string(dir.join("conc.log")).unwrap();
        let mut lines: Vec<&str> = content.lines().collect();
        lines.sort_unstable();
        let prefix = format!("{} {}: ", epoch_ts_f64(1_700_000_000.0), WHO);
        let prefix_ref = prefix.as_str();
        let pad_ref = pad.as_str();
        let mut expected: Vec<String> = (0..8usize)
            .flat_map(|tid| (0..100usize).map(move |i| format!("{prefix_ref}t{tid}:i{i}:{pad_ref}")))
            .collect();
        expected.sort_unstable();
        assert_eq!(lines, expected.iter().map(String::as_str).collect::<Vec<_>>());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn leftovers_scan_skips_environ_for_ineligible_processes() {
        let dir = std::env::temp_dir().join(format!("leftovers-lazy-env-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("uptime"), "100000.00 100000.00\n").unwrap();
        let pad = "X".repeat(32_768);
        let big_env = format!("HOME=/tmp\0BIG={pad}\0");
        for pid in 2000u32..2040 {
            let pdir = dir.join(pid.to_string());
            fs::create_dir_all(pdir.join("fd")).unwrap();
            // Recent process (age ~10s) with normal non-agent comm: ineligible for hung-stdin, orphan, and probe.
            let start_ticks = 9_999_000u64;
            fs::write(
                pdir.join("stat"),
                format!("{pid} (worker) S 1000 {pid} 1000 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 {start_ticks} 0 0\n"),
            ).unwrap();
            fs::write(pdir.join("comm"), "worker\n").unwrap();
            fs::write(pdir.join("cmdline"), "worker\0--run\0").unwrap();
            fs::write(pdir.join("environ"), &big_env).unwrap();
        }
        let setting: Setting = Arc::new(|_| Value::Null);
        let cfg = ResolvedConfig::from_setting(&setting);
        #[cfg(target_os = "linux")]
        {
            let rchar = || -> u64 {
                fs::read_to_string("/proc/thread-self/io")
                    .ok()
                    .and_then(|s| s.lines().find_map(|l| l.strip_prefix("rchar:")?.trim().parse().ok()))
                    .unwrap_or(0)
            };
            let before = rchar();
            let table = read_table(&dir);
            let (items, _notes) = candidates(&table, &cfg, None, false);
            let delta = rchar().saturating_sub(before);
            assert!(items.is_empty());
            assert!(
                delta < 256_000,
                "leftovers read_table+candidates must not eagerly read 32 KiB environ of 40 ineligible procs (read {delta} bytes)"
            );
        }
        let _ = fs::remove_dir_all(&dir);
    }
}

