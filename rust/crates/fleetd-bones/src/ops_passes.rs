
#![forbid(unsafe_code)]

use crate::health_passes::clock_day_hm;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};


pub mod fabbind {
    use super::*;
    pub const NO_CHECKOUT: &str = "is no registered project's checkout";
    pub const SEEN_FILE: &str = "fabbind-seen.json";

    #[derive(Clone, Debug, Default, Serialize, Deserialize)]
    pub struct FabSeenDoc { pub bad: Option<f64>, pub good: Option<f64>, pub line: String }
    #[derive(Clone, Debug)]
    pub struct FabProbeResult { pub at: f64, pub ok: Option<bool>, pub line: String }
    #[derive(Clone, Debug, PartialEq)]
    pub struct FabItem { pub item: String, pub state: String, pub reading: String, pub bar: String }

    use fleetd_infra::filecache::FileStamp;

    const FABBIND_FILES_CAP: usize = 16;
    const FABBIND_RACY_NS: i128 = 2_000_000_000;

    fn settled(stamp: &FileStamp) -> bool {
        fleetd_infra::time::unix_now_ns().is_some_and(|now| now - stamp.changed_ns() >= FABBIND_RACY_NS)
    }

    #[derive(Clone)]
    struct RegistryGitProject {
        key: String,
        name: String,
        aliases: Vec<String>,
        path: PathBuf,
    }

    #[derive(Clone)]
    enum CachedFabbindValue {
        ClientRoot(String),
        /// Each live git project's registry key, name, inline aliases, and checkout.
        RegistryProjects(Option<Vec<RegistryGitProject>>),
        /// Authored layer `projects.<key>.aliases` (former names written by project renames).
        AuthoredAliases(std::collections::BTreeMap<String, Vec<String>>),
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
        let hit = if settled(&stamp) {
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
        if !settled(&stamp) {
            return;
        }
        let unchanged = std::fs::symlink_metadata(path)
            .is_ok_and(|md| md.file_type().is_file() && FileStamp::from_meta(&md) == stamp);
        if !unchanged {
            return;
        }
        if let Ok(mut held) = fabbind_files_cache().lock() {
            fleetd_infra::filecache::hold_newest(&mut held, FABBIND_FILES_CAP, CachedFabbindEntry { path: path.to_path_buf(), stamp, val }, |a, b| a.path == b.path);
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

    fn read_registry_git_projects_cached(path: &Path) -> Option<Option<Vec<RegistryGitProject>>> {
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
            for (key, row) in projects {
                let Some(obj) = row.as_object() else { continue };
                if obj.get("kind").and_then(Value::as_str) != Some("git")
                    || obj.get("retired").and_then(Value::as_bool) == Some(true)
                {
                    continue;
                }
                let p = obj.get("path").and_then(Value::as_str).unwrap_or("");
                if !p.is_empty() {
                    let name = obj.get("name").and_then(Value::as_str).unwrap_or(key);
                    let aliases: Vec<String> = obj
                        .get("aliases")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .collect();
                    active.push(RegistryGitProject {
                        key: key.clone(),
                        name: name.to_owned(),
                        aliases,
                        path: PathBuf::from(p),
                    });
                }
            }
            active
        });
        if let Some((stamp, _)) = pre {
            cached_regular_store(path, stamp, CachedFabbindValue::RegistryProjects(projs.clone()));
        }
        Some(projs)
    }

    /// The authored registry layer beside `global` when present, else `<home>/.fab/_global/registry-authored.json`
    /// when `global` is `<home>/<product>/_global` (same lookup as `fleetd-seats::team::authored_path`).
    fn authored_registry_path(global: &Path) -> PathBuf {
        let beside = global.join("registry-authored.json");
        if std::fs::symlink_metadata(&beside).is_ok() {
            return beside;
        }
        let hub = (global.file_name().and_then(|n| n.to_str()) == Some("_global"))
            .then(|| global.parent().and_then(Path::parent))
            .flatten();
        hub.map_or(beside, |home| home.join(".fab/_global/registry-authored.json"))
    }

    fn read_authored_aliases_cached(path: &Path) -> std::collections::BTreeMap<String, Vec<String>> {
        let pre = cached_regular_lookup(path);
        if let Some((_, Some(CachedFabbindValue::AuthoredAliases(aliases)))) = &pre {
            return aliases.clone();
        }
        let Some(doc) = read_json_file(path) else {
            if let Ok(mut held) = fabbind_files_cache().lock() {
                held.retain(|e| e.path != path);
            }
            return std::collections::BTreeMap::new();
        };
        let mut out = std::collections::BTreeMap::new();
        for (key, row) in doc.get("projects").and_then(Value::as_object).into_iter().flatten() {
            let names: Vec<String> = row
                .get("aliases")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect();
            if !names.is_empty() {
                out.insert(key.clone(), names);
            }
        }
        if let Some((stamp, _)) = pre {
            cached_regular_store(path, stamp, CachedFabbindValue::AuthoredAliases(out.clone()));
        }
        out
    }

    /// The registered checkout the shell probe runs from: `probe_cwd` when set, else the checkout of the
    /// git project `console.fabd_client_root` is bound to: its `fabd-client.json` names the project, and
    /// `<global>/registry.json` (plus its authored `aliases` former-names lineage) that project's checkout
    /// (a client root is never a checkout itself). UNKNOWN's why when neither names one: never guess a project
    /// from a directory's basename, and never run from the home directory.
    pub fn probe_checkout(global: &Path, probe_cwd: &str) -> Result<PathBuf, String> {
        let named = probe_cwd.trim();
        if !named.is_empty() {
            let path = PathBuf::from(named);
            return if path.is_dir() { Ok(path) } else { Err(format!("fab probe_cwd {named} is not a directory")) };
        }
        let client_root = read_client_root_cached(&global.join("settings.json"));
        if client_root.is_empty() {
            return Err("fleetd is bound to no fabd client (console.fabd_client_root is empty), so it names no project checkout".to_owned());
        }
        let reg_path = global.join("registry.json");
        let projects = read_registry_git_projects_cached(&reg_path).ok_or_else(|| {
            format!("the fleet registry did not read ({}), so no project checkout is known", reg_path.display())
        })?;
        let Some(projects) = projects else {
            return Err("the fleet registry names no project map".to_owned());
        };
        let bound = read_json_file(&Path::new(&client_root).join("fabd-client.json"))
            .and_then(|doc| doc.get("project").and_then(Value::as_str).map(|p| p.trim().to_owned()))
            .filter(|p| !p.is_empty())
            .ok_or_else(|| format!("{client_root}/fabd-client.json names no project"))?;
        let current: Vec<PathBuf> = projects
            .iter()
            .filter(|p| p.key == bound || p.name == bound)
            .map(|p| p.path.clone())
            .collect();
        let matches = if !current.is_empty() {
            current
        } else {
            let authored = read_authored_aliases_cached(&authored_registry_path(global));
            projects
                .into_iter()
                .filter(|p| {
                    p.aliases.iter().any(|a| a == &bound)
                        || authored.get(&p.key).is_some_and(|a| a.iter().any(|n| n == &bound))
                })
                .map(|p| p.path)
                .collect()
        };
        match matches.len() {
            1 if matches[0].is_dir() => Ok(matches[0].clone()),
            1 => Err(format!("project {bound}, which fleetd's fabd client root is bound to, has no checkout at {}", matches[0].display())),
            n => Err(format!("fleetd's fabd client root is bound to project {bound}, which matches {n} registered projects")),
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

    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub struct ActClose { pub by: String, pub evidence: String, pub row: String, pub at: f64 }
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub struct ActRecord {
        pub id: String, pub from: String, pub to: Vec<String>, pub room: String,
        pub dm: bool, pub head: String, pub at: f64, pub closed: BTreeMap<String, ActClose>,
    }
    #[derive(Clone, Debug, Default)]
    pub struct ActsProjection {
        pub acts: BTreeMap<String, ActRecord>, pub early: BTreeMap<String, Vec<ActClose>>,
    }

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

#[cfg(test)]
mod prod_panic_audit_tests {
    #[test]
    fn audit18_fabbind_corrupt_state_not_wiped() {
        use super::fabbind;

        let dir = std::env::temp_dir().join(format!("fleet-audit18-fabbind-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(fabbind::SEEN_FILE);
        std::fs::write(&path, "{corrupt-fabbind").unwrap();

        let (ok, msg) = fabbind::seen(&dir, 1010.0, 60.0);
        let after = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_dir_all(&dir);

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
        // The client root is a folder of its own, never the project's checkout: only the project it names leads there.
        let client = dir.join("client");
        std::fs::create_dir_all(&client).unwrap();
        std::fs::write(client.join("fabd-client.json"), json!({"project": "proj-a"}).to_string()).unwrap();

        let mut settings = serde_json::Map::new();
        settings.insert("console.fabd_client_root".into(), json!(client.display().to_string()));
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

    #[test]
    fn fabbind_probe_checkout_resolves_former_name_and_refuses_unknown_or_ambiguous() {
        let home = std::env::temp_dir().join(format!(
            "ops-fabbind-former-{}-{}",
            std::process::id(),
            fleetd_infra::time::unix_now_ns().unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&home);
        let fleet_global = home.join(".fleet/_global");
        let fab_global = home.join(".fab/_global");
        let checkout = home.join("dev/renamed-proj");
        let other = home.join("dev/other-proj");
        let client = home.join("client");
        for d in [&fleet_global, &fab_global, &checkout, &other, &client] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(
            fleet_global.join("settings.json"),
            json!({"console.fabd_client_root": client.display().to_string()}).to_string(),
        ).unwrap();
        std::fs::write(
            fleet_global.join("registry.json"),
            json!({
                "projects": {
                    "renamed-proj": {"kind": "git", "name": "renamed-proj", "path": checkout.display().to_string(), "retired": false},
                    "other-proj": {"kind": "git", "name": "other-proj", "path": other.display().to_string(), "retired": false}
                }
            }).to_string(),
        ).unwrap();
        std::fs::write(
            fab_global.join("registry-authored.json"),
            json!({
                "projects": {
                    "renamed-proj": {"aliases": ["old-name-a", "old-name-b"]}
                }
            }).to_string(),
        ).unwrap();

        // (a) Bound to a former name resolves to the renamed project's checkout via authored aliases.
        std::fs::write(client.join("fabd-client.json"), json!({"project": "old-name-b"}).to_string()).unwrap();
        assert_eq!(fabbind::probe_checkout(&fleet_global, "").expect("resolves former name"), checkout);

        // (b) Bound to a name nobody ever had still refuses as UNKNOWN (0 matches).
        std::fs::write(client.join("fabd-client.json"), json!({"project": "never-existed"}).to_string()).unwrap();
        let err = fabbind::probe_checkout(&fleet_global, "").unwrap_err();
        assert!(err.contains("matches 0 registered projects"), "unexpected err: {err}");

        // (c) Ambiguity: two projects claiming the same former name fails closed (2 matches).
        std::fs::write(
            fab_global.join("registry-authored.json"),
            json!({
                "projects": {
                    "renamed-proj": {"aliases": ["shared-old"]},
                    "other-proj": {"aliases": ["shared-old"]}
                }
            }).to_string(),
        ).unwrap();
        std::fs::write(client.join("fabd-client.json"), json!({"project": "shared-old"}).to_string()).unwrap();
        let err = fabbind::probe_checkout(&fleet_global, "").unwrap_err();
        assert!(err.contains("matches 2 registered projects"), "unexpected err: {err}");

        let _ = std::fs::remove_dir_all(&home);
    }
}
