
#![forbid(unsafe_code)]

use crate::health_passes::{atomic_write_json, clock_day_hm};
use fleetd_infra::crypto::sha256_hex;
use fleetd_infra::fs::LockGuard;
use fleetd_infra::json::encode_compact_sorted;
use fleetd_infra::time::UtcTimestamp;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub fn canonical_json(v: &Value) -> Result<String, String> {
    encode_compact_sorted(v).map_err(|e| e.to_string())
}

fn fmt_commas(n: i64) -> String {
    let s = n.unsigned_abs().to_string();
    let mut out = String::new();
    for (i, ch) in s.chars().rev().enumerate() {
        if i > 0 && i % 3 == 0 { out.push(','); }
        out.push(ch);
    }
    if n < 0 { out.push('-'); }
    out.chars().rev().collect()
}

// ============================================================================
// 1. ROLLOUT (`rollout.rs`)
// ============================================================================

pub mod rollout {
    use super::*;
    pub const KEPT: usize = 500;

    #[derive(Clone, Debug)]
    pub struct RolloutConfig { pub freshness_s: f64, pub min_observations: usize, pub stuck_s: f64 }
    impl Default for RolloutConfig {
        fn default() -> Self { Self { freshness_s: 300.0, min_observations: 3, stuck_s: 172_800.0 } }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum RolloutTri { Ok, Unknown }

    #[derive(Clone, Debug, PartialEq)]
    pub enum RolloutStatus {
        Ok { count: usize, revisions: usize, sha: String, measured: f64 },
        Stale { count: usize, revisions: usize, sha: String, measured: f64, age: f64 },
        Suspect { count: usize, revisions: usize, same: usize, why: String },
        Unknown { why: String },
    }
    impl RolloutStatus {
        pub fn tri(&self) -> RolloutTri {
            match self { Self::Ok { .. } => RolloutTri::Ok, _ => RolloutTri::Unknown }
        }

        /// Rendered status line (the words `fleet q rollout` prints after `old-generation routes: `).
        pub fn render(&self) -> String {
            match self {
                Self::Ok { count, .. } => count.to_string(),
                Self::Stale { sha, .. } => format!("stale, judging {sha}"),
                Self::Suspect { why, same, .. } => format!("UNKNOWN (suspect: {why}; unchanged for {same} windows)"),
                Self::Unknown { why } => format!("UNKNOWN ({})", if why.is_empty() { "reason unavailable" } else { why.as_str() }),
            }
        }
    }

    #[derive(Clone, Debug, Default)]
    pub struct RolloutState { pub counts: Vec<(f64, String, usize)>, pub checked_at: Option<f64>, pub why: Option<String> }

    pub fn count(text: &str, values: &BTreeSet<String>) -> Result<usize, String> {
        let doc: Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
        let routes = doc.get("routes").and_then(Value::as_object).ok_or("routes mapping unavailable")?;
        let mut total = 0;
        for v in routes.values() {
            let s = v.as_str().ok_or("routes mapping unavailable")?;
            if values.contains(s) { total += 1; }
        }
        Ok(total)
    }

    impl RolloutState {
        pub fn apply(&mut self, at: f64, sha: Option<&str>, old: Option<usize>, checked_at: Option<f64>, why: Option<String>) {
            self.checked_at = Some(checked_at.unwrap_or(at));
            self.why = why;
            if self.why.is_some() { return; }
            let (Some(sha), Some(old)) = (sha, old) else { return; };
            if self.counts.iter().any(|r| r.1 == sha) { return; }
            self.counts.push((at, sha.to_string(), old));
            self.counts.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
            if self.counts.len() > KEPT { self.counts.drain(0..(self.counts.len() - KEPT)); }
        }

        pub fn reading(&self, now: f64, window_s: f64) -> Option<(usize, Option<i64>)> {
            let tip = self.counts.last()?;
            let base = self.counts.iter().rev().find(|r| r.0 <= now - window_s);
            Some((tip.2, base.map(|b| tip.2 as i64 - b.2 as i64)))
        }

        pub fn status(&self, now: f64, cfg: &RolloutConfig) -> RolloutStatus {
            if let Some(why) = &self.why { return RolloutStatus::Unknown { why: why.clone() }; }
            let Some((at, sha, count)) = self.counts.last() else {
                return RolloutStatus::Unknown { why: "routes.json has no measured count".into() };
            };
            let measured = self.checked_at.unwrap_or(*at);
            let age = now - measured;
            if age < 0.0 || age > cfg.freshness_s {
                return RolloutStatus::Stale { count: *count, revisions: self.counts.len(), sha: sha.clone(), measured, age };
            }
            let same: Vec<_> = self.counts.iter().rev().take_while(|r| r.2 == *count).collect();
            if *count > 0 && same.len() >= cfg.min_observations && (*at - same.last().map_or(*at, |r| r.0)) >= cfg.stuck_s {
                return RolloutStatus::Suspect {
                    count: *count, revisions: self.counts.len(), same: same.len(),
                    why: format!("old-route count {count} unchanged across {} distinct main revisions; review progress and counter coverage", same.len()),
                };
            }
            RolloutStatus::Ok { count: *count, revisions: self.counts.len(), sha: sha.clone(), measured }
        }

        pub fn query(&self, now: f64, window_s: f64, cfg: &RolloutConfig) -> Vec<String> {
            let st = self.status(now, cfg);
            if st.tri() == RolloutTri::Unknown { return vec![format!("old-generation routes: {}", st.render())]; }
            let Some((cur, delta)) = self.reading(now, window_s) else {
                return vec![format!("old-generation routes: {}", RolloutStatus::Unknown { why: "routes.json has no measured count".into() }.render())];
            };
            let delta_str = delta.map_or_else(String::new, |d| format!(", {d:+} in {}m", (window_s as i64) / 60));
            let mut out = vec![format!("old-generation routes on main: {cur}{delta_str}")];
            for (at, sha, n) in &self.counts[self.counts.len().saturating_sub(20)..] {
                out.push(format!("  {} {} {n}", clock_day_hm(*at), &sha[..sha.floor_char_boundary(10)]));
            }
            out
        }

        pub fn query_json(&self, now: f64, window_s: f64, cfg: &RolloutConfig) -> Value {
            let st = self.status(now, cfg);
            let (status, kind, why, age_s, same) = match &st {
                RolloutStatus::Ok { .. } => ("ok", "Ok", None, None, None),
                RolloutStatus::Stale { age, .. } => ("unknown", "Stale", Some(st.render()), Some(*age), None),
                RolloutStatus::Suspect { same, why, .. } => ("unknown", "Suspect", Some(why.clone()), None, Some(*same)),
                RolloutStatus::Unknown { why } => ("unknown", "Unknown", Some(why.clone()), None, None),
            };
            let reading = self.reading(now, window_s);
            let counts: Vec<Value> = self.counts[self.counts.len().saturating_sub(20)..]
                .iter()
                .map(|(at, sha, old)| serde_json::json!({"at": *at, "sha": sha, "old": *old}))
                .collect();
            serde_json::json!({
                "status": status,
                "kind": kind,
                "rendered": st.render(),
                "count": reading.map(|(cur, _)| cur),
                "delta": reading.and_then(|(_, d)| d),
                "window_min": (window_s as i64) / 60,
                "checked_at": self.checked_at,
                "why": why,
                "age_s": age_s,
                "unchanged_windows": same,
                "revisions": self.counts.len(),
                "counts": counts,
            })
        }

        pub fn query_args(&self, args: &[String], now: f64, window_s: f64, cfg: &RolloutConfig) -> Vec<String> {
            if args.iter().any(|a| a == "--json") {
                let doc = self.query_json(now, window_s, cfg);
                return vec![canonical_json(&doc).unwrap_or_else(|_| doc.to_string())];
            }
            self.query(now, window_s, cfg)
        }
    }
}


pub mod fabbind {
    use super::*;
    pub const REFUSED: &str = "no fabd bound";
    pub const NO_CHECKOUT: &str = "is no registered project's checkout";
    pub const BIND_REFUSAL: &str = "fab: no fabd bound: set FABD_CLIENT_ROOT, or FABD_SOCKET and FABD_TOKEN_FILE";
    pub const SEEN_FILE: &str = "fabbind-seen.json";

    #[derive(Clone, Debug, Default, Serialize, Deserialize)]
    pub struct FabSeenDoc { pub bad: Option<f64>, pub good: Option<f64>, pub line: String }
    #[derive(Clone, Debug)]
    pub struct FabProbeResult { pub at: f64, pub ok: Option<bool>, pub line: String }
    #[derive(Clone, Debug, PartialEq)]
    pub struct FabItem { pub item: String, pub state: String, pub reading: String, pub bar: String }

    const FABBIND_FILES_CAP: usize = 16;
    const FABBIND_RACY_NS: i128 = 2_000_000_000;

    #[derive(Clone, Copy, PartialEq, Eq)]
    struct FileStamp {
        dev: u64,
        ino: u64,
        len: u64,
        mtime: i64,
        mtime_nsec: i64,
        ctime: i64,
        ctime_nsec: i64,
    }

    impl FileStamp {
        #[cfg(unix)]
        fn from_meta(md: &std::fs::Metadata) -> Self {
            use std::os::unix::fs::MetadataExt as _;
            Self {
                dev: md.dev(),
                ino: md.ino(),
                len: md.len(),
                mtime: md.mtime(),
                mtime_nsec: md.mtime_nsec(),
                ctime: md.ctime(),
                ctime_nsec: md.ctime_nsec(),
            }
        }

        #[cfg(not(unix))]
        fn from_meta(md: &std::fs::Metadata) -> Self {
            let (s, ns) = md
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or((0, 0), |d| (d.as_secs() as i64, d.subsec_nanos() as i64));
            Self { dev: 0, ino: 0, len: md.len(), mtime: s, mtime_nsec: ns, ctime: s, ctime_nsec: ns }
        }

        fn is_settled(&self) -> bool {
            let mtime_ns = i128::from(self.mtime) * 1_000_000_000 + i128::from(self.mtime_nsec);
            let ctime_ns = i128::from(self.ctime) * 1_000_000_000 + i128::from(self.ctime_nsec);
            fleetd_infra::time::unix_now_ns()
                .is_some_and(|now| now - mtime_ns.max(ctime_ns) >= FABBIND_RACY_NS)
        }
    }

    #[derive(Clone)]
    enum CachedFabbindValue {
        ClientRoot(String),
        RegistryProjects(Option<Vec<PathBuf>>),
    }

    struct CachedFabbindEntry {
        path: PathBuf,
        stamp: FileStamp,
        val: CachedFabbindValue,
    }

    static FABBIND_FILES_CACHE: std::sync::OnceLock<std::sync::Mutex<Vec<CachedFabbindEntry>>> =
        std::sync::OnceLock::new();

    fn fabbind_files_cache() -> &'static std::sync::Mutex<Vec<CachedFabbindEntry>> {
        FABBIND_FILES_CACHE.get_or_init(|| {
            fleetd_infra::heap::register(|| {
                use fleetd_infra::heap::Reading;
                let r = Reading::new(
                    "bones.ops_passes.fabbind_files",
                    "fleetd-bones/src/ops_passes.rs:FABBIND_FILES_CACHE",
                    "stat-keyed settings/registry cache for fabbind probe_checkout",
                )
                .bound(FABBIND_FILES_CAP);
                let Some(held) = FABBIND_FILES_CACHE.get() else {
                    return Some(vec![r.entries(0)]);
                };
                Some(vec![r.read(held, |r, c| r.entries(c.len()))])
            });
            std::sync::Mutex::new(Vec::new())
        })
    }

    fn read_json_file(path: &Path) -> Option<Value> {
        let bytes = fleetd_infra::fs::read_regular(path).ok()?;
        fleetd_infra::json::decode(&bytes).ok()
    }

    fn cached_regular_lookup(path: &Path) -> Option<(FileStamp, Option<CachedFabbindValue>)> {
        let md = std::fs::symlink_metadata(path).ok()?;
        if !md.file_type().is_file() {
            return None;
        }
        let stamp = FileStamp::from_meta(&md);
        let hit = if stamp.is_settled() {
            fabbind_files_cache()
                .lock()
                .ok()
                .and_then(|held| held.iter().find(|e| e.path == path && e.stamp == stamp).map(|e| e.val.clone()))
        } else {
            None
        };
        Some((stamp, hit))
    }

    fn cached_regular_store(path: &Path, stamp: FileStamp, val: CachedFabbindValue) {
        if !stamp.is_settled() {
            return;
        }
        let unchanged = std::fs::symlink_metadata(path)
            .is_ok_and(|md| md.file_type().is_file() && FileStamp::from_meta(&md) == stamp);
        if !unchanged {
            return;
        }
        if let Ok(mut held) = fabbind_files_cache().lock() {
            held.retain(|e| e.path != path);
            if held.len() >= FABBIND_FILES_CAP {
                held.remove(0);
            }
            held.push(CachedFabbindEntry { path: path.to_path_buf(), stamp, val });
        }
    }

    fn read_client_root_cached(path: &Path) -> String {
        let pre = cached_regular_lookup(path);
        if let Some((_, Some(CachedFabbindValue::ClientRoot(root)))) = &pre {
            return root.clone();
        }
        let Some(settings) = read_json_file(path) else {
            if let Ok(mut held) = fabbind_files_cache().lock() {
                held.retain(|e| e.path != path);
            }
            return String::new();
        };
        let root = settings
            .get("console.fabd_client_root")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_owned();
        if let Some((stamp, _)) = pre {
            cached_regular_store(path, stamp, CachedFabbindValue::ClientRoot(root.clone()));
        }
        root
    }

    fn read_registry_git_projects_cached(path: &Path) -> Option<Option<Vec<PathBuf>>> {
        let pre = cached_regular_lookup(path);
        if let Some((_, Some(CachedFabbindValue::RegistryProjects(projs)))) = &pre {
            return Some(projs.clone());
        }
        let Some(registry) = read_json_file(path) else {
            if let Ok(mut held) = fabbind_files_cache().lock() {
                held.retain(|e| e.path != path);
            }
            return None;
        };
        let projs = registry.get("projects").and_then(Value::as_object).map(|projects| {
            let mut active = Vec::new();
            for row in projects.values() {
                let Some(obj) = row.as_object() else { continue };
                if obj.get("kind").and_then(Value::as_str) != Some("git")
                    || obj.get("retired").and_then(Value::as_bool) == Some(true)
                {
                    continue;
                }
                let p = obj.get("path").and_then(Value::as_str).unwrap_or("");
                if !p.is_empty() {
                    active.push(PathBuf::from(p));
                }
            }
            active
        });
        if let Some((stamp, _)) = pre {
            cached_regular_store(path, stamp, CachedFabbindValue::RegistryProjects(projs.clone()));
        }
        Some(projs)
    }

    /// The registered checkout the shell probe runs from: `stack.fab.probe_cwd` when set, else the checkout of the
    /// git project `console.fabd_client_root` is bound to in `<global>/registry.json`. UNKNOWN's why when neither
    /// names one: never guess a project from a directory's basename, and never run from the home directory.
    pub fn probe_checkout(global: &Path, probe_cwd: &str) -> Result<PathBuf, String> {
        let named = probe_cwd.trim();
        if !named.is_empty() {
            let path = PathBuf::from(named);
            return if path.is_dir() { Ok(path) } else { Err(format!("stack.fab.probe_cwd {named} is not a directory")) };
        }
        let client_root = read_client_root_cached(&global.join("settings.json"));
        if client_root.is_empty() {
            return Err("fleetd is bound to no fabd client (console.fabd_client_root is empty), so it names no project checkout; set stack.fab.probe_cwd".to_owned());
        }
        let reg_path = global.join("registry.json");
        let projects = read_registry_git_projects_cached(&reg_path).ok_or_else(|| {
            format!("the fleet registry did not read ({}), so no project checkout is known; set stack.fab.probe_cwd", reg_path.display())
        })?;
        let Some(projects) = projects else {
            return Err("the fleet registry names no project map; set stack.fab.probe_cwd".to_owned());
        };
        let canonical = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        let target = canonical(&PathBuf::from(client_root));
        let matches: Vec<PathBuf> = projects
            .into_iter()
            .filter(|p| canonical(p) == target)
            .collect();
        match matches.len() {
            1 if matches[0].is_dir() => Ok(matches[0].clone()),
            1 => Err("the project fleetd's fabd client root is bound to has no checkout in the fleet registry; set stack.fab.probe_cwd".to_owned()),
            n => Err(format!("fleetd's fabd client root matches {n} registered projects, so it names no unique checkout; set stack.fab.probe_cwd")),
        }
    }

    pub fn probe(global: &Path, probe_cwd: &str, timeout_s: f64) -> (Option<bool>, String) {
        let cwd = match probe_checkout(global, probe_cwd) {
            Ok(c) => c,
            Err(why) => return (None, format!("the probe could not ask: {why} (UNKNOWN, not broken)")),
        };
        let mut cmd = std::process::Command::new("fab");
        cmd.arg("whoami").current_dir(&cwd).stdin(std::process::Stdio::null());
        for (k, _) in std::env::vars_os() {
            if k.to_string_lossy().starts_with("FABD_") { cmd.env_remove(&k); }
        }
        match fleetd_infra::child::capped(&mut cmd, None, fleetd_infra::time::safe_duration_secs(timeout_s.max(1.0)), 1 << 20) {
            Err(e) => (None, format!("`fab whoami` did not start: {e} (UNKNOWN, not broken)")),
            Ok(g) if !g.finished() => (None, format!("`fab whoami` did not answer in {timeout_s}s (UNKNOWN: a probe that did not answer is no proof the stack is broken)")),
            Ok(g) => {
                let text = if g.err.is_empty() { g.out_text() } else { g.err_text() };
                let line: String = text.lines().next().unwrap_or("").chars().take(160).collect();
                if g.ok() {
                    (Some(true), format!("`fab whoami` answered from {}", cwd.display()))
                } else if text.contains(NO_CHECKOUT) {
                    (None, format!("`fab whoami` ran from {}, no registered project's checkout, so it never asked fabd: {line} (UNKNOWN, not broken)", cwd.display()))
                } else {
                    (Some(false), line)
                }
            }
        }
    }

    fn load_seen(path: &Path) -> Result<Option<FabSeenDoc>, String> {
        match fleetd_infra::fs::read_regular(path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(|e| format!("fabbind state unreadable: {e}")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("fabbind state unreadable: {e}")),
        }
    }

    pub fn record_seen(state_dir: &Path, bad_line: Option<&str>, good: bool, now: f64) -> Result<(), String> {
        fs::create_dir_all(state_dir).map_err(|e| e.to_string())?;
        let path = state_dir.join(SEEN_FILE);
        let _guard = LockGuard::exclusive_until(
            &state_dir.join(format!("{SEEN_FILE}.lock")),
            Instant::now() + Duration::from_secs(5),
            Duration::from_millis(10),
        ).map_err(|e| e.to_string())?;
        let mut doc = load_seen(&path)?.unwrap_or_default();
        if let Some(line) = bad_line { doc.bad = Some(now); doc.line = line.chars().take(160).collect(); }
        else if good { doc.good = Some(now); }
        atomic_write_json(&path, &doc, 0o644)
    }

    pub fn seen(state_dir: &Path, now: f64, window_s: f64) -> (Option<bool>, String) {
        let doc = match load_seen(&state_dir.join(SEEN_FILE)) {
            Ok(opt) => opt.unwrap_or_default(),
            Err(why) => return (None, why),
        };
        let bad = doc.bad.filter(|&t| now - t <= window_s);
        let good = doc.good.filter(|&t| now - t <= window_s);
        match (bad, good) {
            (None, None) => (None, format!("no seat ran fab in the last {}s", window_s as i64)),
            (Some(b), g) if g.is_none_or(|gt| b >= gt) => (Some(false), format!("a seat's fab refused {}s ago: {}", (now - b) as i64, doc.line)),
            (_, Some(g)) => (Some(true), format!("a seat's fab answered {}s ago", (now - g) as i64)),
            _ => (None, String::new()),
        }
    }

    pub fn item(got: Option<&FabProbeResult>, now: f64, max_age_s: f64) -> Option<FabItem> {
        let g = got?;
        let bar = "binds from a registered checkout, no FABD_* set".to_string();
        let age = now - g.at;
        let (state, reading) = if age > max_age_s { ("unmeasured", format!("last probed {}s ago", age as i64)) }
        else { match g.ok {
            None => ("unmeasured", g.line.clone()),
            Some(true) => ("ok", "binds".into()),
            Some(false) => ("broken", format!("a hub shell's fab refuses: {}", g.line)),
        }};
        Some(FabItem { item: "fab client binds".into(), state: state.into(), reading, bar })
    }
}


pub mod acts {
    use super::*;
    pub const OPEN: &str = "open";
    pub const CLOSED: &str = "closed";
    pub const AGED: &str = "aged";
    pub const REMEDY: &str = "act-aged";

    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub struct ActClose { pub by: String, pub evidence: String, pub row: String, pub at: f64 }
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub struct ActRecord {
        pub id: String, pub from: String, pub to: Vec<String>, pub room: String,
        pub dm: bool, pub head: String, pub at: f64, pub closed: BTreeMap<String, ActClose>,
    }
    #[derive(Clone, Debug, Default)]
    pub struct ActsProjection { pub acts: BTreeMap<String, ActRecord>, pub early: BTreeMap<String, Vec<ActClose>> }

    fn apply_close(rec: &mut ActRecord, close: ActClose) {
        let by = close.by.to_lowercase();
        let seat = if rec.to.iter().any(|s| s == &by) { Some(by) }
        else if rec.to.len() == 1 { Some(rec.to[0].clone()) } else { None };
        if let Some(s) = seat { rec.closed.entry(s).or_insert(close); }
    }

    pub fn state_of(rec: &ActRecord, seat: &str, now: f64, horizon_s: f64) -> &'static str {
        if rec.closed.contains_key(seat) { CLOSED } else if now - rec.at >= horizon_s { AGED } else { OPEN }
    }
    fn where_str(rec: &ActRecord) -> String { if rec.dm { "dm".into() } else { format!("#{}", rec.room) } }

    impl ActsProjection {
        pub fn apply_posted(&mut self, mut rec: ActRecord, horizon_s: f64) {
            let cut = rec.at - 2.0 * horizon_s;
            if !self.acts.contains_key(&rec.id) {
                for c in self.early.remove(&rec.id).unwrap_or_default() { apply_close(&mut rec, c); }
                self.acts.insert(rec.id.clone(), rec);
                self.acts.retain(|_, r| r.at >= cut);
            }
            self.early.retain(|_, rows| !rows.iter().all(|r| r.at < cut));
        }
        pub fn apply_closed(&mut self, ask: &str, close: ActClose, horizon_s: f64) {
            let cut = close.at - 2.0 * horizon_s;
            if let Some(rec) = self.acts.get_mut(ask) { apply_close(rec, close); }
            else { self.early.entry(ask.to_string()).or_default().push(close); }
            self.early.retain(|_, rows| !rows.iter().all(|r| r.at < cut));
        }
        pub fn open_for(&self, seat: &str, now: f64, horizon_s: f64) -> Vec<&ActRecord> {
            let target = seat.to_lowercase();
            let mut out: Vec<_> = self.acts.values().filter(|r| r.to.iter().any(|s| s == &target) && state_of(r, &target, now, horizon_s) == OPEN).collect();
            out.sort_by(|a, b| a.at.partial_cmp(&b.at).unwrap_or(std::cmp::Ordering::Equal));
            out
        }
        pub fn query(&self, args: &[String], now: f64, horizon_s: f64) -> Vec<String> {
            let seat_filter = args.iter().position(|a| a == "--seat").and_then(|i| args.get(i + 1)).map(|s| s.to_lowercase());
            let show_all = args.iter().any(|a| a == "--all");
            let mut recs: Vec<_> = self.acts.values().collect();
            recs.sort_by(|a, b| a.at.partial_cmp(&b.at).unwrap_or(std::cmp::Ordering::Equal));
            let mut pairs = Vec::new();
            for r in recs {
                for s in &r.to {
                    if seat_filter.as_deref().is_none_or(|f| f == s.as_str()) { pairs.push((r, s.as_str())); }
                }
            }
            let (mut open_n, mut closed_n, mut aged_n) = (0, 0, 0);
            for &(r, s) in &pairs {
                match state_of(r, s, now, horizon_s) { OPEN => open_n += 1, CLOSED => closed_n += 1, _ => aged_n += 1 }
            }
            let seat_clause = seat_filter.as_deref().map(|s| format!(" (asked of @{s})")).unwrap_or_default();
            let mut lines = vec![format!(
                "[ACT] asks open as work of their addressee: {open_n}{seat_clause}; aged out unclosed after {}h: {aged_n}; closed with evidence: {closed_n}. One closes with `fleet chat ack ID done --sha SHA|--task ID|--reply ROWID`",
                (horizon_s as i64) / 3600
            )];
            for &(rec, s) in &pairs[pairs.len().saturating_sub(80)..] {
                let word = state_of(rec, s, now, horizon_s);
                if word != OPEN && !show_all { continue; }
                let tail = if let Some(done) = rec.closed.get(s) { format!("closed by @{}: {} (row {})", done.by, done.evidence, done.row) }
                else if word == AGED { "NOT CLOSED, aged out".into() }
                else { format!("open {}", fleetd_infra::time::age_m_hm(now - rec.at)) };
                let head: String = rec.head.chars().take(100).collect();
                lines.push(format!("  {} {} @{} -> @{s} {}  {tail}: {head}", clock_day_hm(rec.at), rec.id, rec.from, where_str(rec)));
            }
            lines
        }
    }
}


pub mod precompute {
    use super::*;
    pub const ARM_TABLE: &str = "tengu_amber_moleskin";
    pub const ARM_SCALAR: &str = "tengu_amber_rokovoko";
    pub const ARM_DEFAULT: f64 = 0.2;
    pub const REPLY_RESERVE: i64 = 20_000;
    pub const COMPACT_MARGIN: i64 = 13_000;
    pub const MIN_ARM_WINDOW: i64 = 200_000;

    #[derive(Clone, Debug, PartialEq)]
    pub struct BoundaryRow { pub at: Option<f64>, pub auto: bool, pub precomputed: bool, pub ms: Option<f64> }
    #[derive(Clone, Debug, PartialEq)]
    pub struct CompactionSummary { pub n: usize, pub precomputed: usize, pub median_s: Option<f64>, pub max_s: Option<f64> }

    pub fn boundary_row(line: &str) -> Option<BoundaryRow> {
        let d: Value = serde_json::from_str(line).ok()?;
        let obj = d.as_object()?;
        if obj.get("type").and_then(Value::as_str) != Some("system")
            || obj.get("subtype").and_then(Value::as_str) != Some("compact_boundary")
            || obj.get("isSidechain").and_then(Value::as_bool) == Some(true) { return None; }
        let meta = obj.get("compactMetadata").and_then(Value::as_object);
        Some(BoundaryRow {
            at: obj.get("timestamp").and_then(Value::as_str).and_then(UtcTimestamp::parse_iso_utc).map(UtcTimestamp::as_unix_f64),
            auto: meta.and_then(|m| m.get("trigger")).and_then(Value::as_str) == Some("auto"),
            precomputed: meta.and_then(|m| m.get("precomputed")).and_then(Value::as_bool) == Some(true),
            ms: meta.and_then(|m| m.get("durationMs")).and_then(Value::as_f64),
        })
    }

    fn valid_fraction(v: Option<&Value>) -> Option<f64> { v?.as_f64().filter(|f| (0.0..1.0).contains(f)) }

    pub fn arm_fraction(feats: &Map<String, Value>, window: i64) -> f64 {
        if let Some(table) = feats.get(ARM_TABLE).and_then(Value::as_object).filter(|t| !t.is_empty()) {
            let all_ok = table.values().all(|v| v.as_object().is_some_and(|o| valid_fraction(o.get("repl")).is_some() && valid_fraction(o.get("sdk")).is_some()));
            if all_ok {
                if let Some(repl) = table.get(&window.to_string()).or_else(|| table.get("default")).and_then(Value::as_object).and_then(|e| valid_fraction(e.get("repl"))) {
                    return repl;
                }
            }
        }
        valid_fraction(feats.get(ARM_SCALAR)).unwrap_or(ARM_DEFAULT)
    }

    pub fn arm_points(env: &BTreeMap<String, String>, feats: &Map<String, Value>) -> Option<(Option<i64>, i64)> {
        let window: i64 = env.get("CLAUDE_CODE_AUTO_COMPACT_WINDOW").map(|s| s.parse().ok()).unwrap_or(Some(0))?;
        let pct: f64 = env.get("CLAUDE_AUTOCOMPACT_PCT_OVERRIDE").map(|s| s.parse().ok()).unwrap_or(Some(0.0))?;
        if window <= REPLY_RESERVE { return None; }
        let w = window - REPLY_RESERVE;
        let compact = if pct > 0.0 && pct <= 100.0 { ((w as f64 * pct / 100.0).floor() as i64).min(w - COMPACT_MARGIN) } else { w - COMPACT_MARGIN };
        if window < MIN_ARM_WINDOW { return Some((None, compact)); }
        Some((Some((w - (w as f64 * arm_fraction(feats, window)).round() as i64).min(compact)), compact))
    }

    pub fn no_head_start(points: Option<(Option<i64>, i64)>) -> bool {
        matches!(points, Some((None, _))) || matches!(points, Some((Some(a), c)) if a >= c)
    }

    pub fn head_start_cause(env: &BTreeMap<String, String>, points: Option<(Option<i64>, i64)>) -> Option<String> {
        if !no_head_start(points) { return None; }
        let (arm, compact) = points?;
        if arm.is_none() {
            return Some(format!("its precompute has no head start: its window is under {} tokens, where precompute never arms", fmt_commas(MIN_ARM_WINDOW)));
        }
        if let Some(pct) = env.get("CLAUDE_AUTOCOMPACT_PCT_OVERRIDE").filter(|s| !s.is_empty()) {
            return Some(format!("its precompute has no head start: CLAUDE_AUTOCOMPACT_PCT_OVERRIDE={pct} puts its compaction at its arm point (about {} tokens), so every compaction pays the whole summary and a relaunch cannot change that", fmt_commas(compact)));
        }
        Some(format!("its precompute has no head start: its compaction point is at or under its arm point (about {} tokens), so every compaction pays the whole summary", fmt_commas(compact)))
    }

    pub fn summary(rows: &[BoundaryRow]) -> Option<CompactionSummary> {
        if rows.is_empty() { return None; }
        let mut stalls: Vec<f64> = rows.iter().filter_map(|r| r.ms.map(|m| m / 1000.0)).collect();
        stalls.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let median_s = (!stalls.is_empty()).then(|| {
            let m = stalls.len() / 2;
            let raw = if stalls.len() % 2 == 1 { stalls[m] } else { (stalls[m - 1] + stalls[m]) / 2.0 };
            (raw * 10.0).round() / 10.0
        });
        Some(CompactionSummary { n: rows.len(), precomputed: rows.iter().filter(|r| r.precomputed).count(), median_s, max_s: stalls.last().map(|&v| (v * 10.0).round() / 10.0) })
    }
}


pub mod sidecar {
    pub const READONLY_CONSOLE_OPS: [&str; 11] = [
        "work.list", "task.list", "hook.stats", "identity.stats", "chat.index",
        "settings.get", "settings.list", "seat.list", "events.list", "sessions.list", "agreement.list",
    ];
    pub fn is_readonly_console_op(name: &str) -> bool { READONLY_CONSOLE_OPS.contains(&name) }
    pub fn is_python_front_cmdline(raw_bytes: &[u8]) -> bool {
        let parts: Vec<String> = raw_bytes.split(|&b| b == 0).filter(|s| !s.is_empty()).map(|s| String::from_utf8_lossy(s).to_string()).collect();
        let Some(first) = parts.first() else { return false; };
        let exe = std::path::Path::new(first).file_name().and_then(|s| s.to_str()).unwrap_or("").to_lowercase();
        if exe.starts_with("python") { return true; }
        parts.iter().any(|tok| {
            let base = std::path::Path::new(tok).file_name().and_then(|s| s.to_str()).unwrap_or("").to_lowercase();
            matches!(base.as_str(), "fleetd" | "fleetd.py") || tok == "fleetd.main"
        })
    }
}


pub mod actuators {
    use super::*;
    pub const NOUN_GATE_BACKOFF_S: [f64; 3] = [900.0, 3600.0, 14_400.0];

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub enum ReversibilityClass { A, B, C }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "snake_case")]
    pub enum OversightLevel { Propose, ActAndNotify, ActIntoDigest, ActAndLog }
    impl OversightLevel {
        pub fn next(self) -> Option<Self> {
            match self { Self::Propose => Some(Self::ActAndNotify), Self::ActAndNotify => Some(Self::ActIntoDigest), Self::ActIntoDigest => Some(Self::ActAndLog), Self::ActAndLog => None }
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "lowercase")]
    pub enum TriStatus { Ok, Acted, Unknown }

    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub struct Reading { pub ok: bool, pub value: Value, pub rev: i64, pub source: String, pub ts: f64, pub freshness_s: f64, pub why: Option<String> }
    impl Reading {
        pub fn ok(value: Value, rev: i64, source: &str, ts: f64, freshness_s: f64) -> Self {
            Self { ok: true, value, rev, source: source.into(), ts, freshness_s, why: None }
        }
        pub fn unknown(why: &str, source: &str, ts: f64) -> Self {
            Self { ok: false, value: Value::Null, rev: 0, source: source.into(), ts, freshness_s: 0.0, why: Some(why.into()) }
        }
    }

    #[derive(Clone, Debug, PartialEq)]
    pub struct Outcome { pub status: TriStatus, pub reason: String, pub receipt_id: Option<String>, pub should_wake: bool }
    #[derive(Clone, Debug, PartialEq)]
    pub struct ActResult { pub summary: String, pub undo_payload: Value }

    #[derive(Clone, Debug)]
    pub struct ActuatorCapability {
        pub actuator_id: String, pub reversibility_class: ReversibilityClass, pub noun_kind: String,
        pub sensor_freshness_s: f64, pub evidence_coverage: Vec<String>, pub rate_limit_max: usize,
        pub rate_limit_window_s: f64, pub hysteresis_band: Option<(f64, f64)>,
        pub cost_1x_desc: String, pub cost_10x_desc: String, pub setting_key: String, pub undo_proof: String,
    }

    impl ActuatorCapability {
        pub fn validate(&self) -> Result<(), String> {
            if self.actuator_id.is_empty() || self.noun_kind.is_empty() || self.setting_key.is_empty() { return Err("capability identity, noun and setting are required".into()); }
            if !self.sensor_freshness_s.is_finite() || self.sensor_freshness_s <= 0.0 || self.rate_limit_max < 1 || !self.rate_limit_window_s.is_finite() || self.rate_limit_window_s <= 0.0 {
                return Err("positive finite freshness and rate limits required".into());
            }
            if self.evidence_coverage.is_empty() { return Err("explicit evidence coverage and preconditions required".into()); }
            if self.reversibility_class == ReversibilityClass::A && self.undo_proof.is_empty() { return Err("Class A requires a named executed undo restoration test".into()); }
            if let Some((lo, hi)) = self.hysteresis_band { if !lo.is_finite() || !hi.is_finite() || lo >= hi { return Err("hysteresis must have finite low < high".into()); } }
            if self.cost_1x_desc.is_empty() || self.cost_10x_desc.is_empty() { return Err("cost measurement descriptions required".into()); }
            Ok(())
        }
        fn contract(&self) -> Value {
            let cls = match self.reversibility_class { ReversibilityClass::A => "A", ReversibilityClass::B => "B", ReversibilityClass::C => "C" };
            serde_json::json!({"noun": self.noun_kind, "cls": cls, "coverage": self.evidence_coverage, "freshness": self.sensor_freshness_s, "setting": self.setting_key, "rate": [self.rate_limit_max, self.rate_limit_window_s], "band": self.hysteresis_band, "undo_proof": self.undo_proof})
        }
    }

    pub fn idempotency_key(payload: &Value) -> Result<String, String> { Ok(sha256_hex(canonical_json(payload)?.as_bytes())) }

    #[derive(Clone, Debug)]
    pub struct Receipt {
        pub receipt_id: String, pub actuator_id: String, pub noun_kind: String, pub noun_id: String,
        pub pre_rev: i64, pub post_act_rev: i64, pub undo_payload: Value, pub agent_id: String,
        pub overseer: Option<String>, pub level: OversightLevel, pub at: f64, pub read_ts: Option<f64>,
        pub overridden: bool, pub override_actor: Option<String>, pub retracted: bool,
    }
    #[derive(Clone, Debug)]
    pub struct Sample { pub actuator_id: String, pub receipt_id: Option<String>, pub verdict: String, pub measured: bool, pub closes_at: f64, pub cost_regression: bool }
    #[derive(Clone, Debug, Default, PartialEq)]
    pub struct Denominator {
        pub acted_ok: usize, pub acted_harmful: usize, pub overridden: usize, pub retracted: usize,
        pub quiet_ok: usize, pub quiet_harmful_miss: usize, pub unread_unknown: usize,
        pub right_censored_unknown: usize, pub unmeasured_unknown: usize, pub cost_regressions: usize,
        pub total: usize, pub unknown: usize,
    }
    #[derive(Clone, Debug)]
    struct ConfigRow { cap: ActuatorCapability, contract: String, level: OversightLevel, enabled: bool, breaker: bool, graduated_n: usize }
    #[derive(Clone, Debug, Default)]
    struct NounRev { rev: i64, owner: Option<String> }

    pub struct ActuatorEngine {
        configs: BTreeMap<String, ConfigRow>, nouns: BTreeMap<(String, String), NounRev>,
        receipts: BTreeMap<String, Receipt>, samples: BTreeMap<String, Sample>,
        latches: BTreeMap<(String, String), bool>, sensor_health: BTreeMap<(String, String), (f64, bool)>,
        unknown_after_s: f64, global_enabled: bool,
    }

    fn out(status: TriStatus, reason: impl Into<String>, receipt_id: Option<String>, should_wake: bool) -> Outcome {
        Outcome { status, reason: reason.into(), receipt_id, should_wake }
    }

    impl ActuatorEngine {
        pub fn new(unknown_after_s: f64) -> Self {
            Self { configs: BTreeMap::new(), nouns: BTreeMap::new(), receipts: BTreeMap::new(), samples: BTreeMap::new(), latches: BTreeMap::new(), sensor_health: BTreeMap::new(), unknown_after_s, global_enabled: true }
        }
        pub fn register(&mut self, cap: ActuatorCapability, level: Option<OversightLevel>, automatic: Option<bool>) -> Result<(), String> {
            cap.validate()?;
            let mut lvl = level.unwrap_or(if cap.reversibility_class == ReversibilityClass::A { OversightLevel::ActIntoDigest } else { OversightLevel::Propose });
            if cap.reversibility_class == ReversibilityClass::C && (automatic == Some(true) || lvl != OversightLevel::Propose) { return Err("Class C is code-locked non-automatic".into()); }
            if automatic == Some(false) { lvl = OversightLevel::Propose; }
            if automatic == Some(true) && lvl == OversightLevel::Propose { lvl = OversightLevel::ActAndNotify; }
            let contract = canonical_json(&cap.contract())?;
            if let Some(prev) = self.configs.get(&cap.actuator_id) {
                return Err(if prev.contract != contract { "capability_changed: explicit migration required" } else { "remedy already registered" }.into());
            }
            self.configs.insert(cap.actuator_id.clone(), ConfigRow { cap, contract, level: lvl, enabled: true, breaker: false, graduated_n: 0 });
            Ok(())
        }
        pub fn revision(&self, noun_kind: &str, noun_id: &str) -> i64 {
            self.nouns.get(&(noun_kind.to_string(), noun_id.to_string())).map_or(0, |n| n.rev)
        }
        fn record_unknown(&mut self, aid: &str, noun_id: &str, reason: &str, now: f64) -> Outcome {
            let entry = self.sensor_health.entry((aid.to_string(), noun_id.to_string())).or_insert((now, false));
            let wake = now - entry.0 >= self.unknown_after_s && !entry.1;
            if wake { entry.1 = true; }
            out(TriStatus::Unknown, reason, None, wake)
        }

        #[allow(clippy::too_many_arguments)]
        pub fn compare_and_act<Pre, Act>(
            &mut self, actuator_id: &str, noun_id: &str, reading: &Reading, decision_rev: i64,
            payload: Value, agent_id: &str, overseer: Option<&str>, now: f64, automatic: bool,
            precondition: Pre, act_fn: Act,
        ) -> Result<Outcome, String>
        where Pre: FnOnce(&Reading, &Value) -> Option<bool>, Act: FnOnce(&Reading, &Value) -> Result<ActResult, String> {
            let cfg = self.configs.get(actuator_id).ok_or_else(|| format!("unknown actuator {actuator_id}"))?.clone();
            if cfg.cap.reversibility_class == ReversibilityClass::C {
                if automatic { return Err("Class C is code-locked non-automatic".into()); }
                return Ok(out(TriStatus::Ok, "owner-gated proposal; no act", None, false));
            }
            if !self.global_enabled || !cfg.enabled { return Ok(out(TriStatus::Ok, "disabled", None, false)); }
            if cfg.breaker { return Ok(out(TriStatus::Unknown, "circuit_breaker", None, false)); }
            if !reading.ok { return Ok(self.record_unknown(actuator_id, noun_id, reading.why.as_deref().unwrap_or("typed reading required"), now)); }
            let age = now - reading.ts;
            if !age.is_finite() || !reading.freshness_s.is_finite() || age < 0.0 || age > cfg.cap.sensor_freshness_s.min(reading.freshness_s) {
                return Ok(self.record_unknown(actuator_id, noun_id, "stale or invalid timestamp", now));
            }
            let Some(val_obj) = reading.value.as_object() else { return Ok(self.record_unknown(actuator_id, noun_id, "incomplete evidence coverage", now)); };
            if cfg.cap.evidence_coverage.iter().any(|k| val_obj.get(k).is_none_or(Value::is_null)) {
                return Ok(self.record_unknown(actuator_id, noun_id, "incomplete evidence coverage", now));
            }
            if reading.rev != decision_rev { return Ok(out(TriStatus::Unknown, "reading_revision_mismatch", None, false)); }
            let envelope = serde_json::json!({"actuator_id": actuator_id, "contract": cfg.cap.contract(), "noun_kind": cfg.cap.noun_kind, "noun_id": noun_id, "decision_rev": decision_rev, "reading": reading, "payload": payload, "agent_id": agent_id});
            let key = idempotency_key(&envelope)?;
            if self.receipts.contains_key(&key) { return Ok(out(TriStatus::Ok, "already_recorded", Some(key), false)); }
            let noun_key = (cfg.cap.noun_kind.clone(), noun_id.to_string());
            let noun = self.nouns.entry(noun_key.clone()).or_default().clone();
            if noun.rev != decision_rev { return Ok(out(TriStatus::Unknown, "decision_revision_conflict", None, false)); }
            if noun.owner.as_deref().is_some_and(|o| o != actuator_id) { return Ok(out(TriStatus::Unknown, "noun_owned_by_other_actuator", None, false)); }
            let pair_key = (actuator_id.to_string(), noun_id.to_string());
            match precondition(reading, &payload) {
                None => return Ok(self.record_unknown(actuator_id, noun_id, "precondition UNKNOWN", now)),
                Some(false) => { self.sensor_health.remove(&pair_key); self.latches.insert(pair_key, true); return Ok(out(TriStatus::Ok, "known_negative", None, false)); }
                Some(true) => {}
            }
            self.sensor_health.remove(&pair_key);
            if let Some((lo, hi)) = cfg.cap.hysteresis_band {
                let Some(sig) = val_obj.get("signal").and_then(Value::as_f64).filter(|s| s.is_finite()) else {
                    return Ok(self.record_unknown(actuator_id, noun_id, "missing hysteresis signal", now));
                };
                if sig <= lo { self.latches.insert(pair_key.clone(), true); }
                if sig < hi || !self.latches.get(&pair_key).copied().unwrap_or(true) { return Ok(out(TriStatus::Ok, "hysteresis", None, false)); }
            }
            let valid_ov = overseer.map(str::trim).filter(|o| !o.is_empty() && !o.eq_ignore_ascii_case(agent_id));
            if valid_ov.is_none() || (cfg.level == OversightLevel::Propose && automatic) {
                let why = if valid_ov.is_none() { "proposed; no act: overseer: independent seat unavailable" } else { "proposed; no act" };
                return Ok(out(TriStatus::Ok, why, Some(key), false));
            }
            let recent_n = self.receipts.values().filter(|r| r.actuator_id == actuator_id && r.at > now - cfg.cap.rate_limit_window_s).count();
            if recent_n >= cfg.cap.rate_limit_max { return Ok(out(TriStatus::Ok, "rate_limited", None, false)); }
            let res = act_fn(reading, &payload)?;
            let post = decision_rev.checked_add(1).ok_or_else(|| "revision overflow".to_string())?;
            self.nouns.insert(noun_key, NounRev { rev: post, owner: Some(actuator_id.to_string()) });
            let wake = cfg.cap.reversibility_class == ReversibilityClass::B && cfg.level == OversightLevel::ActAndNotify;
            self.receipts.insert(key.clone(), Receipt {
                receipt_id: key.clone(), actuator_id: actuator_id.to_string(), noun_kind: cfg.cap.noun_kind, noun_id: noun_id.to_string(),
                pre_rev: decision_rev, post_act_rev: post, undo_payload: res.undo_payload, agent_id: agent_id.to_string(),
                overseer: valid_ov.map(ToString::to_string), level: cfg.level, at: now, read_ts: None, overridden: false, override_actor: None, retracted: false,
            });
            self.latches.insert(pair_key, false);
            Ok(out(TriStatus::Acted, res.summary, Some(key), wake))
        }

        pub fn undo<F>(&mut self, receipt_id: &str, actor: &str, reason: &str, now: f64, undo_fn: F) -> Result<Outcome, String>
        where F: FnOnce(&Value) -> Result<bool, String> {
            if actor.is_empty() || reason.is_empty() { return Err("undo requires actor and reason".into()); }
            let Some(rec) = self.receipts.get(receipt_id).cloned() else { return Ok(out(TriStatus::Unknown, "receipt_missing", None, false)); };
            if rec.overridden {
                if rec.overseer.as_deref().is_some_and(|ov| ov.eq_ignore_ascii_case(actor))
                    && !rec.override_actor.as_deref().is_some_and(|a| a.eq_ignore_ascii_case(actor)) {
                    if let Some(slot) = self.receipts.get_mut(receipt_id) { slot.override_actor = Some(actor.to_string()); }
                    let (_, wake) = self.evaluate(&rec.actuator_id, 20, now)?;
                    return Ok(out(TriStatus::Ok, "overseer judgement recorded on retracted act", Some(receipt_id.to_string()), wake));
                }
                return Ok(out(TriStatus::Ok, "already_undone", Some(receipt_id.to_string()), false));
            }
            if self.revision(&rec.noun_kind, &rec.noun_id) != rec.post_act_rev { return Err("newer_work_present".into()); }
            if !undo_fn(&rec.undo_payload)? { return Err("undo did not establish restoration".into()); }
            if let Some(noun) = self.nouns.get_mut(&(rec.noun_kind.clone(), rec.noun_id.clone())) { noun.rev = noun.rev.saturating_add(1); }
            if let Some(slot) = self.receipts.get_mut(receipt_id) {
                slot.overridden = true; slot.override_actor = Some(actor.to_string()); slot.retracted = actor.eq_ignore_ascii_case(&rec.agent_id);
            }
            let (_, wake) = self.evaluate(&rec.actuator_id, 20, now)?;
            Ok(out(TriStatus::Acted, "restored", Some(receipt_id.to_string()), wake))
        }

        pub fn denominator(&self, actuator_id: &str, now: f64) -> Denominator {
            let mut d = Denominator::default();
            for r in self.receipts.values().filter(|r| r.actuator_id == actuator_id) {
                d.total += 1;
                if r.overridden && r.overseer.is_some() && r.override_actor == r.overseer { d.overridden += 1; }
                if r.overridden && r.retracted && r.override_actor != r.overseer { d.retracted += 1; }
                let sample = self.samples.values().find(|s| s.receipt_id.as_deref() == Some(r.receipt_id.as_str()));
                if sample.is_some_and(|s| s.cost_regression) { d.cost_regressions += 1; }
                if r.read_ts.is_none() { d.unread_unknown += 1; }
                else if let Some(s) = sample {
                    if s.closes_at > now { d.right_censored_unknown += 1; }
                    else if !s.measured || s.verdict == "unknown" { d.unmeasured_unknown += 1; }
                    else if s.verdict == "acted_ok" { d.acted_ok += 1; }
                    else if s.verdict == "acted_harmful" { d.acted_harmful += 1; }
                } else { d.unmeasured_unknown += 1; }
            }
            for s in self.samples.values().filter(|s| s.actuator_id == actuator_id && s.receipt_id.is_none()) {
                d.total += 1;
                if s.cost_regression { d.cost_regressions += 1; }
                if s.closes_at > now { d.right_censored_unknown += 1; }
                else if !s.measured || s.verdict == "unknown" { d.unmeasured_unknown += 1; }
                else if s.verdict == "quiet_ok" { d.quiet_ok += 1; }
                else if s.verdict == "quiet_harmful_miss" { d.quiet_harmful_miss += 1; }
            }
            d.unknown = d.unread_unknown + d.right_censored_unknown + d.unmeasured_unknown;
            d
        }

        pub fn evaluate(&mut self, actuator_id: &str, min_samples: usize, now: f64) -> Result<(OversightLevel, bool), String> {
            if min_samples < 20 { return Err("graduation requires at least 20 samples per rung".into()); }
            let counts = self.denominator(actuator_id, now);
            let acted_n = self.receipts.values().filter(|r| r.actuator_id == actuator_id).count();
            let quiet_n = counts.total.saturating_sub(acted_n);
            let bad = counts.cost_regressions > 0
                || (counts.acted_harmful as f64 / acted_n.max(1) as f64) > 0.05
                || ((counts.overridden + counts.retracted) as f64 / acted_n.max(1) as f64) > 0.05
                || (counts.quiet_harmful_miss as f64 / quiet_n.max(1) as f64) > 0.05
                || (counts.total >= min_samples && (counts.unknown as f64 / counts.total as f64) > 0.1);
            let cfg = self.configs.get_mut(actuator_id).ok_or_else(|| format!("unknown actuator {actuator_id}"))?;
            let (mut wake, known) = (false, counts.total.saturating_sub(counts.unknown));
            if bad && cfg.level != OversightLevel::Propose { cfg.level = OversightLevel::Propose; cfg.graduated_n = known; wake = true; }
            if !bad && cfg.cap.reversibility_class != ReversibilityClass::C && !cfg.breaker
                && known >= cfg.graduated_n.saturating_add(min_samples) && counts.acted_ok >= min_samples / 2
                && counts.quiet_ok >= min_samples / 2 && (counts.unknown as f64 / counts.total.max(1) as f64) <= 0.1 {
                if let Some(next) = cfg.level.next() { cfg.level = next; cfg.graduated_n = known; }
            }
            Ok((cfg.level, wake))
        }
    }
}

#[cfg(test)]
mod prod_panic_audit_tests {
    use super::rollout::{RolloutConfig, RolloutState};

    #[test]
    fn prod_panic_audit_rollout_query_handles_multibyte_sha() {
        let mut st = RolloutState::default();
        let sha = format!("a{}", "é".repeat(6));
        st.apply(1_700_000_000.0, Some(&sha), Some(3), Some(1_700_000_000.0), None);
        let lines = st.query(1_700_000_010.0, 3600.0, &RolloutConfig::default());
        assert!(lines.len() >= 2);
    }

    #[test]
    fn audit18_fabbind_corrupt_state_not_wiped() {
        use super::fabbind;

        let dir = std::env::temp_dir().join(format!("fleet-audit18-fabbind-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(fabbind::SEEN_FILE);
        std::fs::write(&path, "{corrupt-fabbind").unwrap();

        let rec = fabbind::record_seen(&dir, None, true, 1000.0);
        let (ok, msg) = fabbind::seen(&dir, 1010.0, 60.0);
        let after = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_dir_all(&dir);

        assert!(rec.is_err(), "fabbind::record_seen must refuse to overwrite corrupt state");
        assert_eq!(after, "{corrupt-fabbind", "corrupt fabbind-seen.json must remain intact");
        assert_eq!(ok, None);
        assert!(msg.contains("unreadable"), "fabbind::seen must report unreadable state, got: {msg}");
    }
}

#[cfg(test)]
mod hardening_w2_tests {
    use super::fabbind;
    use serde_json::json;

    #[test]
    fn fabbind_seen_refuses_symlink() {
        let dir = std::env::temp_dir().join(format!("g5-ops-fabbind-sym-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let outside = dir.join("outside.json");
        std::fs::write(&outside, json!({"bad": 95.0, "good": null, "line": "refused"}).to_string()).unwrap();
        let link = dir.join(fabbind::SEEN_FILE);
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        let (ok, _msg) = fabbind::seen(&dir, 100.0, 60.0);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(ok, None, "fabbind::seen must refuse symlinked seen file");
    }

    #[test]
    fn fabbind_probe_checkout_caches_unchanged_settings_and_registry() {
        use std::time::Duration;

        let dir = std::env::temp_dir().join(format!(
            "ops-fabbind-cache-{}-{}",
            std::process::id(),
            fleetd_infra::time::unix_now_ns().unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let project = dir.join("proj-a");
        std::fs::create_dir_all(&project).unwrap();

        let mut settings = serde_json::Map::new();
        settings.insert("console.fabd_client_root".into(), json!(project.display().to_string()));
        settings.insert("pad".into(), json!("p".repeat(64 * 1024)));
        std::fs::write(dir.join("settings.json"), serde_json::Value::Object(settings).to_string()).unwrap();

        let mut projects = serde_json::Map::new();
        projects.insert(
            "proj-a".into(),
            json!({"kind": "git", "path": project.display().to_string(), "retired": false}),
        );
        for i in 0..400 {
            projects.insert(
                format!("other-{i:04}"),
                json!({"kind": "git", "path": format!("/tmp/other-{i:04}"), "retired": true, "note": "x".repeat(256)}),
            );
        }
        std::fs::write(dir.join("registry.json"), json!({"projects": projects}).to_string()).unwrap();

        let _clk = fleetd_infra::time::advance_test_clock(Duration::from_secs(3));

        // Warm call resolves the checkout.
        let first = fabbind::probe_checkout(&dir, "").expect("resolves proj-a");
        assert_eq!(first, project);

        // 10 steady-state calls must hit stat-verified cache with ~0 bytes read.
        let mark = fleetd_infra::proc::thread_read_mark();
        for _ in 0..10 {
            assert_eq!(fabbind::probe_checkout(&dir, "").expect("cached proj-a"), project);
        }
        let read_bytes = fleetd_infra::proc::thread_read_delta(mark).unwrap_or(0);
        assert!(
            read_bytes < 8_192,
            "10 steady-state probe_checkout calls over 192 KiB settings+registry read {read_bytes} B (expected < 8 KiB)"
        );

        // Mutating registry.json invalidates immediately.
        std::fs::write(dir.join("registry.json"), json!({"projects": {}}).to_string()).unwrap();
        let err = fabbind::probe_checkout(&dir, "").unwrap_err();
        assert!(err.contains("matches 0 registered projects"), "unexpected err: {err}");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
