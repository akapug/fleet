
use crate::error::{ChatError, Result};
use crate::store::canonical_json_bytes;
use fleetd_infra::crypto;
use fleetd_infra::fs::{read_regular, replace_atomic, replace_unsynced, ReplaceError, ReplaceOptions};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

pub const SETTINGS_FILE: &str = "agreement.json";
pub const SENT_FILE: &str = "agreement-sent.json";
pub const RECORD_MEMO_CAP: usize = 4096;
pub const PARK_S: f64 = 300.0;
pub const BACKOFF_CAP_S: f64 = 30.0;
pub const PUBLISH_FAILURE_CLASSES: [&str; 3] = ["launch", "exit", "unknown"];
pub const DEFAULT_FINAL_REFUSALS: [&str; 4] = [
    "RECORD_INVALID", "INVALID", "TOO_LARGE", "AGREEMENT_CONFLICT",
];
const KNOWN_SETTINGS: [&str; 9] = [
    "project", "repo", "min_seats", "client_root", "fabc",
    "publish_timeout_s", "publish_wait_s", "publish_attempts", "publish_final_refusals",
];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgreementSettings {
    pub project: Option<String>, pub repo: Option<String>, pub min_seats: usize,
    pub client_root: Option<String>, pub fabc: Option<String>,
    pub publish_timeout_s: f64, pub publish_wait_s: f64, pub publish_attempts: f64,
    pub publish_final_refusals: Vec<String>,
}

impl Default for AgreementSettings {
    fn default() -> Self {
        Self {
            project: None, repo: None, min_seats: 2, client_root: None, fabc: None,
            publish_timeout_s: 20.0, publish_wait_s: 0.5, publish_attempts: 3.0,
            publish_final_refusals: DEFAULT_FINAL_REFUSALS.iter().map(|s| (*s).into()).collect(),
        }
    }
}

impl AgreementSettings {
    pub fn publish_conf(&self) -> Value {
        json!({ "client_root": self.client_root, "fabc": self.fabc, "publish_timeout_s": self.publish_timeout_s,
                "publish_attempts": self.publish_attempts, "publish_final_refusals": self.publish_final_refusals })
    }
}

fn opt_s(map: &Map<String, Value>, k: &str, def: Option<String>) -> Result<Option<String>> {
    match map.get(k) {
        None => Ok(def),
        Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(ChatError::InvalidInput(format!("{SETTINGS_FILE}: {k} must be a string or null"))),
    }
}

fn opt_f(map: &Map<String, Value>, k: &str, def: f64) -> Result<f64> {
    match map.get(k) {
        None => Ok(def),
        Some(Value::Number(n)) => n.as_f64().filter(|v| v.is_finite() && *v >= 0.0)
            .ok_or_else(|| ChatError::InvalidInput(format!("{SETTINGS_FILE}: {k} must be a non-negative number"))),
        Some(_) => Err(ChatError::InvalidInput(format!("{SETTINGS_FILE}: {k} must be a number"))),
    }
}

/// Read `<root>/agreement.json` via `read_regular`, refusing unknown setting names.
pub fn load_settings(root: &Path) -> Result<AgreementSettings> {
    let bytes = match read_regular(&root.join(SETTINGS_FILE)) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(AgreementSettings::default()),
        Err(e) => return Err(ChatError::Io(e)),
    };
    let doc: Value = serde_json::from_slice(&bytes)?;
    let map = doc.as_object().ok_or_else(|| ChatError::InvalidInput(format!("{SETTINGS_FILE}: must be a JSON object")))?;
    let known: BTreeSet<&str> = KNOWN_SETTINGS.into_iter().collect();
    let mut unknown: Vec<&str> = map.keys().map(String::as_str).filter(|k| !known.contains(k)).collect();
    unknown.sort_unstable();
    if let Some(bad) = unknown.first() { return Err(ChatError::InvalidInput(format!("{SETTINGS_FILE}: unknown setting {bad}"))); }
    let def = AgreementSettings::default();
    let min_seats = match map.get("min_seats") {
        None => def.min_seats,
        Some(Value::Number(n)) => n.as_u64().and_then(|u| usize::try_from(u).ok()).ok_or_else(|| ChatError::InvalidInput(format!("{SETTINGS_FILE}: min_seats must be a non-negative integer")))?,
        Some(_) => return Err(ChatError::InvalidInput(format!("{SETTINGS_FILE}: min_seats must be an integer"))),
    };
    let publish_final_refusals = match map.get("publish_final_refusals") {
        None => def.publish_final_refusals,
        Some(Value::Null) => Vec::new(),
        Some(Value::Array(arr)) => arr.iter().map(|v| v.as_str().map(str::to_string).ok_or_else(|| ChatError::InvalidInput(format!("{SETTINGS_FILE}: publish_final_refusals entries must be strings")))).collect::<Result<Vec<_>>>()?,
        Some(_) => return Err(ChatError::InvalidInput(format!("{SETTINGS_FILE}: publish_final_refusals must be an array or null"))),
    };
    Ok(AgreementSettings {
        project: opt_s(map, "project", def.project)?, repo: opt_s(map, "repo", def.repo)?, min_seats,
        client_root: opt_s(map, "client_root", def.client_root)?, fabc: opt_s(map, "fabc", def.fabc)?,
        publish_timeout_s: opt_f(map, "publish_timeout_s", def.publish_timeout_s)?,
        publish_wait_s: opt_f(map, "publish_wait_s", def.publish_wait_s)?,
        publish_attempts: opt_f(map, "publish_attempts", def.publish_attempts)?, publish_final_refusals,
    })
}

pub fn expand_client_root(template: &str, project: Option<&str>) -> String {
    let replaced = template.replace("{project}", project.unwrap_or("None"));
    if replaced == "~" { return std::env::var("HOME").unwrap_or(replaced); }
    if let Some(rest) = replaced.strip_prefix("~/") {
        if let Ok(home) = std::env::var("HOME") { return format!("{}/{rest}", home.trim_end_matches('/')); }
    }
    replaced
}

pub fn failure_class(why: Option<&str>) -> &'static str {
    let text = why.unwrap_or("").trim();
    if text.is_empty() { return "unknown"; }
    if matches!(text, "OSError" | "TimeoutExpired" | "PermissionError" | "FileNotFoundError") { return "launch"; }
    let lower = text.to_ascii_lowercase();
    if lower.contains("exit") || lower.contains("refused") { "exit" } else { "unknown" }
}

fn is_word_byte(b: u8) -> bool { b.is_ascii_alphanumeric() || b == b'_' }

fn extract_refused_code(why: &str) -> Option<&str> {
    let bytes = why.as_bytes();
    let mut pos = 0;
    while pos + 8 < bytes.len() {
        let start = pos + why[pos..].find("REFUSED ")?;
        let code_start = start + 8;
        let mut code_end = code_start;
        while code_end < bytes.len() && (bytes[code_end].is_ascii_uppercase() || bytes[code_end] == b'_') { code_end += 1; }
        if (start == 0 || !is_word_byte(bytes[start - 1])) && code_end > code_start
            && (code_end == bytes.len() || !is_word_byte(bytes[code_end]))
        { return Some(&why[code_start..code_end]); }
        pos = start + 1;
    }
    None
}

pub fn final_refusal(why: Option<&str>, settings: &AgreementSettings) -> bool {
    extract_refused_code(why.unwrap_or("")).is_some_and(|c| settings.publish_final_refusals.iter().any(|x| x == c))
}

pub fn final_refusal_for_conf(why: Option<&str>, conf: &Value) -> bool {
    let Some(code) = extract_refused_code(why.unwrap_or("")) else { return false; };
    match conf.as_object().and_then(|m| m.get("publish_final_refusals")) {
        None => DEFAULT_FINAL_REFUSALS.contains(&code),
        Some(Value::Array(arr)) => arr.iter().any(|v| v.as_str() == Some(code)),
        Some(_) => false,
    }
}

pub fn record_words(text: &str) -> Result<String> {
    let mut doc: Value = serde_json::from_str(text)?;
    if let Some(obj) = doc.as_object_mut() { obj.remove("version"); obj.remove("issued_at"); }
    Ok(crypto::sha256_hex(&canonical_json_bytes(&doc)?))
}

fn record_version(text: &str) -> u64 {
    serde_json::from_str::<Value>(text).ok().and_then(|v| v.get("version").and_then(Value::as_u64)).unwrap_or(0)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedPayload { pub record: String, pub signature: String }

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishOutcome { pub sent: bool, pub why: Option<String> }

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishItem { pub project: String, pub repo: String, pub record: String, pub first: bool, pub ahead: bool }

pub type PublishHook = Arc<dyn Fn(&Value, &SignedPayload, Option<&str>) -> PublishOutcome + Send + Sync>;
pub type SignHook = Arc<dyn Fn(&Path, &str) -> Result<String> + Send + Sync>;
pub type SignerPubHook = Arc<dyn Fn(&Path) -> Result<String> + Send + Sync>;

fn io_err_name(err: &io::Error) -> &'static str {
    match err.kind() { io::ErrorKind::NotFound => "FileNotFoundError", io::ErrorKind::PermissionDenied => "PermissionError", _ => "OSError" }
}

fn fail_out(why: impl Into<String>) -> PublishOutcome { PublishOutcome { sent: false, why: Some(why.into()) } }

struct TempCleanup(PathBuf);
impl Drop for TempCleanup { fn drop(&mut self) { let _ = fs::remove_file(&self.0); } }

fn safe_duration_secs(secs: f64) -> Duration {
    fleetd_infra::time::safe_duration_secs(secs)
}

fn resolve_fabc_command(fabc: &str) -> std::result::Result<Command, &'static str> {
    if fabc.contains('/') {
        return match fs::metadata(fabc) {
            Err(e) => Err(io_err_name(&e)),
            Ok(m) if m.permissions().mode() & 0o111 != 0 => Ok(Command::new(fabc)),
            Ok(_) => { let mut c = Command::new("python3"); c.arg("-I").arg(fabc); Ok(c) }
        };
    }
    if let Some(path_env) = std::env::var_os("PATH").filter(|p| !p.is_empty()) {
        let mut any_possible = false;
        for dir in std::env::split_paths(&path_env) {
            let candidate = if dir.as_os_str().is_empty() { Path::new(".").join(fabc) } else { dir.join(fabc) };
            match fs::metadata(&candidate) {
                Ok(_) => { any_possible = true; break; }
                Err(e) if e.kind() == io::ErrorKind::PermissionDenied => { any_possible = true; break; }
                Err(_) => {}
            }
        }
        if !any_possible {
            return Err("FileNotFoundError");
        }
    }
    Ok(Command::new(fabc))
}

fn is_executable_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

fn find_executable_in_path(name: &str, path_env: Option<&OsStr>) -> Option<PathBuf> {
    let path_env = path_env.filter(|p| !p.is_empty())?;
    for dir in std::env::split_paths(path_env) {
        let candidate = if dir.as_os_str().is_empty() { Path::new(".").join(name) } else { dir.join(name) };
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn resolve_default_fabc_command_with_path(
    exe_path: Option<&Path>,
    path_env: Option<&OsStr>,
) -> std::result::Result<Command, &'static str> {
    if let Some(sibling) = exe_path
        .and_then(Path::parent)
        .filter(|dir| !dir.as_os_str().is_empty())
        .map(|dir| dir.join("fabclient"))
    {
        if is_executable_file(&sibling) {
            return Ok(Command::new(sibling));
        }
    }
    for name in ["fabclient", "fabc"] {
        if let Some(found) = find_executable_in_path(name, path_env) {
            return Ok(Command::new(found));
        }
    }
    Err("FileNotFoundError")
}

fn resolve_default_fabc_command(exe_path: Option<&Path>) -> std::result::Result<Command, &'static str> {
    let path_env = std::env::var_os("PATH");
    resolve_default_fabc_command_with_path(exe_path, path_env.as_deref())
}

fn publish_via_fabc_with_resolver(
    conf: &Value,
    signed: &SignedPayload,
    project: Option<&str>,
    resolve_default: impl FnOnce() -> std::result::Result<Command, &'static str>,
) -> PublishOutcome {
    let client_root = expand_client_root(conf.get("client_root").and_then(Value::as_str).unwrap_or(""), project);
    let timeout_s = conf.get("publish_timeout_s").and_then(Value::as_f64).filter(|v| v.is_finite() && *v > 0.0).unwrap_or(20.0);
    let resolved = match conf.get("fabc").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        Some(fabc) => resolve_fabc_command(fabc),
        None => resolve_default(),
    };
    let mut cmd = match resolved {
        Ok(c) => c,
        Err(why) => return fail_out(why),
    };
    let suffix = match crypto::random_bytes::<8>() { Ok(b) => crypto::hex_encode(&b), Err(e) => return fail_out(io_err_name(&e)) };
    let tmp = std::env::temp_dir().join(format!("fleetd-agr-{suffix}.json"));
    let payload = match serde_json::to_vec(signed) { Ok(b) => b, Err(e) => return fail_out(format!("ValueError: {e}")) };
    if let Err(e) = replace_unsynced(&tmp, &payload, ReplaceOptions { mode: 0o600 }) {
        let ioe = match e { ReplaceError::NotPublished(e) | ReplaceError::PublishedButNotSynced(e) => e };
        return fail_out(io_err_name(&ioe));
    }
    let _cleanup = TempCleanup(tmp.clone());
    const PUBLISH_STDERR_MAX_BYTES: usize = 1 << 20;
    cmd.args(["agreement", "publish", "--client-root", &client_root, "--file"]).arg(&tmp);
    let got = match fleetd_infra::child::capped(
        &mut cmd,
        None,
        safe_duration_secs(timeout_s),
        PUBLISH_STDERR_MAX_BYTES,
    ) {
        Ok(g) => g,
        Err(e) => return fail_out(io_err_name(&e)),
    };
    if !got.finished() {
        return fail_out("TimeoutExpired");
    }
    if got.ok() {
        return PublishOutcome { sent: true, why: None };
    }
    let err_text = got.err_text();
    fail_out(err_text.trim().chars().rev().take(300).collect::<Vec<_>>().into_iter().rev().collect::<String>())
}

pub fn publish_via_fabc(conf: &Value, signed: &SignedPayload, project: Option<&str>) -> PublishOutcome {
    publish_via_fabc_with_resolver(conf, signed, project, || {
        let exe_path = std::env::current_exe().ok();
        resolve_default_fabc_command(exe_path.as_deref())
    })
}

#[derive(Clone, Debug)]
struct QueueItem { words: String, version: u64, record: String, project: String, settings: Value, ahead: bool, tries: u32, due: Option<Instant> }
#[derive(Clone, Debug)]
struct SentEntry { words: String, version: u64, record: String }
#[derive(Clone, Debug)]
struct FailedEntry { words: String, why: String, when: Instant }

struct PublisherState {
    queue: Vec<(String, QueueItem)>, busy: Option<(String, QueueItem)>, sent: Vec<(String, SentEntry)>,
    observed: Vec<(String, u64)>, failed: BTreeMap<String, FailedEntry>, final_refused: BTreeMap<String, String>,
    held: BTreeSet<String>, publish_failures: BTreeMap<String, u64>, closed: bool, worker_running: bool,
    memo_dirty: bool, backoff_cap_s: f64, park_s: f64,
}

struct PublisherInner {
    root: PathBuf, path: PathBuf, state: Mutex<PublisherState>, cond: Condvar,
    publish_hook: PublishHook, sign_hook: SignHook, signer_pub_hook: SignerPubHook,
}

pub struct Publisher { inner: Arc<PublisherInner>, thread: Mutex<Option<JoinHandle<()>>> }

impl Drop for Publisher { fn drop(&mut self) { self.stop(); } }

impl Publisher {
    pub fn new(root: impl AsRef<Path>) -> Self {
        Self::with_hooks(root, Arc::new(publish_via_fabc), Arc::new(crate::agreement::sign_record_for_root), Arc::new(crate::agreement::signer_public_key_for_root))
    }

    pub fn with_hooks(root: impl AsRef<Path>, publish_hook: PublishHook, sign_hook: SignHook, signer_pub_hook: SignerPubHook) -> Self {
        let root_buf = root.as_ref().to_path_buf();
        let path = root_buf.join(SENT_FILE);
        let publish_failures = PUBLISH_FAILURE_CLASSES.iter().map(|k| ((*k).to_string(), 0)).collect();
        let mut state = PublisherState {
            queue: Vec::new(), busy: None, sent: Vec::new(), observed: Vec::new(), failed: BTreeMap::new(),
            final_refused: BTreeMap::new(), held: BTreeSet::new(), publish_failures, closed: false,
            worker_running: false, memo_dirty: false, backoff_cap_s: BACKOFF_CAP_S, park_s: PARK_S,
        };
        let _ = fleetd_infra::fs::reap_scratch(&path);
        load_memo(&path, &mut state);
        let p = Self {
            inner: Arc::new(PublisherInner { root: root_buf, path, state: Mutex::new(state), cond: Condvar::new(), publish_hook, sign_hook, signer_pub_hook }),
            thread: Mutex::new(None),
        };
        let need = {
            let mut st = p.inner.state.lock().expect("publisher lock");
            let n = !st.queue.is_empty() && !st.closed && !st.worker_running;
            if n { st.worker_running = true; }
            p.inner.cond.notify_all();
            n
        };
        if need { p.spawn_worker(); }
        p
    }

    pub fn set_backoff_cap_s(&self, seconds: f64) { self.inner.state.lock().expect("lock").backoff_cap_s = seconds; }
    pub fn set_park_s(&self, seconds: f64) { self.inner.state.lock().expect("lock").park_s = seconds; }
    pub fn publish_failures(&self) -> BTreeMap<String, u64> { self.inner.state.lock().expect("lock").publish_failures.clone() }
    pub fn is_busy(&self) -> bool { self.inner.state.lock().expect("lock").busy.is_some() }
    pub fn queue_len(&self) -> usize { self.inner.state.lock().expect("lock").queue.len() }
    pub fn queue_front_words(&self) -> Option<String> { self.inner.state.lock().expect("lock").queue.first().map(|(_, i)| i.words.clone()) }
    pub fn queue_front_tries(&self) -> Option<u32> { self.inner.state.lock().expect("lock").queue.first().map(|(_, i)| i.tries) }

    pub fn max_tries_for_words(&self, words: &str) -> Option<u32> {
        let st = self.inner.state.lock().expect("lock");
        st.queue.iter().chain(st.busy.iter()).filter(|(_, i)| i.words == words).map(|(_, i)| i.tries).max()
    }

    fn spawn_worker(&self) {
        let mut slot = self.thread.lock().expect("thread lock");
        if let Some(old) = slot.take() { let _ = old.join(); }
        let inner = Arc::clone(&self.inner);
        *slot = Some(thread::Builder::new().name("agreement-publish".into()).spawn(move || drain_loop(inner)).expect("spawn"));
    }

    pub fn report(&self, settings: &AgreementSettings, items: &[PublishItem]) -> Vec<(String, String)> {
        if settings.client_root.as_deref().is_none_or(str::is_empty) {
            return items.iter().map(|i| (no_client_msg(), i.record.clone())).collect();
        }
        let signer = (self.inner.signer_pub_hook)(&self.inner.root).unwrap_or_default();
        report_locked(&self.inner.state.lock().expect("lock"), settings, items, &signer)
    }

    pub fn submit(&self, settings: &AgreementSettings, items: &mut [PublishItem], force: bool) -> Vec<String> {
        if settings.client_root.as_deref().is_none_or(str::is_empty) {
            return items.iter().map(|_| no_client_msg()).collect();
        }
        let (conf, signer) = (settings.publish_conf(), (self.inner.signer_pub_hook)(&self.inner.root).unwrap_or_default());
        let (states, spawn) = {
            let mut st = self.inner.state.lock().expect("lock");
            let (mut states, mut ahead_keys, mut moved) = (Vec::with_capacity(items.len()), Vec::new(), false);
            for item in items.iter_mut() {
                let (words, key, ver) = (record_words(&item.record).unwrap_or_default(), make_key(settings, item, &signer), record_version(&item.record));
                let newest = map_get(&st.observed, &key).copied();
                let mut state = item_state(&st, &key, &words);
                item.ahead = item.first || st.held.contains(&base_key(&key).unwrap_or_default()) || moving_ahead(&st, &key);
                let enqueue = state.is_none() || (force && state.as_deref().is_some_and(|s| s.starts_with("failed")));
                if let Some(n) = newest.filter(|&n| enqueue && ver < n) {
                    states.push(format!("superseded: version {n} of this record is newer"));
                    item.ahead = false;
                    continue;
                }
                if newest.is_none_or(|n| ver > n) { map_set(&mut st.observed, key.clone(), ver); moved = true; }
                if enqueue {
                    st.failed.remove(&key);
                    st.final_refused.remove(&key);
                    map_remove(&mut st.queue, &key);
                    st.queue.push((key.clone(), QueueItem {
                        words, version: ver, record: item.record.clone(), project: item.project.clone(),
                        settings: conf.clone(), ahead: item.ahead, tries: 0, due: None,
                    }));
                    if item.ahead { ahead_keys.push(key); }
                    state = Some("queued".into());
                    moved = true;
                }
                states.push(state.unwrap_or_else(|| "queued".into()));
            }
            for key in ahead_keys.into_iter().rev() {
                if let Some(entry) = map_remove(&mut st.queue, &key) { st.queue.insert(0, (key, entry)); }
            }
            if moved { st.memo_dirty = true; }
            maybe_save_memo(&self.inner.path, &mut st);
            let need = !st.queue.is_empty() && !st.closed && !st.worker_running;
            if need { st.worker_running = true; }
            self.inner.cond.notify_all();
            (states, need)
        };
        if spawn { self.spawn_worker(); }
        states
    }

    pub fn wait(&self, settings: &AgreementSettings, items: &[PublishItem], budget_s: f64) -> Vec<(String, String)> {
        if settings.client_root.as_deref().is_none_or(str::is_empty) { return self.report(settings, items); }
        let signer = (self.inner.signer_pub_hook)(&self.inner.root).unwrap_or_default();
        let deadline = Instant::now().checked_add(safe_duration_secs(budget_s)).unwrap_or_else(Instant::now);
        let mut st = self.inner.state.lock().expect("lock");
        loop {
            let got = report_locked(&st, settings, items, &signer);
            let now = Instant::now();
            if now >= deadline || !items.iter().zip(&got).any(|(it, (s, _))| s == "queued" && it.ahead) { return got; }
            st = self.inner.cond.wait_timeout(st, deadline.saturating_duration_since(now)).expect("cond").0;
        }
    }

    pub fn stop(&self) {
        { self.inner.state.lock().expect("lock").closed = true; self.inner.cond.notify_all(); }
        if let Some(h) = self.thread.lock().expect("thread lock").take() { let _ = h.join(); }
    }
}

fn no_client_msg() -> String { format!("failed: no client_root in {SETTINGS_FILE}; carry the record yourself") }

fn drain_loop(inner: Arc<PublisherInner>) {
    loop {
        let (key, mut item) = {
            let mut st = inner.state.lock().expect("lock");
            loop {
                if st.closed { st.worker_running = false; return; }
                match next_due(&st.queue) {
                    (Some(idx), _) => {
                        let (k, it) = st.queue.remove(idx);
                        st.busy = Some((k.clone(), it.clone()));
                        break (k, it);
                    }
                    (None, None) => { st.worker_running = false; return; }
                    (None, Some(pause)) => st = inner.cond.wait_timeout(st, pause).expect("cond").0,
                }
            }
        };
        let got = match (inner.sign_hook)(&inner.root, &item.record) {
            Ok(sig) => (inner.publish_hook)(&item.settings, &SignedPayload { record: item.record.clone(), signature: sig }, Some(&item.project)),
            Err(exc) => fail_out(format!("SignError: {exc}")),
        };
        let mut st = inner.state.lock().expect("lock");
        st.busy = None;
        if got.sent {
            map_set(&mut st.sent, key.clone(), SentEntry { words: item.words.clone(), version: item.version, record: item.record.clone() });
            if let Some(base) = base_key(&key) {
                st.held.insert(base.clone());
                let (mut promoted, mut rest) = (Vec::new(), Vec::with_capacity(st.queue.len()));
                for (k, mut v) in st.queue.drain(..) {
                    if !v.ahead && base_key(&k).as_deref() == Some(base.as_str()) { v.ahead = true; promoted.push((k, v)); }
                    else { rest.push((k, v)); }
                }
                promoted.extend(rest);
                st.queue = promoted;
            }
            st.memo_dirty = true;
        } else if !st.queue.iter().any(|(k, _)| k == &key) {
            *st.publish_failures.entry(failure_class(got.why.as_deref()).into()).or_insert(0) += 1;
            item.tries = item.tries.saturating_add(1);
            let attempts = item.settings.get("publish_attempts").and_then(Value::as_f64).unwrap_or(3.0);
            if final_refusal_for_conf(got.why.as_deref(), &item.settings) {
                st.final_refused.insert(key.clone(), item.words.clone());
                st.failed.insert(key, FailedEntry { words: item.words, why: got.why.unwrap_or_default(), when: Instant::now() });
                st.memo_dirty = true;
            } else if item.ahead || (item.tries as f64) < attempts {
                let delay = (2f64.powi(item.tries.min(30) as i32)).min(st.backoff_cap_s).max(0.0);
                item.due = Some(Instant::now().checked_add(safe_duration_secs(delay)).unwrap_or_else(Instant::now));
                if item.ahead { st.queue.insert(0, (key, item)); } else { st.queue.push((key, item)); }
            } else {
                let why = got.why.filter(|s| !s.is_empty()).unwrap_or_else(|| "fabd did not take it".into());
                st.failed.insert(key, FailedEntry { words: item.words, why, when: Instant::now() });
                st.memo_dirty = true;
            }
        } else {
            st.memo_dirty = true;
        }
        maybe_save_memo(&inner.path, &mut st);
        inner.cond.notify_all();
    }
}

fn client_of(key: &str) -> Option<String> {
    let Value::Array(parts) = serde_json::from_str::<Value>(key).ok()? else { return None; };
    if parts.len() != 5 { return None; }
    match parts.into_iter().next() {
        Some(Value::String(client)) => Some(client),
        _ => None,
    }
}

fn next_due(queue: &[(String, QueueItem)]) -> (Option<usize>, Option<Duration>) {
    next_due_at(queue, Instant::now())
}

fn next_due_at(queue: &[(String, QueueItem)], now: Instant) -> (Option<usize>, Option<Duration>) {
    // A pending `ahead` record (standing agreement or retraction of a held record) holds its
    // `client_root` ahead of non-`ahead` backlog even while in retry backoff, so an outage
    // recovery cannot let backlog overtake a retraction. Other `client_root`s and other `ahead`
    // items remain free to run.
    let ahead_clients: BTreeSet<String> = queue
        .iter()
        .filter_map(|(key, item)| if item.ahead { client_of(key) } else { None })
        .collect();
    let mut soonest = None::<Duration>;
    for want_ahead in [true, false] {
        for (idx, (key, item)) in queue.iter().enumerate() {
            if item.ahead != want_ahead { continue; }
            if !want_ahead && client_of(key).is_some_and(|c| ahead_clients.contains(&c)) { continue; }
            match item.due {
                None => return (Some(idx), None),
                Some(due) if due <= now => return (Some(idx), None),
                Some(due) => { let w = due.saturating_duration_since(now); soonest = Some(soonest.map_or(w, |s| s.min(w))); }
            }
        }
    }
    (None, soonest)
}

fn make_key(settings: &AgreementSettings, item: &PublishItem, signer: &str) -> String {
    let client = expand_client_root(settings.client_root.as_deref().unwrap_or(""), Some(&item.project));
    let agr_id = serde_json::from_str::<Value>(&item.record).ok()
        .and_then(|v| v.get("agreement_id").and_then(Value::as_str).map(str::to_string)).unwrap_or_default();
    let hash = crypto::sha256_hex(signer.as_bytes());
    serde_json::to_string(&[client, item.project.clone(), item.repo.clone(), agr_id, hash[..16].to_string()]).unwrap_or_default()
}

fn valid_key(key: &str) -> bool {
    matches!(serde_json::from_str::<Value>(key), Ok(Value::Array(p)) if p.len() == 5 && p.iter().all(Value::is_string))
}

fn base_key(key: &str) -> Option<String> {
    let Value::Array(mut parts) = serde_json::from_str::<Value>(key).ok()? else { return None; };
    if parts.len() != 5 { return None; }
    parts.pop();
    serde_json::to_string(&Value::Array(parts)).ok()
}

fn moving_ahead(st: &PublisherState, key: &str) -> bool {
    st.busy.as_ref().is_some_and(|(k, i)| k == key && i.ahead) || st.queue.iter().any(|(k, i)| k == key && i.ahead)
}

fn item_state(st: &PublisherState, key: &str, words: &str) -> Option<String> {
    let moving: Vec<&str> = st.busy.iter().filter(|(k, _)| k == key).map(|(_, i)| i.words.as_str())
        .chain(st.queue.iter().filter(|(k, _)| k == key).map(|(_, i)| i.words.as_str())).collect();
    if let Some(&last) = moving.last() { return if last == words { Some("queued".into()) } else { None }; }
    if map_get(&st.sent, key).is_some_and(|e| e.words == words) { return Some("sent".into()); }
    if let Some(f) = st.failed.get(key) {
        if f.words == words && (st.final_refused.get(key).map(String::as_str) == Some(words) || f.when.elapsed().as_secs_f64() < st.park_s) {
            return Some(format!("failed: {}", f.why));
        }
    }
    None
}

fn report_locked(st: &PublisherState, settings: &AgreementSettings, items: &[PublishItem], signer: &str) -> Vec<(String, String)> {
    items.iter().map(|item| {
        let (key, words) = (make_key(settings, item, signer), record_words(&item.record).unwrap_or_default());
        let mut state = item_state(st, &key, &words);
        if state.is_none() {
            if let Some(&n) = map_get(&st.observed, &key) {
                if record_version(&item.record) < n { state = Some(format!("superseded: version {n} of this record is newer")); }
            }
        }
        let final_state = state.unwrap_or_else(|| "queued".into());
        let bytes = if final_state == "sent" { map_get(&st.sent, &key).map(|e| e.record.clone()).unwrap_or_else(|| item.record.clone()) } else { item.record.clone() };
        (final_state, bytes)
    }).collect()
}

fn map_get<'a, T>(vec: &'a [(String, T)], key: &str) -> Option<&'a T> { vec.iter().find(|(k, _)| k == key).map(|(_, v)| v) }
fn map_remove<T>(vec: &mut Vec<(String, T)>, key: &str) -> Option<T> { Some(vec.remove(vec.iter().position(|(k, _)| k == key)?).1) }
fn map_set<T>(vec: &mut Vec<(String, T)>, key: String, val: T) { map_remove(vec, &key); vec.push((key, val)); }

fn extract_pairs<'a>(doc: &'a Map<String, Value>, name: &str) -> Vec<(String, &'a Value)> {
    let Some(Value::Array(vals)) = doc.get(name) else { return Vec::new(); };
    vals.iter().filter_map(|e| match e {
        Value::Array(p) if p.len() == 2 => p[0].as_str().filter(|k| valid_key(k)).map(|k| (k.to_string(), &p[1])),
        _ => None,
    }).collect()
}

fn load_memo(path: &Path, st: &mut PublisherState) {
    let bytes = match read_regular(path) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return,
        Err(_) => { st.queue.clear(); st.observed.clear(); return; }
    };
    let Ok(Value::Object(map)) = serde_json::from_slice::<Value>(&bytes) else { st.queue.clear(); st.observed.clear(); return; };
    for (k, v) in extract_pairs(&map, "sent") {
        if let Value::Array(a) = v {
            if let [Value::String(w), ver, Value::String(r)] = a.as_slice() {
                if let Some(vn) = ver.as_u64() { map_set(&mut st.sent, k, SentEntry { words: w.clone(), version: vn, record: r.clone() }); }
            }
        }
    }
    for (k, v) in extract_pairs(&map, "pending") {
        let Some(o) = v.as_object() else { continue };
        let ok_att = o.get("settings").and_then(Value::as_object).and_then(|s| s.get("publish_attempts")).and_then(Value::as_f64).is_some();
        if let (true, Some(w), Some(ver), Some(r), Some(p), Some(a), Some(s)) = (
            ok_att, o.get("words").and_then(Value::as_str), o.get("version").and_then(Value::as_u64),
            o.get("record").and_then(Value::as_str), o.get("project").and_then(Value::as_str),
            o.get("ahead").and_then(Value::as_bool), o.get("settings").filter(|v| v.is_object()),
        ) {
            map_set(&mut st.queue, k, QueueItem { words: w.into(), version: ver, record: r.into(), project: p.into(), settings: s.clone(), ahead: a, tries: 0, due: None });
        }
    }
    for (k, v) in extract_pairs(&map, "observed") { if let Some(ver) = v.as_u64() { map_set(&mut st.observed, k, ver); } }
    let bumps: Vec<(String, u64)> = st.sent.iter().map(|(k, e)| (k.clone(), e.version)).chain(st.queue.iter().map(|(k, i)| (k.clone(), i.version))).collect();
    for (k, ver) in bumps { let cur = map_get(&st.observed, &k).copied().unwrap_or(ver); map_set(&mut st.observed, k, cur.max(ver)); }
    st.held = st.sent.iter().filter_map(|(k, _)| base_key(k)).collect();
}

fn has_durable_memo(st: &PublisherState) -> bool {
    !st.sent.is_empty() || !st.observed.is_empty() || st.busy.is_some() || !st.queue.is_empty()
}

fn maybe_save_memo(path: &Path, st: &mut PublisherState) {
    if !st.memo_dirty && (!has_durable_memo(st) || path.exists()) {
        return;
    }
    save_memo(path, st);
}

fn save_memo(path: &Path, st: &mut PublisherState) {
    while st.sent.len() > RECORD_MEMO_CAP { st.sent.remove(0); }
    while st.observed.len() > RECORD_MEMO_CAP { st.observed.remove(0); }
    let doc = json!({
        "v": 1,
        "sent": st.sent.iter().map(|(k, e)| json!([k, [e.words, e.version, e.record]])).collect::<Vec<_>>(),
        "observed": st.observed.iter().map(|(k, v)| json!([k, v])).collect::<Vec<_>>(),
        "pending": st.busy.iter().chain(st.queue.iter()).map(|(k, i)| json!([k, {
            "words": i.words, "version": i.version, "record": i.record, "project": i.project, "settings": i.settings, "ahead": i.ahead
        }])).collect::<Vec<_>>(),
    });
    if let Ok(bytes) = serde_json::to_vec(&doc) {
        if let Some(parent) = path.parent() { let _ = fs::create_dir_all(parent); }
        match replace_atomic(path, &bytes, ReplaceOptions { mode: 0o600 }) {
            Ok(()) | Err(ReplaceError::PublishedButNotSynced(_)) => st.memo_dirty = false,
            Err(ReplaceError::NotPublished(_)) => st.memo_dirty = true,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct FabBinding {
    pub socket: Option<String>, pub identity: Option<String>,
    pub gateway: Option<Value>, pub project: Option<String>, pub repo: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LandingRpcError { Refused(String), Unreachable(String), Other(String) }

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LandingState {
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub why: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub qualification_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub test_execution: Option<String>,
}

impl LandingState {
    pub fn unknown(why: Option<String>) -> Self { Self { state: "unknown".into(), target: None, why, qualification_kind: None, test_execution: None } }
    pub fn unlanded() -> Self { Self { state: "unlanded".into(), target: None, why: None, qualification_kind: None, test_execution: None } }
}

pub fn landing_state_with<F>(settings: &AgreementSettings, current: &Value, call_rpc: F) -> LandingState
where F: FnOnce(&FabBinding, &Value, f64) -> std::result::Result<Value, LandingRpcError> {
    let Some(tmpl) = settings.client_root.as_deref().filter(|s| !s.is_empty()) else { return LandingState::unknown(None); };
    if current.get("outcome").and_then(Value::as_str) != Some("AGREED") { return LandingState::unknown(None); }
    let (cur_p, cur_r) = (current.get("project").and_then(Value::as_str), current.get("repo").and_then(Value::as_str));
    let cur_tip = current.get("tip").and_then(Value::as_str).unwrap_or("");
    let root = expand_client_root(tmpl, cur_p);
    let conf_bytes = match read_regular(&Path::new(&root).join("fabd-client.json")) {
        Ok(b) => b,
        Err(e) => return LandingState::unknown(Some(io_err_name(&e).into())),
    };
    let Ok(Value::Object(conf)) = serde_json::from_slice::<Value>(&conf_bytes) else { return LandingState::unknown(Some("ValueError".into())); };
    let (cp, cr) = (conf.get("project").and_then(Value::as_str), conf.get("repo").and_then(Value::as_str));
    if (cp, cr) != (cur_p, cur_r) { return LandingState::unknown(None); }
    let binding = if let Some(gw) = conf.get("gateway").and_then(Value::as_object) {
        let mut door = gw.clone();
        for name in ["identity", "known_hosts"] {
            let Some(rel) = door.get(name).and_then(Value::as_str) else { return LandingState::unknown(Some("KeyError".into())); };
            door.insert(name.into(), Value::String(Path::new(&root).join(rel).to_string_lossy().into_owned()));
        }
        FabBinding { socket: None, identity: None, gateway: Some(Value::Object(door)), project: cp.map(str::to_string), repo: cr.map(str::to_string) }
    } else if let (Some(sock), Some(id)) = (conf.get("socket").and_then(Value::as_str).filter(|s| !s.is_empty()), conf.get("identity").and_then(Value::as_str).filter(|s| !s.is_empty())) {
        FabBinding { socket: Some(sock.into()), identity: Some(Path::new(&root).join(id).to_string_lossy().into_owned()), gateway: None, project: cp.map(str::to_string), repo: cr.map(str::to_string) }
    } else { return LandingState::unknown(None); };
    let got = match call_rpc(&binding, &json!({"op": "land.log", "project": cur_p, "repo": cur_r}), settings.publish_timeout_s) {
        Ok(v) => v,
        Err(LandingRpcError::Refused(c)) | Err(LandingRpcError::Unreachable(c)) | Err(LandingRpcError::Other(c)) => return LandingState::unknown(Some(c)),
    };
    let Some(rows) = got.get("rows").and_then(Value::as_array) else { return LandingState::unknown(Some("land.log answered no rows".into())); };
    let want = current.get("patch").and_then(Value::as_object).and_then(|p| p.get("target_ref")).and_then(Value::as_str).filter(|s| !s.is_empty())
        .or_else(|| current.get("target_ref").and_then(Value::as_str).filter(|s| !s.is_empty()))
        .or_else(|| got.get("target_ref").and_then(Value::as_str).filter(|s| !s.is_empty()));
    let Some(want) = want else { return LandingState::unknown(Some("land.log answered no bound target".into())); };
    for row in rows.iter().filter_map(Value::as_object) {
        if row.get("outcome").and_then(Value::as_str) == Some("LANDED") && row.get("tip").and_then(Value::as_str) == Some(cur_tip) && row.get("target_ref").and_then(Value::as_str) == Some(want) {
            let body = row.get("body").and_then(Value::as_object);
            return LandingState {
                state: "landed".into(), target: Some(want.into()), why: None,
                qualification_kind: body.and_then(|b| b.get("qualification_kind")).and_then(Value::as_str).map(str::to_string),
                test_execution: body.and_then(|b| b.get("test_execution")).and_then(Value::as_str).map(str::to_string),
            };
        }
    }
    LandingState::unlanded()
}

pub fn landing_state(settings: &AgreementSettings, current: &Value) -> LandingState {
    landing_state_with(settings, current, |_, _, _| Err(LandingRpcError::Unreachable("Unreachable".into())))
}

fleetd_infra::heap_size!(QueueItem; words, record, project, settings);
fleetd_infra::heap_size!(SentEntry; words, record);
fleetd_infra::heap_size!(FailedEntry; words, why);
fleetd_infra::heap_size!(PublisherState; queue, busy, sent, observed, failed, final_refused, held, publish_failures);

impl Publisher {
    /// The agreement publisher's queue and memos: sent and observed are capped at RECORD_MEMO_CAP; failed, refused and
    /// held keys drop only when their key is published again.
    pub(crate) fn census(&self) -> Vec<fleetd_infra::heap::Reading> {
        vec![fleetd_infra::heap::Reading::new("chat.agreement.publisher", "agreement_pub.rs:PublisherState", "RECORD_MEMO_CAP memos; failed keys until republished")
            .read(&self.inner.state, |r, st| r.of(st.queue.len() + st.sent.len() + st.observed.len() + st.failed.len() + st.final_refused.len() + st.held.len(), st))]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct ScratchDir(PathBuf);
    impl Drop for ScratchDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn publish_via_fabc_does_not_panic_on_huge_timeout() {
        let signed = SignedPayload { record: "{}".into(), signature: "sig".into() };
        for timeout_s in [1e30_f64, 1e18_f64] {
            let conf = json!({
                "client_root": "",
                "fabc": "nonexistent-fabc-for-timeout-guard-test",
                "publish_timeout_s": timeout_s,
            });
            let out = publish_via_fabc(&conf, &signed, None);
            assert!(!out.sent, "missing fabc binary must not succeed for timeout_s={timeout_s}");
            assert_eq!(
                out.why.as_deref(),
                Some("FileNotFoundError"),
                "huge finite timeout_s={timeout_s} must clamp cleanly instead of panicking or failing deadline setup"
            );
        }
    }

    #[test]
    fn publisher_wait_does_not_panic_on_non_finite_or_huge_budget() {
        let dir = std::env::temp_dir().join(format!("fleetd-agr-wait-guard-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let _guard = ScratchDir(dir.clone());
        let publisher = Publisher::with_hooks(
            &dir,
            Arc::new(|_, _, _| PublishOutcome { sent: true, why: None }),
            Arc::new(|_, _| Ok("sig".into())),
            Arc::new(|_| Ok("pk".into())),
        );
        let settings = AgreementSettings {
            client_root: Some(dir.to_string_lossy().into_owned()),
            ..AgreementSettings::default()
        };
        for budget_s in [f64::INFINITY, f64::NEG_INFINITY, f64::NAN, -1.0, 1e30, 1e18] {
            let got = publisher.wait(&settings, &[], budget_s);
            assert!(got.is_empty(), "empty wait with budget_s={budget_s} must return cleanly");
        }
    }

    fn sample_key(client: &str, agr: &str) -> String {
        serde_json::to_string(&[client, "p", "r", agr, "0123456789abcdef"]).unwrap()
    }

    fn sample_queue_item(ahead: bool, due: Option<Instant>) -> QueueItem {
        QueueItem {
            words: "w".into(),
            version: 1,
            record: "{}".into(),
            project: "p".into(),
            settings: json!({}),
            ahead,
            tries: 0,
            due,
        }
    }

    #[test]
    fn next_due_holds_same_client_backlog_behind_backing_off_ahead_record() {
        let base = Instant::now();
        let now = base + Duration::from_millis(10);
        let later = now + Duration::from_millis(30);
        let mut queue = vec![
            (sample_key("/c1", "agr_held"), sample_queue_item(true, Some(later))),
            (sample_key("/c1", "agr_old1"), sample_queue_item(false, None)),
            (sample_key("/c1", "agr_old2"), sample_queue_item(false, Some(base))),
        ];
        assert_eq!(
            next_due_at(&queue, now),
            (None, Some(Duration::from_millis(30))),
            "same-client backlog must not overtake a backing-off ahead retraction"
        );

        // Backlog for a different client_root is independent and runs immediately.
        queue.push((sample_key("/c2", "agr_other"), sample_queue_item(false, None)));
        assert_eq!(next_due_at(&queue, now), (Some(3), None));

        // Another due ahead record on the same client_root still runs ahead of other clients' backlog.
        queue.push((sample_key("/c1", "agr_held2"), sample_queue_item(true, None)));
        assert_eq!(next_due_at(&queue, now), (Some(4), None));

        // Post-restart queue where a formerly busy backlog item precedes an ahead item still picks ahead first.
        let restarted = vec![
            (sample_key("/c1", "agr_old0"), sample_queue_item(false, None)),
            (sample_key("/c1", "agr_held"), sample_queue_item(true, None)),
        ];
        assert_eq!(next_due_at(&restarted, now), (Some(1), None));
    }

    fn unique_scratch(label: &str) -> ScratchDir {
        let salt = crypto::hex_encode(&crypto::random_bytes::<6>().unwrap());
        let dir = std::env::temp_dir().join(format!("fleetd-agr-{label}-{}-{salt}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        ScratchDir(dir)
    }

    fn max_tries_in_state(st: &PublisherState, words: &str) -> Option<u32> {
        st.queue
            .iter()
            .chain(st.busy.iter())
            .filter(|(_, i)| i.words == words)
            .map(|(_, i)| i.tries)
            .max()
    }

    fn wait_state(
        publisher: &Publisher,
        timeout: Duration,
        mut pred: impl FnMut(&PublisherState) -> bool,
        what: &str,
    ) {
        let deadline = Instant::now() + timeout;
        let mut st = publisher.inner.state.lock().expect("lock");
        while !pred(&st) {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(!remaining.is_zero(), "timed out waiting for: {what}");
            st = publisher.inner.cond.wait_timeout(st, remaining).expect("cond").0;
        }
    }

    fn test_record(agr_id: &str, version: u64, state: &str) -> String {
        json!({
            "v": 1,
            "domain": "meld",
            "agreement_id": agr_id,
            "version": version,
            "state": state,
        })
        .to_string()
    }

    #[cfg(target_os = "linux")]
    fn thread_wchar() -> Option<u64> {
        let text = fs::read_to_string("/proc/thread-self/io").ok()?;
        text.lines().find_map(|line| {
            let rest = line.strip_prefix("wchar:")?;
            rest.trim().parse::<u64>().ok()
        })
    }

    #[test]
    fn retrying_ahead_items_do_not_rewrite_memo_until_state_changes_or_file_missing() {
        use std::os::unix::fs::MetadataExt;
        use std::sync::atomic::{AtomicBool, Ordering};

        let scratch = unique_scratch("memo-write-storm");
        let sent_path = scratch.0.join(SENT_FILE);
        let down = Arc::new(AtomicBool::new(true));
        let down_hook = Arc::clone(&down);
        let publisher = Publisher::with_hooks(
            &scratch.0,
            Arc::new(move |_, _, _| {
                if down_hook.load(Ordering::SeqCst) {
                    PublishOutcome { sent: false, why: Some("FileNotFoundError".into()) }
                } else {
                    PublishOutcome { sent: true, why: None }
                }
            }),
            Arc::new(|_, _| Ok("sig".into())),
            Arc::new(|_| Ok("pk".into())),
        );
        publisher.set_backoff_cap_s(0.01);

        let settings = AgreementSettings {
            client_root: Some(scratch.0.to_string_lossy().into_owned()),
            publish_attempts: 2.0,
            ..AgreementSettings::default()
        };
        let rec = test_record("agr_storm_1", 1, "AGREED");
        let words = record_words(&rec).unwrap();
        let mut items = vec![PublishItem {
            project: "p".into(),
            repo: "r".into(),
            record: rec,
            first: true,
            ahead: true,
        }];
        publisher.submit(&settings, &mut items, false);

        wait_state(
            &publisher,
            Duration::from_secs(5),
            |st| sent_path.exists() && !st.memo_dirty && max_tries_in_state(st, &words).unwrap_or(0) >= 1,
            "initial attempt recorded and memo written",
        );

        let ino_initial = fs::metadata(&sent_path).unwrap().ino();
        let tries_before = publisher.max_tries_for_words(&words).unwrap_or(0);
        wait_state(
            &publisher,
            Duration::from_secs(5),
            |st| max_tries_in_state(st, &words).unwrap_or(0) >= tries_before + 6,
            "six steady retry ticks",
        );
        let ino_after_retries = fs::metadata(&sent_path).unwrap().ino();
        assert_eq!(
            ino_after_retries, ino_initial,
            "unchanged failed retries must not rewrite agreement-sent.json"
        );

        // Removing agreement-sent.json on disk must self-heal on the next retry tick, then stay quiet again.
        fs::remove_file(&sent_path).unwrap();
        let tries_after_rm = publisher.max_tries_for_words(&words).unwrap_or(0);
        wait_state(
            &publisher,
            Duration::from_secs(5),
            |st| sent_path.exists() && !st.memo_dirty && max_tries_in_state(st, &words).unwrap_or(0) >= tries_after_rm + 2,
            "missing memo file heals on retry",
        );
        let healed_doc: Value = serde_json::from_slice(&fs::read(&sent_path).unwrap()).unwrap();
        assert_eq!(healed_doc["pending"].as_array().map(Vec::len), Some(1));
        let ino_healed = fs::metadata(&sent_path).unwrap().ino();
        let tries_after_heal = publisher.max_tries_for_words(&words).unwrap_or(0);
        wait_state(
            &publisher,
            Duration::from_secs(5),
            |st| max_tries_in_state(st, &words).unwrap_or(0) >= tries_after_heal + 4,
            "steady retries after heal",
        );
        assert_eq!(
            fs::metadata(&sent_path).unwrap().ino(),
            ino_healed,
            "healed memo must not be rewritten on subsequent unchanged retries"
        );

        // Non-ahead item: retryable failure skips rewrite, final exhaustion writes removal from pending.
        let backlog_rec = test_record("agr_backlog_exhaust", 1, "RETRACTED");
        let backlog_words = record_words(&backlog_rec).unwrap();
        let mut backlog_items = vec![PublishItem {
            project: "p".into(),
            repo: "r".into(),
            record: backlog_rec,
            first: false,
            ahead: false,
        }];
        // Submit to a separate client_root so it is not held behind agr_storm_1's ahead backoff.
        let backlog_settings = AgreementSettings {
            client_root: Some(scratch.0.join("other-client").to_string_lossy().into_owned()),
            publish_attempts: 2.0,
            ..AgreementSettings::default()
        };
        publisher.submit(&backlog_settings, &mut backlog_items, false);
        wait_state(
            &publisher,
            Duration::from_secs(5),
            |st| {
                st.failed.values().any(|f| f.words == backlog_words)
                    && !st.memo_dirty
                    && st.queue.len() + usize::from(st.busy.is_some()) == 1
            },
            "non-ahead item exhausts attempts and leaves pending",
        );
        let after_exhaust: Value = serde_json::from_slice(&fs::read(&sent_path).unwrap()).unwrap();
        assert_eq!(
            after_exhaust["pending"].as_array().map(Vec::len),
            Some(1),
            "exhausted non-ahead item must be persisted out of pending"
        );
        let ino_before_success = fs::metadata(&sent_path).unwrap().ino();

        // Real state change (publish succeeds) must publish promptly and atomically.
        down.store(false, Ordering::SeqCst);
        wait_state(
            &publisher,
            Duration::from_secs(5),
            |st| {
                st.sent.iter().any(|(_, e)| e.words == words)
                    && st.queue.is_empty()
                    && st.busy.is_none()
                    && !st.memo_dirty
            },
            "ahead item succeeds once backend recovers",
        );
        assert_ne!(
            fs::metadata(&sent_path).unwrap().ino(),
            ino_before_success,
            "successful publish must atomically replace agreement-sent.json"
        );
        let final_doc: Value = serde_json::from_slice(&fs::read(&sent_path).unwrap()).unwrap();
        assert_eq!(final_doc["pending"].as_array().map(Vec::len), Some(0));
        assert_eq!(final_doc["sent"].as_array().map(Vec::len), Some(1));
    }

    #[test]
    fn publish_via_fabc_skips_temp_file_write_when_binary_missing() {
        let signed = SignedPayload { record: "{}".into(), signature: "sig".into() };
        for fabc in ["nonexistent-fabc-write-guard-test", "/nonexistent/dir/fabc-write-guard-test"] {
            let conf = json!({
                "client_root": "",
                "fabc": fabc,
                "publish_timeout_s": 5.0,
            });
            #[cfg(target_os = "linux")]
            let before = thread_wchar();
            let out = publish_via_fabc(&conf, &signed, None);
            #[cfg(target_os = "linux")]
            let after = thread_wchar();

            assert!(!out.sent, "missing fabc={fabc} must fail");
            assert_eq!(out.why.as_deref(), Some("FileNotFoundError"));
            #[cfg(target_os = "linux")]
            if let (Some(b), Some(a)) = (before, after) {
                assert_eq!(
                    a, b,
                    "missing fabc={fabc} must not write temp payload bytes before binary lookup"
                );
            }
        }
    }

    fn write_script(path: &Path, body: &str, mode: u32) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        replace_unsynced(path, body.as_bytes(), ReplaceOptions { mode }).unwrap();
    }

    #[test]
    fn resolve_default_fabc_prefers_sibling_fabclient_beside_exe() {
        let scratch = unique_scratch("default-sibling");
        let bin_dir = scratch.0.join("bin");
        let fake_fleetd = bin_dir.join("fleetd");
        let sibling_fabclient = bin_dir.join("fabclient");
        write_script(&fake_fleetd, "#!/bin/sh\nexit 0\n", 0o755);
        write_script(&sibling_fabclient, "#!/bin/sh\nexit 0\n", 0o755);

        let cmd = resolve_default_fabc_command(Some(&fake_fleetd))
            .expect("sibling fabclient beside exe must resolve");
        assert_eq!(cmd.get_program(), sibling_fabclient.as_os_str());

        let cmd_empty_path = resolve_default_fabc_command_with_path(Some(&fake_fleetd), Some(OsStr::new("")))
            .expect("sibling fabclient must resolve even when PATH is empty");
        assert_eq!(cmd_empty_path.get_program(), sibling_fabclient.as_os_str());

        // Symlink to a regular executable file must also resolve.
        let sym_bin = scratch.0.join("sym-bin");
        let sym_fleetd = sym_bin.join("fleetd");
        let sym_fabclient = sym_bin.join("fabclient");
        write_script(&sym_fleetd, "#!/bin/sh\nexit 0\n", 0o755);
        std::os::unix::fs::symlink(&sibling_fabclient, &sym_fabclient).unwrap();
        let cmd_sym = resolve_default_fabc_command_with_path(Some(&sym_fleetd), Some(OsStr::new("")))
            .expect("symlinked sibling fabclient must resolve");
        assert_eq!(cmd_sym.get_program(), sym_fabclient.as_os_str());
    }

    #[test]
    fn resolve_default_fabc_falls_back_to_path_fabclient_and_fabc() {
        let scratch = unique_scratch("default-path-fallback");
        let fake_fleetd = scratch.0.join("no-sibling/fleetd");
        write_script(&fake_fleetd, "#!/bin/sh\nexit 0\n", 0o755);
        // Non-executable sibling must be ignored.
        write_script(&scratch.0.join("no-sibling/fabclient"), "#!/bin/sh\nexit 0\n", 0o644);

        let path_fabc_dir = scratch.0.join("path-fabc");
        let path_fabclient_dir = scratch.0.join("path-fabclient");
        let path_fabc = path_fabc_dir.join("fabc");
        let path_fabclient = path_fabclient_dir.join("fabclient");
        write_script(&path_fabc, "#!/bin/sh\nexit 0\n", 0o755);
        write_script(&path_fabclient, "#!/bin/sh\nexit 0\n", 0o755);

        // When both fabclient and fabc exist on PATH, fabclient wins even if fabc appears earlier.
        let both_path = std::env::join_paths([&path_fabc_dir, &path_fabclient_dir]).unwrap();
        let cmd = resolve_default_fabc_command_with_path(Some(&fake_fleetd), Some(both_path.as_os_str()))
            .expect("PATH fabclient must resolve");
        assert_eq!(cmd.get_program(), path_fabclient.as_os_str());

        // When only fabc is executable on PATH (and a non-executable fabclient shadows it), fabc wins.
        let nonexec_dir = scratch.0.join("path-nonexec");
        write_script(&nonexec_dir.join("fabclient"), "#!/bin/sh\nexit 0\n", 0o644);
        let fallback_path = std::env::join_paths([&nonexec_dir, &path_fabc_dir]).unwrap();
        let cmd_fabc = resolve_default_fabc_command_with_path(Some(&fake_fleetd), Some(fallback_path.as_os_str()))
            .expect("PATH fabc must resolve as fallback");
        assert_eq!(cmd_fabc.get_program(), path_fabc.as_os_str());
    }

    #[test]
    fn resolve_default_fabc_returns_not_found_when_absent() {
        let scratch = unique_scratch("default-absent");
        let exe_dir = scratch.0.join("bin");
        let fake_fleetd = exe_dir.join("fleetd");
        write_script(&fake_fleetd, "#!/bin/sh\nexit 0\n", 0o755);
        // A directory named fabclient is not an executable regular file.
        fs::create_dir_all(exe_dir.join("fabclient")).unwrap();
        let empty_dir = scratch.0.join("empty-path");
        fs::create_dir_all(&empty_dir).unwrap();

        assert_eq!(
            resolve_default_fabc_command_with_path(Some(&fake_fleetd), Some(empty_dir.as_os_str())).unwrap_err(),
            "FileNotFoundError"
        );
        assert_eq!(
            resolve_default_fabc_command_with_path(None, None).unwrap_err(),
            "FileNotFoundError"
        );

        let signed = SignedPayload { record: "{}".into(), signature: "sig".into() };
        let conf = json!({
            "client_root": "",
            "fabc": null,
            "publish_timeout_s": 5.0,
        });
        #[cfg(target_os = "linux")]
        let before = thread_wchar();
        let out = publish_via_fabc_with_resolver(&conf, &signed, None, || {
            resolve_default_fabc_command_with_path(Some(&fake_fleetd), Some(empty_dir.as_os_str()))
        });
        #[cfg(target_os = "linux")]
        let after = thread_wchar();
        assert!(!out.sent);
        assert_eq!(out.why.as_deref(), Some("FileNotFoundError"));
        #[cfg(target_os = "linux")]
        if let (Some(b), Some(a)) = (before, after) {
            assert_eq!(a, b, "missing default fabclient/fabc must not write temp payload bytes");
        }
    }

    #[test]
    fn publish_via_fabc_default_uses_sibling_or_path_fabclient_with_expected_args() {
        let scratch = unique_scratch("default-e2e");
        let bin_dir = scratch.0.join("bin");
        let fake_fleetd = bin_dir.join("fleetd");
        let args_log = scratch.0.join("args.log");
        let payload_copy = scratch.0.join("payload.json");
        let fake_fabclient = bin_dir.join("fabclient");
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nfor a in \"$@\"; do prev_val=\"$a\"; done\ncp \"$prev_val\" '{}'\nexit 0\n",
            args_log.display(),
            payload_copy.display(),
        );
        write_script(&fake_fleetd, "#!/bin/sh\nexit 0\n", 0o755);
        write_script(&fake_fabclient, &script, 0o755);

        let signed = SignedPayload {
            record: test_record("agr_default_pub", 2, "AGREED"),
            signature: "sig-hex".into(),
        };
        let expected_client_root = scratch.0.join("client-proj-x").to_string_lossy().into_owned();
        let client_tmpl = format!("{}/client-{{project}}", scratch.0.display());

        // 1. conf["fabc"] = null picks sibling fabclient with empty PATH.
        let conf_null = json!({
            "client_root": client_tmpl,
            "fabc": null,
            "publish_timeout_s": 5.0,
        });
        let out = publish_via_fabc_with_resolver(&conf_null, &signed, Some("proj-x"), || {
            resolve_default_fabc_command_with_path(Some(&fake_fleetd), Some(OsStr::new("")))
        });
        assert_eq!(out, PublishOutcome { sent: true, why: None });
        let args: Vec<String> = fs::read_to_string(&args_log).unwrap().lines().map(str::to_string).collect();
        assert_eq!(args.len(), 6, "unexpected args: {args:?}");
        assert_eq!(&args[..5], ["agreement", "publish", "--client-root", &expected_client_root, "--file"]);
        assert!(!Path::new(&args[5]).exists(), "temp payload file must be removed after publish");
        let copied: SignedPayload = serde_json::from_slice(&fs::read(&payload_copy).unwrap()).unwrap();
        assert_eq!(copied, signed);

        // 2. conf["fabc"] omitted picks fabclient from PATH when exe has no sibling.
        let _ = fs::remove_file(&args_log);
        let conf_omitted = json!({
            "client_root": client_tmpl,
            "publish_timeout_s": 5.0,
        });
        let out_path = publish_via_fabc_with_resolver(&conf_omitted, &signed, Some("proj-x"), || {
            resolve_default_fabc_command_with_path(None, Some(bin_dir.as_os_str()))
        });
        assert_eq!(out_path, PublishOutcome { sent: true, why: None });
        let args_path: Vec<String> = fs::read_to_string(&args_log).unwrap().lines().map(str::to_string).collect();
        assert_eq!(&args_path[..5], ["agreement", "publish", "--client-root", &expected_client_root, "--file"]);

        // 3. conf["fabc"] = "" (empty string) also takes the default path.
        let _ = fs::remove_file(&args_log);
        let conf_empty = json!({
            "client_root": client_tmpl,
            "fabc": "",
            "publish_timeout_s": 5.0,
        });
        let out_empty = publish_via_fabc_with_resolver(&conf_empty, &signed, Some("proj-x"), || {
            resolve_default_fabc_command_with_path(Some(&fake_fleetd), Some(OsStr::new("")))
        });
        assert_eq!(out_empty, PublishOutcome { sent: true, why: None });

        // 4. Explicit missing conf["fabc"] must NOT silently fall back to sibling fabclient.
        let conf_explicit_missing = json!({
            "client_root": client_tmpl,
            "fabc": "nonexistent-explicit-fabc-guard",
            "publish_timeout_s": 5.0,
        });
        let out_explicit = publish_via_fabc_with_resolver(&conf_explicit_missing, &signed, Some("proj-x"), || {
            resolve_default_fabc_command_with_path(Some(&fake_fleetd), Some(OsStr::new("")))
        });
        assert!(!out_explicit.sent);
        assert_eq!(out_explicit.why.as_deref(), Some("FileNotFoundError"));
    }
}
