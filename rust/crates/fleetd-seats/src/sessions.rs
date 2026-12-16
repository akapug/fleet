//! `sessions` — B10 census-boundary session binding (`harness_session` + `codex_session`, plus `hook_session`).
//!
//! Ported from Gen3 `fleetd/seats/procs.py` (`harness_session` lines 447-472, `codex_session` lines 519-532,
//! `own_pid` lines 363-383, `hook_session` lines 414-427). Census owns `SESSION_ID` env reads.
//!
//! Three non-found states are kept strictly distinct (`Absent`, `Empty`, `Unreadable(String)`) alongside
//! `Found(SessionInfo)`. A missing file, an empty/mismatched record, and an I/O or fd-closed-mid-read
//! error never collapse into a single `None`.

use std::io;
use std::path::{Path, PathBuf};

/// Default procfs root path.
pub const DEFAULT_PROC_ROOT: &str = "/proc";
/// Default Claude Code sessions subdirectory under a seat's config home.
pub const DEFAULT_SESSIONS_DIR: &str = "sessions";
/// Default hook-filed sessions subdirectory under `<fleet global>/.state`.
pub const DEFAULT_HOOK_SESSIONS_DIR: &str = "harness-sessions";
/// Default session record file extension.
pub const DEFAULT_SESSION_EXT: &str = ".json";
/// Default Codex rollout filename prefix.
pub const DEFAULT_ROLLOUT_PREFIX: &str = "rollout-";
/// Default Codex rollout filename suffix.
pub const DEFAULT_ROLLOUT_SUFFIX: &str = ".jsonl";
/// Canonical UUID session identifier length (8-4-4-4-12 lowercase hex with hyphens).
pub const DEFAULT_SESSION_ID_LEN: usize = 36;
/// Default maximum bytes read from a single session JSON file.
pub const DEFAULT_MAX_SESSION_FILE_BYTES: u64 = 1024 * 1024;
/// Default procfs per-process file descriptor directory name.
pub const DEFAULT_PROC_FD_SUBDIR: &str = "fd";
/// Default procfs per-process status filename.
pub const DEFAULT_PROC_STATUS_FILE: &str = "status";
/// Default procfs per-process PID namespace symlink relative path.
pub const DEFAULT_PROC_NS_PID_REL: &str = "ns/pid";
/// Default prefix for the NSpid line in `/proc/<pid>/status`.
pub const DEFAULT_NSPID_PREFIX: &str = "NSpid:";
/// Default separator before the namespace link in `pidDomain`.
pub const DEFAULT_PID_DOMAIN_SEP: &str = ":";

/// Configuration for session binding lookups; every path component and limit has a named default.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionConfig {
    pub proc_root: PathBuf,
    pub sessions_dir: String,
    pub hook_sessions_dir: String,
    pub session_ext: String,
    pub rollout_prefix: String,
    pub rollout_suffix: String,
    pub session_id_len: usize,
    pub max_session_file_bytes: u64,
    pub proc_fd_subdir: String,
    pub proc_status_file: String,
    pub proc_ns_pid_rel: String,
    pub nspid_prefix: String,
    pub pid_domain_sep: String,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            proc_root: PathBuf::from(DEFAULT_PROC_ROOT),
            sessions_dir: DEFAULT_SESSIONS_DIR.to_owned(),
            hook_sessions_dir: DEFAULT_HOOK_SESSIONS_DIR.to_owned(),
            session_ext: DEFAULT_SESSION_EXT.to_owned(),
            rollout_prefix: DEFAULT_ROLLOUT_PREFIX.to_owned(),
            rollout_suffix: DEFAULT_ROLLOUT_SUFFIX.to_owned(),
            session_id_len: DEFAULT_SESSION_ID_LEN,
            max_session_file_bytes: DEFAULT_MAX_SESSION_FILE_BYTES,
            proc_fd_subdir: DEFAULT_PROC_FD_SUBDIR.to_owned(),
            proc_status_file: DEFAULT_PROC_STATUS_FILE.to_owned(),
            proc_ns_pid_rel: DEFAULT_PROC_NS_PID_REL.to_owned(),
            nspid_prefix: DEFAULT_NSPID_PREFIX.to_owned(),
            pid_domain_sep: DEFAULT_PID_DOMAIN_SEP.to_owned(),
        }
    }
}

impl SessionConfig {
    /// Returns a config with `proc_root` overridden.
    pub fn with_proc_root(proc_root: impl Into<PathBuf>) -> Self {
        Self {
            proc_root: proc_root.into(),
            ..Self::default()
        }
    }
}

/// How a session identifier was observed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionVia {
    /// `<home>/sessions/<pid>.json` written by the harness process.
    Harness,
    /// Open `rollout-*.jsonl` file descriptor under `<proc>/<pid>/fd/`.
    Rollout,
    /// `<state_dir>/harness-sessions/<pid>.json` filed by the hook host.
    Hook,
}

/// A resolved session binding for a process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionInfo {
    pub session_id: String,
    pub via: SessionVia,
    /// The PID that owns the session record (inner NSpid when namespaced).
    pub pid: u32,
    /// File or fd target path where the session was observed.
    pub source: Option<PathBuf>,
}

/// Four-way session lookup outcome. Never collapses absence, emptiness, and read errors into one `None`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionLookup {
    /// A valid session record matched this process.
    Found(SessionInfo),
    /// No session file or procfs fd directory exists for this process (`ENOENT`).
    Absent,
    /// The session file or fd directory exists and is readable, but holds no matching session record.
    Empty,
    /// Reading, decoding, or resolving an fd failed (I/O error, permission denied, bad JSON, or fd closed mid-read).
    Unreadable(String),
}

/// Result of resolving a process's own PID and optional PID namespace link.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnPid {
    pub pid: u32,
    /// `None` when in the reader's PID namespace (or no NSpid); `Some(link)` when namespaced (`""` if unreadable).
    pub namespace: Option<String>,
}

/// Abstraction over reading `<proc>/<pid>/fd` entries and resolving each fd symlink.
///
/// Allows deterministic testing of the fd-closed-mid-read hazard alongside the real filesystem reader.
pub trait FdDirReader {
    fn list_fds(&self, fd_dir: &Path) -> io::Result<Vec<String>>;
    fn read_fd_link(&self, fd_path: &Path) -> io::Result<PathBuf>;
}

/// Production filesystem implementation of [`FdDirReader`].
#[derive(Debug, Default, Clone, Copy)]
pub struct FsFdReader;

impl FdDirReader for FsFdReader {
    fn list_fds(&self, fd_dir: &Path) -> io::Result<Vec<String>> {
        let mut names = Vec::new();
        for entry in std::fs::read_dir(fd_dir)? {
            let entry = entry?;
            names.push(entry.file_name().to_string_lossy().into_owned());
        }
        // procfs lists fds in numeric order and gen3 takes the first rollout in that order (procs.py:524-529).
        names.sort_by_cached_key(|name| match name.parse::<u64>() {
            Ok(fd) => (false, fd, String::new()),
            Err(_) => (true, 0, name.clone()),
        });
        Ok(names)
    }

    fn read_fd_link(&self, fd_path: &Path) -> io::Result<PathBuf> {
        std::fs::read_link(fd_path)
    }
}

/// Validate a lowercase canonical UUID session identifier matching Gen3 `SESSION_ID`
/// (`^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$`).
pub fn is_valid_session_id(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    if bytes.len() != DEFAULT_SESSION_ID_LEN {
        return false;
    }
    for (idx, &b) in bytes.iter().enumerate() {
        let is_hyphen = matches!(idx, 8 | 13 | 18 | 23);
        if is_hyphen {
            if b != b'-' {
                return false;
            }
        } else if !matches!(b, b'0'..=b'9' | b'a'..=b'f') {
            return false;
        }
    }
    true
}

/// Parse an inner PID from `/proc/<pid>/status` bytes; `None` when not namespaced or unparseable.
pub(crate) fn inner_nspid(pid: u32, content: &[u8], nspid_prefix: &str) -> Option<u32> {
    content
        .split(|&b| b == b'\n')
        .find(|line| line.starts_with(nspid_prefix.as_bytes()))
        .and_then(|line| std::str::from_utf8(line).ok())
        .and_then(|line| line.split_whitespace().last())
        .and_then(|tok| tok.parse::<u32>().ok())
        .filter(|inner| *inner != pid)
}

/// Resolve `(inner_pid, namespace)` from `<proc>/<pid>/status` and `<proc>/<pid>/ns/pid`.
pub fn own_pid(pid: u32, config: &SessionConfig) -> OwnPid {
    let status_path = config
        .proc_root
        .join(pid.to_string())
        .join(&config.proc_status_file);
    // Bytes, as gen3 reads it (procs.py:369): a non-UTF-8 Name line must not hide the NSpid line.
    let gone = OwnPid { pid, namespace: None };
    let content = match std::fs::read(&status_path) {
        Ok(bytes) => bytes,
        Err(_) => return gone,
    };
    let Some(inner) = inner_nspid(pid, &content, &config.nspid_prefix) else {
        return gone;
    };
    let ns_path = config
        .proc_root
        .join(pid.to_string())
        .join(&config.proc_ns_pid_rel);
    let namespace = match std::fs::read_link(&ns_path) {
        Ok(link) => link.to_string_lossy().into_owned(),
        Err(_) => String::new(),
    };
    OwnPid {
        pid: inner,
        namespace: Some(namespace),
    }
}

fn read_bounded(path: &Path, max_bytes: u64) -> Result<Vec<u8>, SessionLookup> {
    let (bytes, _) = match fleetd_infra::fs::read_no_follow(path, max_bytes, false) {
        Ok(got) => got,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Err(SessionLookup::Absent),
        Err(err) => {
            return Err(SessionLookup::Unreadable(format!(
                "cannot read {}: {err}",
                path.display()
            )));
        }
    };
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Err(SessionLookup::Empty);
    }
    Ok(bytes)
}

fn decode_json_object(
    path: &Path,
    bytes: &[u8],
) -> Result<serde_json::Map<String, serde_json::Value>, SessionLookup> {
    match fleetd_infra::json::decode::<serde_json::Value>(bytes) {
        Ok(serde_json::Value::Object(map)) => Ok(map),
        Ok(_) => Err(SessionLookup::Unreadable(format!(
            "{} is not a JSON object",
            path.display()
        ))),
        Err(err) => Err(SessionLookup::Unreadable(format!(
            "invalid JSON in {}: {err}",
            path.display()
        ))),
    }
}

/// Gen3's `doc.get("pid") != pid` (procs.py:465, :424) is Python equality: `true == 1` and `1234.0 == 1234`.
/// A session file's id, when it is a canonical session id, as the binding it names; else nothing is found.
fn found(sid: Option<&serde_json::Value>, via: SessionVia, pid: u32, path: PathBuf) -> SessionLookup {
    match sid.and_then(serde_json::Value::as_str) {
        Some(sid) if is_valid_session_id(sid) => SessionLookup::Found(SessionInfo { session_id: sid.to_owned(), via, pid, source: Some(path) }),
        _ => SessionLookup::Empty,
    }
}

fn json_pid_matches(value: Option<&serde_json::Value>, expected: u32) -> bool {
    match value {
        Some(serde_json::Value::Bool(b)) => u32::from(*b) == expected,
        Some(serde_json::Value::Number(n)) => match n.as_u64() {
            Some(raw) => raw == u64::from(expected),
            None => n.as_f64().is_some_and(|raw| raw == f64::from(expected)),
        },
        _ => false,
    }
}

fn json_scalar_matches_str(value: &serde_json::Value, expected: &str) -> bool {
    match value {
        serde_json::Value::String(s) => s == expected,
        serde_json::Value::Number(n) => n.to_string() == expected,
        serde_json::Value::Bool(b) => (if *b { "True" } else { "False" }) == expected,
        _ => false,
    }
}

fn extract_rollout_session_id(target: &Path, config: &SessionConfig) -> Option<String> {
    let base = target.file_name()?.to_str()?;
    if !base.starts_with(&config.rollout_prefix) {
        return None;
    }
    let stem = base.strip_suffix(&config.rollout_suffix)?;
    let min_len = config.rollout_suffix.chars().count() + config.session_id_len;
    if base.chars().count() <= min_len {
        return None;
    }
    let stem_chars: Vec<char> = stem.chars().collect();
    let start = stem_chars.len().checked_sub(config.session_id_len)?;
    Some(stem_chars[start..].iter().collect())
}

/// Read `<home>/sessions/<own_pid>.json` for Claude Code harness session binding (`procs.py:447-472`).
pub fn harness_session(
    home: &Path,
    pid: u32,
    start: &str,
    config: &SessionConfig,
) -> SessionLookup {
    let own = own_pid(pid, config);
    harness_session_with_own_pid(home, &own, start, config)
}

/// Like [`harness_session`], using an already-resolved [`OwnPid`] (e.g. from [`crate::census::ProcFs`]).
pub(crate) fn harness_session_with_own_pid(
    home: &Path,
    own: &OwnPid,
    start: &str,
    config: &SessionConfig,
) -> SessionLookup {
    let path = home
        .join(&config.sessions_dir)
        .join(format!("{}{}", own.pid, config.session_ext));
    let doc = match read_bounded(&path, config.max_session_file_bytes).and_then(|bytes| decode_json_object(&path, &bytes)) {
        Ok(doc) => doc,
        Err(outcome) => return outcome,
    };
    if !json_pid_matches(doc.get("pid"), own.pid) {
        return SessionLookup::Empty;
    }
    if let Some(ref namespace) = own.namespace {
        if namespace.is_empty() {
            return SessionLookup::Empty;
        }
        let expected_suffix = format!("{}{namespace}", config.pid_domain_sep);
        let domain_ok = doc
            .get("pidDomain")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|domain| domain.ends_with(&expected_suffix));
        if !domain_ok {
            return SessionLookup::Empty;
        }
    }
    if let Some(proc_start) = doc.get("procStart") {
        if !proc_start.is_null() && !json_scalar_matches_str(proc_start, start) {
            return SessionLookup::Empty;
        }
    }
    found(doc.get("sessionId"), SessionVia::Harness, own.pid, path)
}

/// Census policy keeping gen3's action (procs.py:884-894): the row's session is the id when `Found` and none for every
/// other outcome, because gen3's readers turn absent, empty and unreadable alike into None (procs.py:422-423, 463-472,
/// 520-529). The lookup keeps the three apart; this policy is the one place the difference is dropped. Claude composes
/// hook first, then harness (procs.py:889): `gen3_session_action(&hook).or_else(|| gen3_session_action(&harness))`.
/// Printed differences that remain are rows in `ledger/divergences.jsonl` (`duty2-sessions-*`).
pub fn gen3_session_action(lookup: &SessionLookup) -> Option<&str> {
    match lookup {
        SessionLookup::Found(info) => Some(info.session_id.as_str()),
        SessionLookup::Absent | SessionLookup::Empty | SessionLookup::Unreadable(_) => None,
    }
}

/// Read `<proc>/<pid>/fd/*` for Codex's open `rollout-*.jsonl` descriptor (`procs.py:519-532`).
pub fn codex_session(pid: u32, config: &SessionConfig) -> SessionLookup {
    codex_session_with_reader(pid, config, &FsFdReader)
}

/// Like [`codex_session`], using an explicit [`FdDirReader`].
pub fn codex_session_with_reader<R: FdDirReader>(
    pid: u32,
    config: &SessionConfig,
    reader: &R,
) -> SessionLookup {
    let fd_dir = config
        .proc_root
        .join(pid.to_string())
        .join(&config.proc_fd_subdir);
    let names = match reader.list_fds(&fd_dir) {
        Ok(names) => names,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return SessionLookup::Absent,
        Err(err) => {
            return SessionLookup::Unreadable(format!("cannot list {}: {err}", fd_dir.display()));
        }
    };
    let mut first_fd_err: Option<(String, io::Error)> = None;
    let mut fd_err_count: usize = 0;
    for name in names {
        let fd_path = fd_dir.join(&name);
        match reader.read_fd_link(&fd_path) {
            Ok(target) => {
                if let Some(session_id) = extract_rollout_session_id(&target, config) {
                    return SessionLookup::Found(SessionInfo {
                        session_id,
                        via: SessionVia::Rollout,
                        pid,
                        source: Some(target),
                    });
                }
            }
            Err(err) => {
                fd_err_count += 1;
                if first_fd_err.is_none() {
                    first_fd_err = Some((name, err));
                }
            }
        }
    }
    if let Some((name, err)) = first_fd_err {
        return SessionLookup::Unreadable(format!(
            "fd closed or unreadable mid-read in {} ({fd_err_count} failed, first fd {name}: {err})",
            fd_dir.display()
        ));
    }
    SessionLookup::Empty
}

/// Read `<state_dir>/harness-sessions/<pid>.json` filed by the hook host (`procs.py:414-427`).
pub fn hook_session(
    state_dir: &Path,
    pid: u32,
    start: &str,
    config: &SessionConfig,
) -> SessionLookup {
    let path = state_dir
        .join(&config.hook_sessions_dir)
        .join(format!("{pid}{}", config.session_ext));
    let doc = match read_bounded(&path, config.max_session_file_bytes).and_then(|bytes| decode_json_object(&path, &bytes)) {
        Ok(doc) => doc,
        Err(outcome) => return outcome,
    };
    if !json_pid_matches(doc.get("pid"), pid) {
        return SessionLookup::Empty;
    }
    let start_ok = doc
        .get("start")
        .is_some_and(|val| !val.is_null() && json_scalar_matches_str(val, start));
    if !start_ok {
        return SessionLookup::Empty;
    }
    found(doc.get("session"), SessionVia::Hook, pid, path)
}

/// Build `cv` listing argv (gen3 `487ec3664076`): unfrozen for newest listing; `--frozen` only for `all_view`.
pub fn cv_list_argv(limit: usize, all_view: bool) -> Vec<String> {
    let mut argv = if all_view { vec!["--frozen".into()] } else { Vec::with_capacity(4) };
    argv.extend(["ls".into(), "--json".into(), "--limit".into(), limit.to_string()]);
    argv
}

/// Default upper bound for `cv` subprocess reads when a caller passes no explicit timeout.
pub const CV_DEFAULT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
/// Cap on `cv` stdout/stderr bytes read into memory.
pub const CV_MAX_OUTPUT_BYTES: usize = 32 << 20;

/// Run one `cv` listing read, setting `TMPDIR` when `tmpdir` is configured.
pub fn cv_list(cv_exe: &str, limit: usize, all_view: bool, tmpdir: Option<&str>) -> Result<Vec<serde_json::Value>, String> {
    cv_run(cv_exe, &cv_list_argv(limit, all_view), tmpdir, Some(CV_DEFAULT_TIMEOUT), None)
}

/// gen3 sessions/catalog.py CV_CLAUSE: what a cv read says when cv is not installed.
pub const CV_CLAUSE: &str = "cv is not installed — it installs from https://github.com/emberian/cv";

/// The exit the hub's cv wrapper refuses with when another cv read holds its lock past `CV_LOCK_WAIT_S` (HUB_CV_BUSY).
pub const CV_BUSY_EXIT: i32 = 75;

/// What [`cv_run`] answers for [`CV_BUSY_EXIT`]: the read did not run, another cv read held the hub's lock.
pub const CV_BUSY: &str = "cv busy: another cv read held the hub's cv lock (exit 75, HUB_CV_BUSY)";

/// The one cv runner: `cv ARGV` with stdin empty and TMPDIR set to `tmpdir` (`sessions.cv_tmpdir`) only when that is a
/// directory here (gen3 `with_cv_tmpdir`: a path that is not there is no cure, cv would fail its copy), bounded by
/// `timeout` (defaulting to [`CV_DEFAULT_TIMEOUT`]), capped at [`CV_MAX_OUTPUT_BYTES`], and `CV_LOCK_WAIT_S` set to
/// `lock_wait_s` when one is given: how long the hub's cv wrapper waits for another cv read's lock before it refuses
/// (12-07: the clock's cv source waited the wrapper's 30 s default on the bones clock thread behind cv-index's 70 to
/// 95 s pass). Its JSON list, or why it did not answer: [`CV_CLAUSE`] when cv is not on PATH, [`CV_BUSY`] when the
/// lock was held.
pub fn cv_run(cv_exe: &str, argv: &[String], tmpdir: Option<&str>, timeout: Option<std::time::Duration>, lock_wait_s: Option<f64>) -> Result<Vec<serde_json::Value>, String> {
    let mut cmd = std::process::Command::new(cv_exe);
    cmd.args(argv);
    if let Some(wait) = lock_wait_s.filter(|w| w.is_finite() && *w >= 0.0) { cmd.env("CV_LOCK_WAIT_S", format!("{wait}")); }
    if let Some(dir) = tmpdir.map(str::trim).filter(|s| !s.is_empty() && Path::new(s).is_dir()) { cmd.env("TMPDIR", dir); }
    let absent = |e: &io::Error| if e.kind() == io::ErrorKind::NotFound { CV_CLAUSE.to_owned() } else { format!("cv exec failed: {e}") };
    let limit = timeout.unwrap_or(CV_DEFAULT_TIMEOUT);
    let got = fleetd_infra::child::capped(&mut cmd, None, limit, CV_MAX_OUTPUT_BYTES).map_err(|e| absent(&e))?;
    if !got.finished() { return Err("cv ls: Timeout".into()); }
    if got.code() == Some(CV_BUSY_EXIT) { return Err(CV_BUSY.to_owned()); }
    if !got.ok() {
        return Err(format!("cv exited exit {}", got.code().map_or("?".into(), |c| c.to_string())));
    }
    fleetd_infra::json::decode::<serde_json::Value>(&got.out).map_err(|e| format!("cv output: {e}"))?
        .as_array().cloned().ok_or_else(|| "cv output is not a JSON list".to_owned())
}

/// One unfrozen `cv` poll pass (`487ec3664076`): dedupes duplicate session ids to their newest update before advancing watermark.
pub fn cv_poll(state_path: &Path, cv_exe: &str, limit: usize, tmpdir: Option<&str>) -> Result<Vec<serde_json::Value>, String> {
    let rows = cv_list(cv_exe, limit, false, tmpdir)?;
    let mut seen: std::collections::BTreeMap<String, f64> = match crate::wake::read::read_regular(state_path)? {
        Some(bytes) => fleetd_infra::json::decode(&bytes).map_err(|e| format!("cv watermark: {e}"))?,
        None => std::collections::BTreeMap::new(),
    };
    let mut newest: std::collections::BTreeMap<String, (f64, serde_json::Value)> = std::collections::BTreeMap::new();
    for row in rows {
        let (Some(sid), Some(ts)) = (row.get("id").and_then(serde_json::Value::as_str).filter(|s| !s.is_empty()),
            row.get("updated_at").and_then(serde_json::Value::as_str).and_then(crate::fold::parse_iso8601)) else { continue };
        if newest.get(sid).is_none_or(|(prev, _)| ts > *prev) { newest.insert(sid.to_owned(), (ts, row)); }
    }
    let mut edges = Vec::new();
    for (sid, (ts, row)) in newest {
        if seen.get(&sid).is_none_or(|&prev| ts > prev) { seen.insert(sid, ts); edges.push(row); }
    }
    if let Some(parent) = state_path.parent() { let _ = std::fs::create_dir_all(parent); }
    let encoded = serde_json::to_vec(&seen).map_err(|e| format!("cv watermark encode: {e}"))?;
    fleetd_infra::fs::replace_atomic(state_path, &encoded, fleetd_infra::fs::ReplaceOptions { mode: 0o600 }).map_err(|e| format!("cv watermark write: {e}"))?;
    Ok(edges)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::fs;
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "fleetd-seats-sessions-{label}-{}-{seq}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create temp test dir");
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn positive_control_valid_harness_and_codex_sessions_admitted_and_parsed() {
        // Expected values verified by running Gen3 fleetd/seats/procs.py on identical fixtures:
        //   harness_valid -> '11111111-2222-3333-4444-555555555555'
        //   codex_valid   -> '0194a1b2-c3d4-7e5f-8a9b-0123456789ab'
        let td = TempDir::new("positive-control");
        let home = td.path.join("home");
        let proc = td.path.join("proc");
        fs::create_dir_all(home.join("sessions")).unwrap();
        fs::create_dir_all(proc.join("1234/fd")).unwrap();

        let sid_harness = "11111111-2222-3333-4444-555555555555";
        let harness_file = home.join("sessions/1234.json");
        fs::write(
            &harness_file,
            serde_json::json!({"pid":1234,"procStart":987654,"sessionId":sid_harness}).to_string(),
        )
        .unwrap();

        let sid_codex = "0194a1b2-c3d4-7e5f-8a9b-0123456789ab";
        let rollout_target = PathBuf::from(format!(
            "/tmp/sessions/rollout-2026-12-03T01-02-03-{sid_codex}.jsonl"
        ));
        symlink(&rollout_target, proc.join("1234/fd/12")).unwrap();

        let cfg = SessionConfig::with_proc_root(&proc);

        assert_eq!(
            harness_session(&home, 1234, "987654", &cfg),
            SessionLookup::Found(SessionInfo {
                session_id: sid_harness.to_owned(),
                via: SessionVia::Harness,
                pid: 1234,
                source: Some(harness_file),
            })
        );
        assert_eq!(
            codex_session(1234, &cfg),
            SessionLookup::Found(SessionInfo {
                session_id: sid_codex.to_owned(),
                via: SessionVia::Rollout,
                pid: 1234,
                source: Some(rollout_target),
            })
        );
    }

    #[test]
    fn harness_session_keeps_absent_empty_unreadable_distinct() {
        let td = TempDir::new("harness-three-states");
        let home = td.path.join("home");
        let proc = td.path.join("proc");
        fs::create_dir_all(home.join("sessions")).unwrap();
        fs::create_dir_all(&proc).unwrap();
        let cfg = SessionConfig::with_proc_root(&proc);

        // Absent: no session file for pid 4040
        assert_eq!(
            harness_session(&home, 4040, "1", &cfg),
            SessionLookup::Absent
        );

        // Empty: file exists and is readable, but empty / no matching record
        fs::write(home.join("sessions/1001.json"), "").unwrap();
        assert_eq!(
            harness_session(&home, 1001, "1", &cfg),
            SessionLookup::Empty
        );

        fs::write(home.join("sessions/1002.json"), "{}").unwrap();
        assert_eq!(
            harness_session(&home, 1002, "1", &cfg),
            SessionLookup::Empty
        );

        // Unreadable: invalid JSON
        fs::write(home.join("sessions/1003.json"), "{broken").unwrap();
        assert!(matches!(
            harness_session(&home, 1003, "1", &cfg),
            SessionLookup::Unreadable(_)
        ));

        // Unreadable: non-object JSON
        fs::write(home.join("sessions/1004.json"), "[1,2,3]").unwrap();
        assert!(matches!(
            harness_session(&home, 1004, "1", &cfg),
            SessionLookup::Unreadable(_)
        ));

        // Unreadable: permission denied (only asserted when non-root)
        let denied = home.join("sessions/1005.json");
        fs::write(
            &denied,
            r#"{"pid":1005,"sessionId":"11111111-2222-3333-4444-555555555555"}"#,
        )
        .unwrap();
        fs::set_permissions(&denied, fs::Permissions::from_mode(0o000)).unwrap();
        let res = harness_session(&home, 1005, "1", &cfg);
        fs::set_permissions(&denied, fs::Permissions::from_mode(0o600)).unwrap();
        if fs::read(&denied).is_ok() {
            // Re-check only if we are not running as root where chmod 000 is still readable.
            let is_root = matches!(res, SessionLookup::Found(_));
            if !is_root {
                assert!(matches!(res, SessionLookup::Unreadable(_)));
            }
        }
    }

    #[test]
    fn harness_session_matches_gen3_validation_and_namespace_rules() {
        // Expected outputs verified by running Gen3 fleetd/seats/procs.py:
        //   harness_no_procStart    -> '11111111-2222-3333-4444-555555555555'
        //   harness_wrong_start     -> None (Empty in Gen5)
        //   harness_wrong_pid       -> None (Empty in Gen5)
        //   harness_upper_uuid      -> None (Empty in Gen5)
        //   own_pid_ns              -> (2, 'pid:[4026532200]')
        //   harness_ns_valid        -> '11111111-2222-3333-4444-555555555555'
        //   harness_ns_wrong_domain -> None (Empty in Gen5)
        let td = TempDir::new("harness-gen3-rules");
        let home = td.path.join("home");
        let proc = td.path.join("proc");
        fs::create_dir_all(home.join("sessions")).unwrap();
        fs::create_dir_all(proc.join("5000/ns")).unwrap();
        let cfg = SessionConfig::with_proc_root(&proc);
        let sid = "11111111-2222-3333-4444-555555555555";

        // No procStart in JSON -> admitted
        fs::write(
            home.join("sessions/1235.json"),
            serde_json::json!({"pid":1235,"sessionId":sid}).to_string(),
        )
        .unwrap();
        assert!(matches!(
            harness_session(&home, 1235, "987654", &cfg),
            SessionLookup::Found(ref info) if info.session_id == sid
        ));

        // Wrong procStart -> Empty
        fs::write(
            home.join("sessions/1234.json"),
            serde_json::json!({"pid":1234,"procStart":987654,"sessionId":sid}).to_string(),
        )
        .unwrap();
        assert_eq!(
            harness_session(&home, 1234, "999999", &cfg),
            SessionLookup::Empty
        );

        // Wrong pid -> Empty
        fs::write(
            home.join("sessions/1236.json"),
            serde_json::json!({"pid":9999,"sessionId":sid}).to_string(),
        )
        .unwrap();
        assert_eq!(
            harness_session(&home, 1236, "987654", &cfg),
            SessionLookup::Empty
        );

        // Uppercase UUID -> Empty (Gen3 SESSION_ID is strictly lowercase hex)
        fs::write(
            home.join("sessions/1237.json"),
            r#"{"pid":1237,"sessionId":"11111111-2222-3333-4444-55555555555A"}"#,
        )
        .unwrap();
        assert_eq!(
            harness_session(&home, 1237, "987654", &cfg),
            SessionLookup::Empty
        );

        // Child PID namespace: NSpid: 5000 2, ns/pid -> pid:[4026532200]
        fs::write(proc.join("5000/status"), "Name:\tclaude\nNSpid:\t5000\t2\n").unwrap();
        symlink("pid:[4026532200]", proc.join("5000/ns/pid")).unwrap();
        assert_eq!(
            own_pid(5000, &cfg),
            OwnPid {
                pid: 2,
                namespace: Some("pid:[4026532200]".to_owned()),
            }
        );

        let ns_file = home.join("sessions/2.json");
        fs::write(
            &ns_file,
            serde_json::json!({"pid":2,"pidDomain":"host:pid:[4026532200]","procStart":777,"sessionId":sid}).to_string(),
        )
        .unwrap();
        assert_eq!(
            harness_session(&home, 5000, "777", &cfg),
            SessionLookup::Found(SessionInfo {
                session_id: sid.to_owned(),
                via: SessionVia::Harness,
                pid: 2,
                source: Some(ns_file.clone()),
            })
        );

        // Wrong pidDomain -> Empty
        fs::write(
            &ns_file,
            serde_json::json!({"pid":2,"pidDomain":"host:pid:[9999999999]","procStart":777,"sessionId":sid}).to_string(),
        )
        .unwrap();
        assert_eq!(
            harness_session(&home, 5000, "777", &cfg),
            SessionLookup::Empty
        );
    }

    #[test]
    fn codex_session_keeps_absent_empty_and_short_rollout_distinct() {
        let td = TempDir::new("codex-states");
        let proc = td.path.join("proc");
        fs::create_dir_all(proc.join("1235/fd")).unwrap();
        fs::create_dir_all(proc.join("1236/fd")).unwrap();
        let cfg = SessionConfig::with_proc_root(&proc);

        // Absent pid
        assert_eq!(codex_session(4040, &cfg), SessionLookup::Absent);

        // Short rollout filename (len <= 42) -> Empty (matches Gen3 codex_short: None)
        symlink("/tmp/rollout-short.jsonl", proc.join("1235/fd/3")).unwrap();
        assert_eq!(codex_session(1235, &cfg), SessionLookup::Empty);

        // Non-rollout fd only -> Empty (matches Gen3 codex_empty: None)
        symlink("/dev/pts/1", proc.join("1236/fd/0")).unwrap();
        assert_eq!(codex_session(1236, &cfg), SessionLookup::Empty);
    }

    #[test]
    fn codex_session_fd_closed_mid_read_returns_unreadable_never_panics_or_empty() {
        // Hazard tooth: an open rollout fd disappears between list_fds and read_fd_link
        // (real OS ENOENT after unlinking the symlink on disk right before read_link).
        // Gen3 silently swallows this via `except OSError: continue` and returns None.
        // Gen5 MUST return SessionLookup::Unreadable(_) so callers know the scan was incomplete.
        let td = TempDir::new("codex-fd-closed-mid-read");
        let proc = td.path.join("proc");
        let fd_dir = proc.join("7001/fd");
        fs::create_dir_all(&fd_dir).unwrap();
        let vanishing_fd = fd_dir.join("7");
        symlink(
            "/tmp/sessions/rollout-2026-12-03-0194a1b2-c3d4-7e5f-8a9b-0123456789ab.jsonl",
            &vanishing_fd,
        )
        .unwrap();

        struct UnlinkBeforeReadlink {
            target: PathBuf,
            unlinked: RefCell<bool>,
        }

        impl FdDirReader for UnlinkBeforeReadlink {
            fn list_fds(&self, fd_dir: &Path) -> io::Result<Vec<String>> {
                FsFdReader.list_fds(fd_dir)
            }

            fn read_fd_link(&self, fd_path: &Path) -> io::Result<PathBuf> {
                if fd_path == self.target && !*self.unlinked.borrow() {
                    *self.unlinked.borrow_mut() = true;
                    fs::remove_file(&self.target)?;
                }
                FsFdReader.read_fd_link(fd_path)
            }
        }

        let reader = UnlinkBeforeReadlink {
            target: vanishing_fd,
            unlinked: RefCell::new(false),
        };
        let cfg = SessionConfig::with_proc_root(&proc);
        let outcome = codex_session_with_reader(7001, &cfg, &reader);
        assert!(
            matches!(outcome, SessionLookup::Unreadable(ref why) if why.contains("mid-read")),
            "expected Unreadable(mid-read), got {outcome:?}"
        );
    }

    #[test]
    fn codex_session_ebadf_mid_read_returns_unreadable_but_live_rollout_still_wins() {
        struct EbadfReader {
            has_live_rollout: bool,
        }

        impl FdDirReader for EbadfReader {
            fn list_fds(&self, _fd_dir: &Path) -> io::Result<Vec<String>> {
                if self.has_live_rollout {
                    Ok(vec!["5".to_owned(), "9".to_owned()])
                } else {
                    Ok(vec!["5".to_owned()])
                }
            }

            fn read_fd_link(&self, fd_path: &Path) -> io::Result<PathBuf> {
                if fd_path.ends_with("5") {
                    Err(io::Error::from_raw_os_error(9)) // EBADF
                } else {
                    Ok(PathBuf::from(
                        "/tmp/rollout-2026-12-03-0194a1b2-c3d4-7e5f-8a9b-0123456789ab.jsonl",
                    ))
                }
            }
        }

        let cfg = SessionConfig::with_proc_root("/proc");

        // Only EBADF fd -> Unreadable
        let bad_only = codex_session_with_reader(
            8001,
            &cfg,
            &EbadfReader {
                has_live_rollout: false,
            },
        );
        assert!(matches!(bad_only, SessionLookup::Unreadable(_)));

        // Unrelated EBADF fd + live rollout fd -> Found
        let with_live = codex_session_with_reader(
            8001,
            &cfg,
            &EbadfReader {
                has_live_rollout: true,
            },
        );
        assert!(matches!(
            with_live,
            SessionLookup::Found(ref info) if info.session_id == "0194a1b2-c3d4-7e5f-8a9b-0123456789ab"
        ));
    }

    #[test]
    fn hook_session_matches_gen3_and_separates_states() {
        let td = TempDir::new("hook-session");
        let state_dir = td.path.join("state");
        fs::create_dir_all(state_dir.join("harness-sessions")).unwrap();
        let cfg = SessionConfig::default();
        let sid = "11111111-2222-3333-4444-555555555555";

        // Absent
        assert_eq!(
            hook_session(&state_dir, 9999, "1", &cfg),
            SessionLookup::Absent
        );

        // Valid (matches Gen3 hook_valid)
        let path = state_dir.join("harness-sessions/1234.json");
        fs::write(
            &path,
            serde_json::json!({"pid":1234,"start":"987654","session":sid,"seat":"neon","at":1700000000.0}).to_string(),
        )
        .unwrap();
        assert_eq!(
            hook_session(&state_dir, 1234, "987654", &cfg),
            SessionLookup::Found(SessionInfo {
                session_id: sid.to_owned(),
                via: SessionVia::Hook,
                pid: 1234,
                source: Some(path),
            })
        );

        // Wrong start (matches Gen3 hook_wrong_start -> None / Empty)
        assert_eq!(
            hook_session(&state_dir, 1234, "111111", &cfg),
            SessionLookup::Empty
        );

        // Corrupt JSON -> Unreadable
        fs::write(state_dir.join("harness-sessions/1235.json"), "not-json").unwrap();
        assert!(matches!(
            hook_session(&state_dir, 1235, "1", &cfg),
            SessionLookup::Unreadable(_)
        ));
    }

    #[test]
    fn own_pid_reads_nspid_past_a_non_utf8_status_name() {
        // Gen3 own_pid reads /proc/<pid>/status as bytes (procs.py:368-372). Run on this fixture (Name has byte 0xff):
        //   own_pid(5000)          -> (2, 'pid:[4026532200]')
        //   harness_session(5000)  -> '11111111-2222-3333-4444-555555555555' (sessions/2.json, not the decoy 5000.json)
        let td = TempDir::new("own-pid-non-utf8");
        let home = td.path.join("home");
        let proc = td.path.join("proc");
        fs::create_dir_all(home.join("sessions")).unwrap();
        fs::create_dir_all(proc.join("5000/ns")).unwrap();
        fs::write(
            proc.join("5000/status"),
            b"Name:\tcl\xffaude\nNSpid:\t5000\t2\n",
        )
        .unwrap();
        symlink("pid:[4026532200]", proc.join("5000/ns/pid")).unwrap();
        let sid = "11111111-2222-3333-4444-555555555555";
        fs::write(
            home.join("sessions/2.json"),
            serde_json::json!({"pid":2,"pidDomain":"host:pid:[4026532200]","sessionId":sid}).to_string(),
        )
        .unwrap();
        fs::write(
            home.join("sessions/5000.json"),
            r#"{"pid":5000,"sessionId":"22222222-2222-3333-4444-555555555555"}"#,
        )
        .unwrap();
        let cfg = SessionConfig::with_proc_root(&proc);
        assert_eq!(
            own_pid(5000, &cfg),
            OwnPid {
                pid: 2,
                namespace: Some("pid:[4026532200]".to_owned()),
            }
        );
        assert!(matches!(
            harness_session(&home, 5000, "777", &cfg),
            SessionLookup::Found(ref info) if info.session_id == sid && info.pid == 2
        ));
    }

    #[test]
    fn record_pid_compares_as_a_python_number() {
        // Gen3 compares doc.get("pid") != pid (procs.py:465, :424), Python numeric equality. Run:
        //   harness {"pid":1003.0}  -> sid        harness {"pid":true} for pid 1 -> sid
        //   harness {"pid":"1003"}  -> None       hook {"pid":2002.0,"start":"777"} -> sid
        let td = TempDir::new("pid-python-number");
        let home = td.path.join("home");
        let state = td.path.join("state");
        fs::create_dir_all(home.join("sessions")).unwrap();
        fs::create_dir_all(state.join("harness-sessions")).unwrap();
        let cfg = SessionConfig::with_proc_root(td.path.join("noproc"));
        let sid = "11111111-2222-3333-4444-555555555555";
        fs::write(
            home.join("sessions/1003.json"),
            serde_json::json!({"pid":1003.0,"sessionId":sid}).to_string(),
        )
        .unwrap();
        fs::write(
            home.join("sessions/1.json"),
            serde_json::json!({"pid":true,"sessionId":sid}).to_string(),
        )
        .unwrap();
        fs::write(
            home.join("sessions/1004.json"),
            serde_json::json!({"pid":"1004","sessionId":sid}).to_string(),
        )
        .unwrap();
        fs::write(
            state.join("harness-sessions/2002.json"),
            serde_json::json!({"pid":2002.0,"start":"777","session":sid}).to_string(),
        )
        .unwrap();
        let found =
            |res: SessionLookup| matches!(res, SessionLookup::Found(ref i) if i.session_id == sid);
        assert!(found(harness_session(&home, 1003, "777", &cfg)));
        assert!(found(harness_session(&home, 1, "777", &cfg)));
        assert_eq!(
            harness_session(&home, 1004, "777", &cfg),
            SessionLookup::Empty
        );
        assert!(found(hook_session(&state, 2002, "777", &cfg)));
    }

    #[test]
    fn codex_session_scans_fds_in_procfs_numeric_order() {
        // Gen3 takes the first rollout in os.listdir order (procs.py:524-529); procfs lists fds in numeric order.
        // Run on a live process holding two rollouts open as fd 9 and fd 10 (gen3 codex_session(pid, "/proc")):
        //   listdir -> ['0', ..., '9', '10', '11']; codex_session -> '99999999-0000-0000-0000-000000000009'
        let td = TempDir::new("codex-fd-order");
        let proc = td.path.join("proc");
        fs::create_dir_all(proc.join("3000/fd")).unwrap();
        symlink(
            "/x/rollout-2026-12-03T01-02-03-99999999-0000-0000-0000-000000000009.jsonl",
            proc.join("3000/fd/9"),
        )
        .unwrap();
        symlink(
            "/x/rollout-2026-12-03T01-02-03-10101010-0000-0000-0000-000000000010.jsonl",
            proc.join("3000/fd/10"),
        )
        .unwrap();
        let cfg = SessionConfig::with_proc_root(&proc);
        assert!(matches!(
            codex_session(3000, &cfg),
            SessionLookup::Found(ref info) if info.session_id == "99999999-0000-0000-0000-000000000009"
        ));
    }

    #[test]
    fn census_policy_keeps_gen3_action_and_pins_declared_divergences() {
        // Gen3 action (procs.py:422-423, 463-464): absent, empty and unreadable all read None. Run on these fixtures:
        //   absent -> None, "" -> None, "{broken" -> None, valid -> sid.
        // Declared divergences (ledger/divergences.jsonl), gen3 run on the same bytes:
        //   sessionId "<sid>\n" -> '<sid>\n' (SESSION_ID's $ admits a final newline, procs.py:360/471)
        //   NaN in another field -> sid;  a lone surrogate escape -> sid;  a 1 MiB + 10 byte record -> sid
        let td = TempDir::new("census-policy");
        let home = td.path.join("home");
        fs::create_dir_all(home.join("sessions")).unwrap();
        let cfg = SessionConfig::with_proc_root(td.path.join("noproc"));
        let sid = "11111111-2222-3333-4444-555555555555";
        let put = |pid: u32, body: String| {
            fs::write(home.join(format!("sessions/{pid}.json")), body).unwrap()
        };
        put(1001, String::new());
        put(1002, "{broken".to_owned());
        put(1003, serde_json::json!({"pid":1003,"sessionId":sid}).to_string());
        put(
            1004,
            serde_json::json!({"pid":1004,"sessionId":format!("{sid}\n")}).to_string(),
        );
        // Deliberately malformed JSON, kept as a plain raw literal: `NaN` is not a JSON number and a lone
        // surrogate escape is not a JSON string, so `serde_json::json!` cannot spell either -- and must not,
        // since the point IS the malformed bytes. gen5 must read both as Unreadable where gen3's lenient
        // `json.load` admits them (duty2-sessions-strict-decode). No format string builds these.
        put(
            1005,
            r#"{"pid":1005,"x":NaN,"sessionId":"11111111-2222-3333-4444-555555555555"}"#.to_owned(),
        );
        put(
            1006,
            r#"{"pid":1006,"x":"\ud800","sessionId":"11111111-2222-3333-4444-555555555555"}"#.to_owned(),
        );
        put(
            1007,
            serde_json::json!({"pid":1007,"pad":"x".repeat(1024 * 1024 + 10),"sessionId":sid})
                .to_string(),
        );
        let look = |pid: u32| harness_session(&home, pid, "777", &cfg);

        let absent = look(4040);
        let unreadable = look(1002);
        assert_eq!(absent, SessionLookup::Absent);
        assert_eq!(look(1001), SessionLookup::Empty);
        assert!(matches!(unreadable, SessionLookup::Unreadable(_)));
        assert_ne!(absent, unreadable);
        for outcome in [&absent, &look(1001), &unreadable] {
            assert_eq!(gen3_session_action(outcome), None);
        }
        assert_eq!(gen3_session_action(&look(1003)), Some(sid));

        // duty2-sessions-id-final-newline: gen5 refuses the id gen3 returns with its newline.
        assert_eq!(look(1004), SessionLookup::Empty);
        // duty2-sessions-strict-decode: gen5 cannot read what gen3's lenient json.load admits.
        for pid in [1005, 1006, 1007] {
            let outcome = look(pid);
            assert!(
                matches!(outcome, SessionLookup::Unreadable(_)),
                "pid {pid}: {outcome:?}"
            );
            assert_eq!(gen3_session_action(&outcome), None);
        }
    }

    #[test]
    fn cv_list_bounds_stalling_and_oversized_cv() {
        let td = TempDir::new("cv-wave2");
        let pid_file = td.path.join("cv.pid");
        let hang_exe = td.path.join("fake-cv-hang");
        fs::write(
            &hang_exe,
            format!("#!/bin/sh\nsleep 60 & echo $! > {}\nwait\n", pid_file.display()),
        )
        .unwrap();
        let mut perms = fs::metadata(&hang_exe).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&hang_exe, perms).unwrap();

        let hang_str = hang_exe.to_string_lossy().into_owned();
        let argv = cv_list_argv(10, false);
        let hang_res = cv_run(&hang_str, &argv, None, Some(std::time::Duration::from_millis(250)), None);
        let pid: i32 = fs::read_to_string(&pid_file)
            .ok()
            .and_then(|t| t.trim().parse().ok())
            .expect("cv grandchild pid recorded");
        let until = std::time::Instant::now() + std::time::Duration::from_secs(1);
        let mut dead = false;
        while std::time::Instant::now() < until {
            let state = fs::read_to_string(format!("/proc/{pid}/stat"))
                .ok()
                .and_then(|s| s.rsplit_once(") ").and_then(|(_, rest)| rest.chars().next()));
            if matches!(state, None | Some('Z') | Some('X')) {
                dead = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        if !dead {
            let _ = std::process::Command::new("kill").args(["-9", &pid.to_string()]).status();
        }
        assert!(hang_res.is_err(), "stalling cv must time out: {hang_res:?}");
        assert!(dead, "stalling cv grandchild {pid} must be killed at timeout");

        let huge_exe = td.path.join("fake-cv-huge");
        fs::write(
            &huge_exe,
            "#!/bin/sh\nprintf '[\"'\ndd if=/dev/zero bs=1048576 count=34 2>/dev/null | tr '\\0' 'a'\nprintf '\"]'\n",
        )
        .unwrap();
        let mut perms2 = fs::metadata(&huge_exe).unwrap().permissions();
        perms2.set_mode(0o755);
        fs::set_permissions(&huge_exe, perms2).unwrap();
        let huge_res = cv_list(&huge_exe.to_string_lossy(), 10, false, None);
        assert!(
            huge_res.is_err(),
            "oversized 34 MiB cv stdout must be capped and rejected, got Ok"
        );
        let huge_none = cv_run(&huge_exe.to_string_lossy(), &argv, None, None, None);
        assert!(
            huge_none.is_err(),
            "cv_run(timeout=None) must also cap stdout at CV_MAX_OUTPUT_BYTES"
        );
    }

    #[test]
    fn cv_run_bounds_the_hub_lock_wait_and_names_a_busy_refusal() {
        // 12-07 (lane gen5-beacon-cv-cost-1207): the clock's cv source waited the hub wrapper's 30 s CV_LOCK_WAIT_S default
        // on the bones clock's one thread. The runner hands the wrapper the caller's bound and names its exit 75 refusal.
        let dir = TempDir::new("cv-lock");
        let cv = dir.path.join("cv");
        fs::write(&cv, r#"#!/bin/sh
echo "[{\"wait\": \"$CV_LOCK_WAIT_S\"}]"
"#).unwrap();
        fs::set_permissions(&cv, fs::Permissions::from_mode(0o755)).unwrap();
        let exe = cv.to_str().unwrap();
        let limit = Some(std::time::Duration::from_secs(10));
        let rows = cv_run(exe, &["ls".into()], None, limit, Some(2.0)).unwrap();
        assert_eq!(rows, vec![serde_json::json!({"wait": "2"})]);
        let refused = cv_run("/bin/sh", &["-c".into(), "exit 75".into()], None, limit, Some(0.0));
        assert_eq!(refused, Err(CV_BUSY.to_owned()));
    }
}
