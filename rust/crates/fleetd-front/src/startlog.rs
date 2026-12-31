//! The start's own record: one stderr line per startup stage (`fleetd: start: <stage>...`), each with the stage's wall and CPU seconds, the bytes the process read in it and its RSS at the stage's end, so a start that is slow on a real estate names the stage that holds it.

use std::sync::Mutex;
use std::time::Instant;

/// /proc reports CPU in USER_HZ, 100 on every Linux the fleet runs.
const USER_HZ: f64 = 100.0;
/// statm counts 4 KiB pages on every Linux the fleet runs.
const PAGE: f64 = 4096.0;

/// Beneath the state root: where a start by hand sends what it says (`welcome`).
pub const HAND_LOG: &str = "fleetd.log";

struct Mark {
    begun: Instant,
    at: Instant,
    cpu: f64,
    read: u64,
}

static MARK: Mutex<Option<Mark>> = Mutex::new(None);
/// Whether the start has said ready (`stage("ready")`): past it, what is left of the start is bounded (the call record and
/// the accept thread), so a stop signal waits for the front instead of abandoning it.
static READY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether the start has passed its ready stage.
pub fn said_ready() -> bool {
    READY.load(std::sync::atomic::Ordering::Acquire)
}

/// Test fixture (debug builds only): a start that says this holds just past its ready stage, its front not yet handed to
/// the signal wait, until that wait has looked for the front and found none (or 30 s), so a signal sent on seeing the
/// front ready lands in that window every run (tests/reload_swap.rs).
#[cfg(debug_assertions)]
pub const HOLD_AFTER_READY_ENV: &str = "FLEETD_START_HOLD_AFTER_READY";
#[cfg(debug_assertions)]
static LOOKED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The signal wait looked for the started front and found none yet (the fixture's release).
#[cfg(debug_assertions)]
pub fn looked_for_the_front() {
    LOOKED.store(true, std::sync::atomic::Ordering::Release);
}

/// The fixture's hold: see [`HOLD_AFTER_READY_ENV`].
#[cfg(debug_assertions)]
pub fn hold_after_ready() {
    if !std::env::var_os(HOLD_AFTER_READY_ENV).is_some_and(|v| !v.is_empty()) {
        return;
    }
    let until = Instant::now() + std::time::Duration::from_secs(30);
    while !LOOKED.load(std::sync::atomic::Ordering::Acquire) && Instant::now() < until {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

/// (CPU seconds, bytes read by read(2) and friends, RSS in MiB) of this process, each None when /proc does not say.
fn now() -> (Option<f64>, Option<u64>, Option<f64>) {
    // fail-open-allow: a start figure /proc cannot give prints its last value or UNKNOWN; it never stops the start
    let cpu = std::fs::read_to_string("/proc/self/stat").ok().and_then(|s| {
        let f: Vec<&str> = s.rsplit_once(')')?.1.split_whitespace().collect();
        let u = f.get(11)?.parse::<f64>().ok().filter(|v| v.is_finite() && *v >= 0.0)?;
        let sys = f.get(12)?.parse::<f64>().ok().filter(|v| v.is_finite() && *v >= 0.0)?;
        Some((u + sys) / USER_HZ)
    });
    // fail-open-allow: a start figure /proc cannot give prints its last value or UNKNOWN; it never stops the start
    let read = std::fs::read_to_string("/proc/self/io")
        .ok()
        .and_then(|s| s.lines().find_map(|l| l.strip_prefix("rchar:").and_then(|v| v.trim().parse().ok())));
    // statm, not status: each stage's reads count in a restart's read budget (tests/lifecycle.rs), and status is 1.4 kB.
    // fail-open-allow: a start figure /proc cannot give prints its last value or UNKNOWN; it never stops the start
    let rss = std::fs::read_to_string("/proc/self/statm").ok().and_then(|s| {
        let pages = s.split_whitespace().nth(1)?.parse::<f64>().ok().filter(|v| v.is_finite() && *v >= 0.0)?;
        Some(pages * PAGE / 1_048_576.0)
    });
    (cpu, read, rss)
}

/// Close the stage that ran since the last mark (or since the process began, for the first) and say it.
pub fn stage(name: &str) {
    if name == "ready" {
        READY.store(true, std::sync::atomic::Ordering::Release);
    }
    let (cpu, read, rss) = now();
    let mut mark = MARK.lock().unwrap_or_else(|p| p.into_inner());
    let t = Instant::now();
    let last = mark.get_or_insert(Mark { begun: t, at: t, cpu: 0.0, read: 0 });
    let (cpu, read) = (cpu.unwrap_or(last.cpu), read.unwrap_or(last.read));
    // One write for the whole line: `eprintln!` writes each piece on its own, and on a handover two fronts share this
    // log, so a piece of the other front's line could land inside this one.
    let line = format!(
        "fleetd: start: {name}: {:.2} s wall, {:.2} s cpu, {:.1} MiB read, rss {} (at {:.2} s)\n",
        t.saturating_duration_since(last.at).as_secs_f64(),
        (cpu - last.cpu).max(0.0),
        read.saturating_sub(last.read) as f64 / 1_048_576.0,
        rss.map_or("UNKNOWN".to_owned(), |r| format!("{r:.0} MiB")),
        t.saturating_duration_since(last.begun).as_secs_f64(),
    );
    // fail-open-allow: a log that does not take the line never stops the start, and never panics it as `eprintln!` would
    let _ = std::io::Write::write_all(&mut std::io::stderr(), line.as_bytes());
    last.at = t;
    last.cpu = cpu;
    last.read = read;
}

/// The console's address, once it answers there: one line on standard error, in words the install guide and the release
/// walks read, and held for [`welcome`].
pub fn console(url: &str) {
    eprintln!("fleetd: console {url}");
    let _ = CONSOLE.set(url.to_owned());
}

static CONSOLE: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// The console's address, once [`console`] said it.
pub fn console_url() -> Option<&'static str> {
    CONSOLE.get().map(String::as_str)
}

static OWN_HOME: std::sync::OnceLock<fleetd_line::OwnHome> = std::sync::OnceLock::new();

/// The home this front was started for, as its environment names it: the shared room of a project's box (contrib/box/fleet-box).
/// Only the serving front reads it, once, as it starts ([`crate::run_estate`]); no other program of this binary does, for an
/// agent can start those with an environment of its own.
pub(crate) fn read_own_home() {
    let _ = OWN_HOME.set(fleetd_line::OwnHome::new(&std::env::var("BOX_ROOM_URL").unwrap_or_default()));
}

/// None in a process that is no serving front.
pub(crate) fn own_home() -> fleetd_line::OwnHome {
    OWN_HOME.get().cloned().unwrap_or_default()
}

static AWAY: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// The console's address on the owner's other devices, once it answers there.
pub fn console_away(url: &str) {
    let _ = AWAY.set(url.to_owned());
}

/// Where the owner opens the console: the address his other devices have, else that of this computer.
pub fn owner_url() -> Option<&'static str> {
    AWAY.get().map(String::as_str).or_else(console_url)
}

/// Beneath `<global>/.state/`: records the version + unread-settings fingerprint last emitted to stderr so a
/// service/upgrade start announces dropped/retired keys once on first start of a new version without spamming restarts
/// or re-reading catalogs/registries on every unchanged restart.
const SETTINGS_UPGRADE_SEEN: &str = "settings-upgrade-seen.json";

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
struct FileStamp {
    path: String,
    exists: bool,
    len: u64,
    mtime_sec: i64,
    mtime_nsec: u32,
}

#[derive(serde::Serialize, serde::Deserialize, PartialEq, Eq)]
struct SettingsUpgradeSeen {
    version: String,
    keys: Vec<fleetd_store::settings::products::UnreadEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    stamps: Vec<FileStamp>,
}

fn file_stamp(path: &std::path::Path) -> FileStamp {
    use std::os::unix::fs::MetadataExt;
    match std::fs::metadata(path) {
        Ok(m) => FileStamp {
            path: path.to_string_lossy().into_owned(),
            exists: true,
            len: m.len(),
            mtime_sec: m.mtime(),
            mtime_nsec: m.mtime_nsec() as u32,
        },
        Err(_) => FileStamp {
            path: path.to_string_lossy().into_owned(),
            exists: false,
            len: 0,
            mtime_sec: 0,
            mtime_nsec: 0,
        },
    }
}

fn startup_settings_stamps(global: &std::path::Path, fab_home: &std::path::Path) -> Vec<FileStamp> {
    let fab_global = fab_home.join("_global");
    vec![
        file_stamp(&global.join(crate::settings::SETTINGS_FILE)),
        file_stamp(&fab_global.join(crate::settings::SETTINGS_FILE)),
        file_stamp(&global.join("registry.json")),
        file_stamp(&fab_global.join("registry.json")),
    ]
}

fn write_upgrade_seen_marker(global: &std::path::Path, marker: &SettingsUpgradeSeen) {
    let state_dir = global.join(".state");
    let marker_path = state_dir.join(SETTINGS_UPGRADE_SEEN);
    {
        use std::os::unix::fs::DirBuilderExt;
        // fail-open-allow: failing to create .state never stops the start
        let _ = std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&state_dir);
    }
    if let Ok(bytes) = serde_json::to_vec(marker) {
        // fail-open-allow: failing to persist the dedupe marker never stops the start
        let _ = fleetd_infra::fs::replace_atomic(
            &marker_path,
            &bytes,
            fleetd_infra::fs::ReplaceOptions { mode: 0o600 },
        );
    }
}

/// Stable version identifier for the running binary/release: `<package_version>:<commit|dir>` from the running
/// release's `artifact-manifest.json` (or release dir name) when available, else `CARGO_PKG_VERSION`.
pub fn running_version_id() -> String {
    let fallback = env!("CARGO_PKG_VERSION").to_owned();
    let Some(root) = fleetd_store::settings::products::running_release_root() else {
        return fallback;
    };
    // fail-open-allow: a release without an artifact-manifest.json falls back to its dir name or CARGO_PKG_VERSION
    let manifest = fleetd_infra::fs::read_regular(&root.join("artifact-manifest.json"))
        .ok()
        .and_then(|raw| fleetd_infra::json::decode::<serde_json::Value>(&raw).ok());
    let pkg = manifest
        .as_ref()
        .and_then(|m| m.get("package_version")?.as_str())
        .filter(|s| !s.is_empty());
    let rev = manifest
        .as_ref()
        .and_then(|m| m.get("commit")?.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| root.file_name().and_then(|n| n.to_str()).map(str::to_owned));
    match (pkg, rev) {
        (Some(p), Some(r)) => format!("{p}:{r}"),
        (Some(p), None) => p.to_owned(),
        (None, Some(r)) => format!("{fallback}:{r}"),
        (None, None) => fallback,
    }
}

/// Startup entrypoint for unread-settings announcement and hand-start welcome.
pub fn announce_startup_unread_settings(global: &std::path::Path, state_root: &std::path::Path) {
    if fleetd_infra::hand_start::log().is_some() {
        let unread = crate::settings::unread_entries_at(global, state_root);
        let all = unread.all();
        announce_unread_settings(global, &all);
        welcome_products(&unread.fleet, &unread.fab);
        return;
    }
    let fab_home = fleetd_store::registry_bindings::resolve_fab_home(state_root, global);
    let version = running_version_id();
    let stamps = startup_settings_stamps(global, &fab_home);
    let marker_path = global.join(".state").join(SETTINGS_UPGRADE_SEEN);
    // fail-open-allow: absent, corrupt, or unreadable upgrade-seen marker falls back to scanning; never fails start
    let seen = fleetd_infra::fs::read_regular(&marker_path)
        .ok()
        .and_then(|raw| fleetd_infra::json::decode::<SettingsUpgradeSeen>(&raw).ok());
    if let Some(prev) = &seen {
        if prev.version == version && prev.stamps == stamps {
            return;
        }
    }
    let unread = crate::settings::unread_entries_with_fab(global, &fab_home);
    let all = unread.all();
    let already_announced = seen
        .as_ref()
        .is_some_and(|prev| prev.version == version && prev.keys == all);
    if !already_announced {
        if let Some(notice) = fleetd_store::settings::products::format_unread_notice(&all) {
            let line = format!("fleetd: {notice}\n");
            // fail-open-allow: a log that does not take the line never stops the start, and never panics it as `eprintln!` would
            let _ = std::io::Write::write_all(&mut std::io::stderr(), line.as_bytes());
        }
    }
    write_upgrade_seen_marker(
        global,
        &SettingsUpgradeSeen {
            version,
            keys: all,
            stamps,
        },
    );
}

/// On first start of a version (or when the set of unread keys/values changes), emit one clear line to stderr
/// naming every dropped/retired set key with its old and new value, and persist the marker in `<global>/.state/`.
/// Works for BOTH service/upgrade starts (`hand_start::log().is_none()`) and hand-starts (where stderr is `fleetd.log`).
/// Never fails startup and never mutates `settings.json`.
pub fn announce_unread_settings(
    global: &std::path::Path,
    entries: &[fleetd_store::settings::products::UnreadEntry],
) -> bool {
    announce_unread_settings_for_version(global, &running_version_id(), entries)
}

/// Version-parameterized core of [`announce_unread_settings`].
pub fn announce_unread_settings_for_version(
    global: &std::path::Path,
    version: &str,
    entries: &[fleetd_store::settings::products::UnreadEntry],
) -> bool {
    let Some(notice) = fleetd_store::settings::products::format_unread_notice(entries) else {
        return false;
    };
    let marker_path = global.join(".state").join(SETTINGS_UPGRADE_SEEN);
    let current = SettingsUpgradeSeen {
        version: version.to_owned(),
        keys: entries.to_vec(),
        stamps: Vec::new(),
    };
    // fail-open-allow: absent, corrupt, or unreadable upgrade-seen marker falls back to emitting the notice; never fails start
    let seen = fleetd_infra::fs::read_regular(&marker_path)
        .ok()
        .and_then(|raw| fleetd_infra::json::decode::<SettingsUpgradeSeen>(&raw).ok());
    if seen.as_ref().is_some_and(|s| s.version == current.version && s.keys == current.keys) {
        return false;
    }
    let line = format!("fleetd: {notice}\n");
    // fail-open-allow: a log that does not take the line never stops the start, and never panics it as `eprintln!` would
    let _ = std::io::Write::write_all(&mut std::io::stderr(), line.as_bytes());
    write_upgrade_seen_marker(global, &current);
    true
}

/// A start by hand that is ready says what the person needs on their terminal: it runs, where the console is, what to do
/// next, and the file every other line went to (`fleetd_infra::hand_start`). Any other start says nothing here.
/// `unread`: settings of theirs this release does not read (`settings::unread_entries`).
pub fn welcome(unread: &[fleetd_store::settings::products::UnreadEntry]) {
    welcome_products(unread, &[]);
}

/// As [`welcome`], keeping Fleet and Fab unread counts separate so the diff hint names whichever product(s) hold them.
pub fn welcome_products(
    fleet: &[fleetd_store::settings::products::UnreadEntry],
    fab: &[fleetd_store::settings::products::UnreadEntry],
) {
    use fleetd_infra::hand_start::{log, show};
    let Some(log) = log() else { return };
    show("Fleet is running. Leave this terminal open; Ctrl-C stops it.");
    if let Some(url) = console_url() {
        show(&format!("fleetd: console {url}"));
    }
    let total = fleet.len() + fab.len();
    if total > 0 {
        let diff_hint = match (!fleet.is_empty(), !fab.is_empty()) {
            (true, true) => "`fleet settings diff` and `fab settings diff` name them",
            (false, true) => "`fab settings diff` names them",
            _ => "`fleet settings diff` names them",
        };
        show(&format!(
            "{total} of your settings no longer change anything in this version: {diff_hint}"
        ));
        let mut all = Vec::with_capacity(total);
        all.extend_from_slice(fleet);
        all.extend_from_slice(fab);
        if let Some(notice) = fleetd_store::settings::products::format_unread_notice(&all) {
            show(&notice);
        }
    }
    show("Next, in a second terminal: fleet chat post --room lobby 'hello'");
    show(&format!("Everything else it says is in {}", log.display()));
}

/// The first mark: the start's clock begins here (the process's own CPU and reads before it count in the first stage).
pub fn begin() {
    let t = Instant::now();
    *MARK.lock().unwrap_or_else(|p| p.into_inner()) = Some(Mark { begun: t, at: t, cpu: 0.0, read: 0 });
}

#[cfg(test)]
mod hardening_tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn hardening_stage_does_not_panic_when_mark_is_newer_than_call() {
        let future = Instant::now() + Duration::from_secs(60);
        {
            let mut mark = MARK.lock().unwrap_or_else(|p| p.into_inner());
            *mark = Some(Mark { begun: future, at: future, cpu: 0.0, read: 0 });
        }
        stage("hardening-clock-race");
        begin();
    }

    #[test]
    fn announce_unread_settings_dedupes_per_version_and_re_emits_on_upgrade_or_change() {
        use fleetd_store::settings::products::UnreadEntry;
        let dir = std::env::temp_dir().join(format!("fleet-startlog-unread-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let entry_a = UnreadEntry {
            key: "old.key".into(),
            project: None,
            had: "42".into(),
            now: "removed / default stands".into(),
        };
        let entry_b = UnreadEntry {
            key: "old.key".into(),
            project: None,
            had: "99".into(),
            now: "removed / default stands".into(),
        };

        assert!(!announce_unread_settings_for_version(&dir, "0.1.9", &[]));
        assert!(!dir.join(".state").join(SETTINGS_UPGRADE_SEEN).exists());

        assert!(announce_unread_settings_for_version(&dir, "0.1.9", std::slice::from_ref(&entry_a)));
        assert!(!announce_unread_settings_for_version(&dir, "0.1.9", std::slice::from_ref(&entry_a)));
        assert!(announce_unread_settings_for_version(&dir, "0.1.10", std::slice::from_ref(&entry_a)));
        assert!(!announce_unread_settings_for_version(&dir, "0.1.10", std::slice::from_ref(&entry_a)));
        assert!(announce_unread_settings_for_version(&dir, "0.1.10", std::slice::from_ref(&entry_b)));

        // Corrupt marker fails open to emitting without failing startup.
        std::fs::write(dir.join(".state").join(SETTINGS_UPGRADE_SEEN), "{bad json").unwrap();
        assert!(announce_unread_settings_for_version(&dir, "0.1.10", std::slice::from_ref(&entry_b)));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn announce_unread_settings_ignores_credhome_siblings_with_registry() {
        let root = std::env::temp_dir().join(format!("fleet-startlog-reg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let global = root.join("_global");
        let alpha = root.join("alpha");
        let credhome = root.join("fleet-claude-home");
        for d in [&global, &alpha, &credhome] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(
            global.join("registry.json"),
            serde_json::json!({
                "version": 1,
                "projects": { "alpha": { "name": "alpha", "path": "/work/alpha" } }
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(alpha.join("settings.json"), serde_json::json!({"foo.old": 7}).to_string()).unwrap();
        std::fs::write(
            credhome.join("settings.json"),
            serde_json::json!({
                "statusLine": {"type": "command"},
                "theme": "dark",
                "skipAutoPermissionPrompt": true
            })
            .to_string(),
        )
        .unwrap();

        let entries = crate::settings::unread_entries_with_fab(&global, &root.join(".fab")).all();
        assert_eq!(entries.len(), 1, "credhome keys must never be included: {entries:?}");
        assert_eq!(entries[0].key, "foo.old");
        assert_eq!(entries[0].project.as_deref(), Some("alpha"));
        assert!(announce_unread_settings_for_version(&global, "0.1.12", &entries));
        let seen_raw = std::fs::read_to_string(global.join(".state").join(SETTINGS_UPGRADE_SEEN)).unwrap();
        assert!(seen_raw.contains("foo.old"), "{seen_raw}");
        for noise in ["fleet-claude-home", "statusLine", "theme", "skipAutoPermissionPrompt"] {
            assert!(!seen_raw.contains(noise), "marker must not contain {noise}: {seen_raw}");
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn fab_unread_entries_and_edge_cases() {
        let root = std::env::temp_dir().join(format!("fleet-startlog-fab-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (fleet_home, fab_home) = (root.join(".fleet"), root.join(".fab"));
        let (global, fab_global) = (fleet_home.join("_global"), fab_home.join("_global"));
        std::fs::create_dir_all(&global).unwrap();
        std::fs::write(global.join("settings.json"), serde_json::json!({"seats.pane_host": "tmux"}).to_string()).unwrap();

        // Absent fab dir, empty {}, corrupt JSON, and same-dir alias (FAB_HOME == FLEET_HOME) are silent.
        assert!(crate::settings::unread_entries_with_fab(&global, &fab_home).all().is_empty());
        assert!(!announce_unread_settings_for_version(&global, "0.1.13", &[]));
        std::fs::create_dir_all(&fab_global).unwrap();
        for body in ["{}", "{not json"] {
            std::fs::write(fab_global.join("settings.json"), body).unwrap();
            assert!(crate::settings::unread_entries_with_fab(&global, &fab_home).all().is_empty());
        }
        assert!(crate::settings::unread_entries_with_fab(&global, &fleet_home).all().is_empty());

        // Registered project + host retired key; live fab key, cross-read fleet key, and unregistered sibling ignored.
        for d in [fab_home.join("alpha"), fab_home.join("unregistered")] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(
            global.join("registry.json"),
            serde_json::json!({"version": 1, "projects": {"alpha": {"name": "alpha", "path": "/work/alpha"}}}).to_string(),
        ).unwrap();
        std::fs::write(
            fab_global.join("settings.json"),
            serde_json::json!({"work.spare_rooms": 4, "storage.work_mount_uuid": "live-uuid", "settings.temporary_hours": 12}).to_string(),
        ).unwrap();
        std::fs::write(fab_home.join("alpha/settings.json"), serde_json::json!({"work.old_lane_h": 5}).to_string()).unwrap();
        std::fs::write(fab_home.join("unregistered/settings.json"), serde_json::json!({"noise.key": true}).to_string()).unwrap();

        let unread = crate::settings::unread_entries_with_fab(&global, &fab_home);
        assert!(unread.fleet.is_empty(), "{:?}", unread.fleet);
        assert_eq!(unread.fab.len(), 2, "{:?}", unread.fab);
        assert_eq!((unread.fab[0].key.as_str(), unread.fab[0].project.as_deref(), unread.fab[0].had.as_str()), ("work.spare_rooms", None, "4"));
        assert!(unread.fab[0].now.contains("inlined at 12"), "{}", unread.fab[0].now);
        assert_eq!((unread.fab[1].key.as_str(), unread.fab[1].project.as_deref(), unread.fab[1].had.as_str()), ("work.old_lane_h", Some("alpha"), "5"));

        let all = unread.all();
        assert!(announce_unread_settings_for_version(&global, "0.1.12", &all));
        assert!(!announce_unread_settings_for_version(&global, "0.1.12", &all));
        assert!(announce_unread_settings_for_version(&global, "0.1.13", &all));
        assert!(!announce_unread_settings_for_version(&global, "0.1.13", &all));
        let _ = std::fs::remove_dir_all(&root);
    }
}
