use super::*;
use serde_json::json;
use std::fs;
use std::sync::atomic::{AtomicU64, Ordering};

// A door note's display width, not a policy or access decision.
const WIDTH: &str = "door.line_bytes";

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "hooks-settings-cache-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed),
        ));
        fs::create_dir(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn timed_display_width_expires_in_the_cache_without_a_write() {
    for (until, at) in [(json!(100.25), 100.25), (json!("1970-01-01T00:01:40Z"), 100.0)] {
        let dir = Scratch::new();
        let path = dir.0.join("settings.json");
        let doc = json!({
            (WIDTH): 300,
            "_settings_until": {
                (WIDTH): {"value": 300, "until": until, "prior": 200, "prior_present": true}
            }
        });
        fs::write(&path, doc.to_string()).unwrap();
        let before = at - 0.5;
        let seed = load_effective_settings_values_at(&dir.0, None, before);
        assert_eq!(seed.get(WIDTH), Some(&json!(300)));
        let cache = LiveSettings::new(dir.0.clone(), None, seed.clone());
        let stamp = file_stamp(&path);

        let active = cache.current_with_clock(|| before);
        assert_eq!(active.get(WIDTH), Some(&json!(300)));
        assert!(Arc::ptr_eq(&active, &cache.current_with_clock(|| at - 0.25)));

        let lapsed = cache.current_with_clock(|| at);
        assert_eq!(lapsed.get(WIDTH), Some(&json!(200)));
        assert!(!Arc::ptr_eq(&active, &lapsed));
        assert!(Arc::ptr_eq(&lapsed, &cache.current_with_clock(|| at + 0.5)));
        assert_eq!(file_stamp(&path), stamp);

        // A map resolved before expiration cannot seed a disk-backed cache at/after it.
        let cold = LiveSettings::new(dir.0.clone(), None, seed);
        assert_eq!(cold.current_with_clock(|| at).get(WIDTH), Some(&json!(200)));
    }
}

/// Every timed shape the cold reader (fleetd-store `settings::products::Product`) resolves must also schedule the warm cache's
/// refill: a sidecar dose (numeric and ISO deadline, prior restored or removed), and the legacy inline wrapper
/// `{"value": V, "until"|"until_epoch": T}` that the settings engine's inline timed wrappers still honor. Swept across every
/// deadline with no file write, the cache answers what a cold read at the same instant answers.
#[test]
fn the_cache_answers_the_cold_reader_at_every_deadline_of_every_timed_shape() {
    const LINES: &str = "beacon_doorbell.debounce_s";
    let docs = [
        json!({(WIDTH): {"value": 300, "until": 100.0}}),
        json!({(WIDTH): {"value": 300, "until_epoch": 100.0, "until": "1970-01-01T00:03:20Z"}}),
        json!({
            (WIDTH): 300,
            (LINES): 77,
            "_settings_until": {
                (WIDTH): {"value": 300, "until": "1970-01-01T00:01:40Z", "prior": 200, "prior_present": true},
                (LINES): {"value": 77, "until": 50.0, "prior": null, "prior_present": false}
            }
        }),
        json!({
            (LINES): {"value": 77, "until": 50.0},
            (WIDTH): 300,
            "_settings_until": {(WIDTH): {"value": 300, "until": 100.0, "was": 200}}
        }),
    ];
    for doc in docs {
        let dir = Scratch::new();
        fs::write(dir.0.join("settings.json"), doc.to_string()).unwrap();
        let cache = LiveSettings::new(dir.0.clone(), None, BTreeMap::new());
        assert_eq!(cache.current_with_clock(|| 10.0).get(WIDTH), Some(&json!(300)), "{doc}: the dose is live first");
        for t in [10.0, 49.5, 50.0, 60.0, 99.5, 100.0, 150.0, 200.0, 250.0] {
            let cold = load_effective_settings_values_at(&dir.0, None, t);
            for key in [WIDTH, LINES] {
                assert_eq!(cache.current_with_clock(|| t).get(key), cold.get(key), "{doc}: {key} at {t}");
            }
        }
    }
}

#[test]
fn absent_settings_keep_the_injected_map_until_a_file_appears() {
    let dir = Scratch::new();
    let cache = LiveSettings::new(dir.0.clone(), None, BTreeMap::from([(WIDTH.into(), json!(300))]));
    let injected = cache.current_with_clock(|| 10.0);
    assert_eq!(injected.get(WIDTH), Some(&json!(300)));
    assert!(Arc::ptr_eq(&injected, &cache.current_with_clock(|| 11.0)));

    fs::write(dir.0.join("settings.json"), json!({(WIDTH): 200}).to_string()).unwrap();
    assert_eq!(cache.current_with_clock(|| 12.0).get(WIDTH), Some(&json!(200)));
}

#[test]
fn a_file_replaced_during_reload_is_not_cached_under_either_stamp() {
    let dir = Scratch::new();
    let path = dir.0.join("settings.json");
    let replacement = dir.0.join("next.json");
    fs::write(&path, json!({(WIDTH): 300}).to_string()).unwrap();
    fs::write(&replacement, json!({(WIDTH): 200}).to_string()).unwrap();
    let cache = LiveSettings::new(dir.0.clone(), None, BTreeMap::new());

    let racing = cache.current_with_clock(|| {
        fs::rename(&replacement, &path).unwrap();
        10.0
    });
    assert!(cache.state.lock().unwrap().stamp.is_none());
    let stable = cache.current_with_clock(|| 11.0);
    assert!(!Arc::ptr_eq(&racing, &stable));
    assert_eq!(stable.get(WIDTH), Some(&json!(200)));
    assert!(Arc::ptr_eq(&stable, &cache.current_with_clock(|| 12.0)));
}
