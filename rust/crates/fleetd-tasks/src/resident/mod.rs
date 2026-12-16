//! Duty 8's resident jobs: the bodies duty 5's clock runs for this duty (ledger/duty5.jsonl rows whose `producer_duty` is
//! 8), each a port of the gen3 bones module it names, mounted by the front's composition on the readers and writers it
//! binds (fleetd-front `duties_at`). A reader gen5 has not built is bound as unread, naming the duty that owes it; a job
//! over an unread input says UNKNOWN and acts on nothing, as gen3 does when its input is unbound.
//!
//!   laneend   `timer:kernel:tick:lane-end`, `timer:kernel:sub:lane-end-open-row`, remedy `lane-end-wake`
//!             (gen3 fleetd/bones/laneend.py `mount`), `fleet q lane-end`.
//!   helperpool `timer:kernel:tick:helper-pool`, subs `helper-pool-claim|results|done|ttl`, remedy `helper-pool-release`
//!             (gen3 fleetd/bones/helperpool.py), `fleet q helper-pool`.
//!   lanefill  `timer:kernel:tick:lane-fill`, `timer:kernel:sub:lane-fill-nudge` (gen3 fleetd/bones/lanefill.py),
//!             `fleet q lane-fill`.
//!   laneslots `timer:kernel:tick:lane-slots`, `timer:kernel:sub:lane-slot-empty` (gen3 fleetd/bones/laneslots.py),
//!             `fleet q lane-slots`.
//!   placebook `timer:kernel:tail:places` (gen3 fleetd/bones/places.py's FileTail on the door's ledger).
//!   follows    `timer:kernel:tail:follow` (gen3 fleetd/bones/follows.py's FileTail on the task ledger).
//!   goalround `timer:pass:follow-round` (gen3 fleetd/follow.py Follow.fire's round leg), each due goal round.
//!   idleseat  `timer:kernel:tick:idle-seat`, `timer:kernel:sub:idle-seat-wake`, remedy `idle-seat-wake` (gen3
//!             fleetd/bones/idleseat.py and idleseatread.py), `fleet q idle-seat`.

use serde_json::{Map, Value};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub mod asks;
pub mod follows;
pub mod goalround;
pub mod helperpool;
pub mod idleassigned;
pub mod idleseat;
pub mod lanecap;
pub mod laneend;
pub mod lanefill;
pub mod laneslots;
pub mod lanespawn;
pub mod placebook;
pub mod pushretry;
pub mod stalled_lanes;

/// One keyed DM to a seat (seat, text, key): duty 9's machine post, as the front binds it.
pub type Tell = fleetd_bones::bnw::Tell;
/// One push attempt's shape (gen3 `notifier.push`, ownerqueue.py): the door's `PushFn` (owner/mod.rs:38) under a
/// resident-pass name — the retry pass pushes each owed card through the front's bound notify door.
pub type PushRetry = Box<dyn Fn(&str, &str, &str, &str, Option<&str>) -> bool + Send + Sync>;
/// The task rows gen3's `queue_pull.read_tasks` answers (duty 8's union view); Err is UNKNOWN, naming why.
pub type Rows = fleetd_bones::bnw::Rows;

/// An unsolicited work nag needs a measured, available recipient. Do not use the handoff door's
/// fail-open rule here: a missing or unrecognized verdict is not evidence that a seat can take work.
pub fn may_nag(verdict: Option<&Result<String, String>>) -> bool {
    use fleetd_seats::state::{LISTENING, WORKING};

    matches!(verdict, Some(Ok(state)) if !crate::handoff::UNTAKEN_STATES.contains(&state.as_str())
        && matches!(state.as_str(), WORKING | LISTENING))
}

/// Epoch seconds.
pub fn secs(at: SystemTime) -> f64 {
    fleetd_bones::kernel::secs(at)
}

type SettingsStamp = (u64, u64, u64, i64, i64, i64, i64);
type ValuesEntry = (PathBuf, SettingsStamp, Arc<Map<String, Value>>);

fn values_cache() -> &'static Mutex<Vec<ValuesEntry>> {
    static CACHE: OnceLock<Mutex<Vec<ValuesEntry>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(Vec::new()))
}

/// The state root's flat settings (`<root>/settings.json`, the file `crate::settings` reads), read live with a
/// racy-clean stat cache (16 roots max, skipping re-reads when `(dev, ino, len, mtime, ctime)` is unchanged and at
/// least 2 s old, mirroring `fleetd_planner::settings::Settings::load`). An absent file, or a whole file that does not
/// read (unreadable, not JSON, not an object), is every default; a bad value is the knob reader's to refuse.
pub fn values_arc(root: &Path) -> Arc<Map<String, Value>> {
    use std::os::unix::fs::MetadataExt;
    let path = root.join("settings.json");
    let stat = match std::fs::symlink_metadata(&path) {
        Ok(m) if m.is_file() => {
            let stamp: SettingsStamp = (m.dev(), m.ino(), m.len(), m.mtime(), m.mtime_nsec(), m.ctime(), m.ctime_nsec());
            let now = fleetd_infra::time::UtcTimestamp::now().map_or(0.0, fleetd_infra::time::UtcTimestamp::as_unix_f64);
            let changed = (m.mtime() as f64 + m.mtime_nsec() as f64 * 1e-9).max(m.ctime() as f64 + m.ctime_nsec() as f64 * 1e-9);
            Some((stamp, now - changed >= 2.0))
        }
        Ok(_) => return Arc::new(Map::new()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Arc::new(Map::new()),
        Err(_) => return Arc::new(Map::new()),
    };
    if let Some((stamp, true)) = stat {
        let mut held = values_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = held.iter().position(|(p, s, _)| p == &path && *s == stamp) {
            let doc = Arc::clone(&held[pos].2);
            if pos + 1 < held.len() {
                let hit = held.remove(pos);
                held.push(hit);
            }
            return doc;
        }
    }
    match fleetd_infra::fs::read_regular(&path).map(|b| fleetd_infra::json::decode::<Value>(&b)) {
        Ok(Ok(Value::Object(map))) => {
            let doc = Arc::new(map);
            if let Some((stamp, true)) = stat {
                let mut held = values_cache().lock().unwrap_or_else(|e| e.into_inner());
                held.retain(|(p, _, _)| p != &path);
                while held.len() >= 16 {
                    held.remove(0);
                }
                held.push((path, stamp, Arc::clone(&doc)));
            }
            doc
        }
        _ => Arc::new(Map::new()),
    }
}

/// The state root's flat settings (`<root>/settings.json`, the file `crate::settings` reads), read at each pass as gen3
/// reads its settings live. An absent file, or a whole file that does not read (unreadable, not JSON, not an object), is
/// every default, as gen3 reads it and as duty 5's `fleetd_bones::settings::Settings::load` does; a bad value is the
/// knob reader's to refuse.
pub fn values(root: &Path) -> Map<String, Value> {
    (*values_arc(root)).clone()
}

/// gen3 `Kernel.page` with no obligation: `say` as one sealed ask (fleetd/chatread/tags.py `ask`) of `of`, keyed `id`,
/// naming what it `wants`; the caller posts it through the keyed `Tell` under the same key.
pub(crate) fn page(of: &str, wants: &str, say: &str, id: &str) -> String {
    fleetd_chat::tags::render("ask", &[("id", id.to_owned()), ("of", of.to_owned()), ("wants", wants.to_owned())], Some(say))
}

/// A string field of a JSON object, when it is a non-empty string.
pub(crate) fn text<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str).filter(|s| !s.is_empty())
}

/// Upper bound on safe epoch seconds (9999-12-31T23:59:59Z): fits `SystemTime` and `UtcTimestamp`.
const MAX_EPOCH_SECS: f64 = 253_402_300_799.0;
/// Upper bound on safe relative durations (100 years): safe to add to `Instant::now()` and `SystemTime::now()`.
const MAX_DURATION_SECS: f64 = 3_153_600_000.0;

/// Convert a possibly non-finite or out-of-range duration in seconds into a bounded `Duration` without panicking.
pub(crate) fn safe_duration(secs: f64) -> Duration {
    if secs.is_nan() || secs <= 0.0 {
        return Duration::ZERO;
    }
    Duration::try_from_secs_f64(secs.min(MAX_DURATION_SECS)).unwrap_or(Duration::ZERO)
}

/// Convert a possibly non-finite or out-of-range Unix epoch in seconds into a bounded `SystemTime` without panicking.
pub(crate) fn safe_system_time(epoch: f64) -> SystemTime {
    if epoch.is_nan() || epoch <= 0.0 {
        return UNIX_EPOCH;
    }
    Duration::try_from_secs_f64(epoch.min(MAX_EPOCH_SECS))
        .ok()
        .and_then(|d| UNIX_EPOCH.checked_add(d))
        .unwrap_or(UNIX_EPOCH)
}

/// Up to the first 12 Unicode scalar values of `s`, never slicing mid-codepoint or past `s.len()`.
pub(crate) fn short12(s: &str) -> &str {
    s.char_indices().nth(12).map_or(s, |(i, _)| &s[..i])
}

#[cfg(test)]
mod hardening_tests {
    use super::*;

    #[test]
    fn safe_duration_and_system_time_bound_non_finite_and_overflow_inputs() {
        assert_eq!(safe_duration(f64::NAN), Duration::ZERO);
        assert_eq!(safe_duration(f64::NEG_INFINITY), Duration::ZERO);
        assert_eq!(safe_duration(-1.0), Duration::ZERO);
        assert_eq!(safe_duration(42.5), Duration::new(42, 500_000_000));
        assert_eq!(safe_duration(f64::INFINITY), Duration::from_secs(MAX_DURATION_SECS as u64));
        assert_eq!(safe_duration(1e30), Duration::from_secs(MAX_DURATION_SECS as u64));

        assert_eq!(safe_system_time(f64::NAN), UNIX_EPOCH);
        assert_eq!(safe_system_time(f64::NEG_INFINITY), UNIX_EPOCH);
        assert_eq!(safe_system_time(-10.0), UNIX_EPOCH);
        assert_eq!(safe_system_time(1_700_000_000.0), UNIX_EPOCH + Duration::from_secs(1_700_000_000));
        let cap = UNIX_EPOCH + Duration::from_secs(MAX_EPOCH_SECS as u64);
        assert_eq!(safe_system_time(f64::INFINITY), cap);
        assert_eq!(safe_system_time(1e19), cap);
        assert_eq!(safe_system_time(1e30), cap);
    }

    #[test]
    fn short12_handles_short_and_multibyte_utf8_strings() {
        assert_eq!(short12(""), "");
        assert_eq!(short12("abc"), "abc");
        assert_eq!(short12("abcdef012345"), "abcdef012345");
        assert_eq!(short12("abcdef0123456789"), "abcdef012345");
        assert_eq!(short12("aaaaaaaééééé1234"), "aaaaaaaééééé");
        assert_eq!(short12("ééééééééééééé"), "éééééééééééé");
    }
}
