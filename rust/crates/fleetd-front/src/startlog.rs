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

/// Beneath `<global>/.state/`: records the version + unread-settings fingerprint last emitted to stderr so a
/// service/upgrade start announces dropped/retired keys once on first start of a new version without spamming restarts.
const SETTINGS_UPGRADE_SEEN: &str = "settings-upgrade-seen.json";

#[derive(serde::Serialize, serde::Deserialize, PartialEq, Eq)]
struct SettingsUpgradeSeen {
    version: String,
    keys: Vec<fleetd_store::settings::products::UnreadEntry>,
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
    let state_dir = global.join(".state");
    let marker_path = state_dir.join(SETTINGS_UPGRADE_SEEN);
    let current = SettingsUpgradeSeen {
        version: version.to_owned(),
        keys: entries.to_vec(),
    };
    // fail-open-allow: absent, corrupt, or unreadable upgrade-seen marker falls back to emitting the notice; never fails start
    let seen = fleetd_infra::fs::read_regular(&marker_path)
        .ok()
        .and_then(|raw| fleetd_infra::json::decode::<SettingsUpgradeSeen>(&raw).ok());
    if seen.as_ref() == Some(&current) {
        return false;
    }
    let line = format!("fleetd: {notice}\n");
    // fail-open-allow: a log that does not take the line never stops the start, and never panics it as `eprintln!` would
    let _ = std::io::Write::write_all(&mut std::io::stderr(), line.as_bytes());
    {
        use std::os::unix::fs::DirBuilderExt;
        // fail-open-allow: failing to create .state never stops the start
        let _ = std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&state_dir);
    }
    if let Ok(bytes) = serde_json::to_vec(&current) {
        // fail-open-allow: failing to persist the dedupe marker never stops the start
        let _ = fleetd_infra::fs::replace_atomic(
            &marker_path,
            &bytes,
            fleetd_infra::fs::ReplaceOptions { mode: 0o600 },
        );
    }
    true
}

/// A start by hand that is ready says what the person needs on their terminal: it runs, where the console is, what to do
/// next, and the file every other line went to (`fleetd_infra::hand_start`). Any other start says nothing here.
/// `unread`: settings of theirs this release does not read (`settings::unread_entries`).
pub fn welcome(unread: &[fleetd_store::settings::products::UnreadEntry]) {
    use fleetd_infra::hand_start::{log, show};
    let Some(log) = log() else { return };
    show("Fleet is running. Leave this terminal open; Ctrl-C stops it.");
    if let Some(url) = console_url() {
        show(&format!("fleetd: console {url}"));
    }
    if !unread.is_empty() {
        show(&format!(
            "{} of your settings no longer change anything in this version: `fleet settings diff` names them",
            unread.len()
        ));
        if let Some(notice) = fleetd_store::settings::products::format_unread_notice(unread) {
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

        let entries = crate::settings::unread_entries(&global);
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
}
