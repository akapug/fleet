
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub mod after;
pub mod asks;
pub(crate) mod blockend;
pub mod follows;
pub mod goalround;
pub mod idleassigned;
pub mod idleseat;
pub mod lanecap;
pub mod laneend;
pub mod lanefill;
pub mod lanespawn;
pub mod liveseen;
pub mod lookrun;
pub mod offer;
pub mod offasks;
pub mod placebook;
pub mod pushretry;
pub mod notwhole;
pub mod ownerwait;
pub mod planparts;
pub mod planstand;
pub mod rowclock;
pub mod saiddone;
pub mod standdownwatch;

/// One keyed DM to a seat (seat, text, key): duty 9's machine post, as the front binds it.
pub type Tell = fleetd_bones::bnw::Tell;
pub type Lead = Arc<dyn Fn(&str) -> Result<Option<String>, String> + Send + Sync>;
pub type PushRetry = Box<dyn Fn(&str, &str, &str, &str, Option<&str>) -> bool + Send + Sync>;
pub type Rows = fleetd_bones::bnw::Rows;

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
/// least 2 s old, mirroring `fleetd_planner::settings::Settings::load`). A list kept as `{add, drop}` and a keyed list are
/// merged over the shipped words, once per read of the file, as `fleet settings get` answers them. An absent file, or a whole file that does not
/// read (unreadable, not JSON, not an object), is every default; a bad value is the knob reader's to refuse.
pub fn values_arc(root: &Path) -> Arc<Map<String, Value>> {
    use std::os::unix::fs::MetadataExt;
    let path = root.join("settings.json");
    let stat = match std::fs::symlink_metadata(&path) {
        Ok(m) if m.is_file() => {
            let stamp: SettingsStamp = (m.dev(), m.ino(), m.len(), m.mtime(), m.mtime_nsec(), m.ctime(), m.ctime_nsec());
            let now = fleetd_infra::time::unix_now_ns().map_or(0.0, |ns| ns as f64 * 1e-9);
            let changed = (m.mtime() as f64 + m.mtime_nsec() as f64 * 1e-9).max(m.ctime() as f64 + m.ctime_nsec() as f64 * 1e-9);
            Some((stamp, now - changed >= fleetd_infra::filecache::RACY_S))
        }
        Ok(_) => return Arc::new(Map::new()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Arc::new(Map::new()),
        Err(_) => return Arc::new(Map::new()),
    };
    if let Some((stamp, true)) = stat {
        let mut held = values_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = held.iter().position(|(p, s, _)| p == &path && *s == stamp) {
            let doc = Arc::clone(&held[pos].2);
            fleetd_infra::filecache::touch(&mut held, pos);
            return doc;
        }
    }
    match fleetd_infra::fs::read_regular(&path).map(|b| fleetd_infra::json::decode::<Value>(&b)) {
        Ok(Ok(Value::Object(mut map))) => {
            // `[]` switches the brief gate off (`brief::tier_brief_words`); the keyed merge would answer it with the shipped rows.
            let briefs = crate::brief::TIER_BRIEFS_KEY;
            let gate_off = map.get(briefs).and_then(Value::as_array).is_some_and(Vec::is_empty);
            crate::settings::by_word(&mut map);
            if gate_off {
                map.insert(briefs.to_owned(), Value::Array(Vec::new()));
            }
            let doc = Arc::new(map);
            if let Some((stamp, true)) = stat {
                let mut held = values_cache().lock().unwrap_or_else(|e| e.into_inner());
                fleetd_infra::filecache::hold_newest(&mut held, 16, (path, stamp, Arc::clone(&doc)), |a, b| a.0 == b.0);
            }
            doc
        }
        _ => Arc::new(Map::new()),
    }
}

pub fn values(root: &Path) -> Map<String, Value> {
    (*values_arc(root)).clone()
}

pub(crate) fn page(of: &str, wants: &str, say: &str, id: &str) -> String {
    fleetd_chat::tags::render("ask", &[("id", id.to_owned()), ("of", of.to_owned()), ("wants", wants.to_owned())], Some(say))
}

/// A string field of a JSON object, when it is a non-empty string.
pub(crate) fn text<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str).filter(|s| !s.is_empty())
}

/// Upper bound on safe epoch seconds: fits `SystemTime` and `UtcTimestamp`.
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

/// A task row ended by its `state` or `status`.
pub(super) fn row_ended(row: &Map<String, Value>) -> bool {
    const ENDED: [&str; 4] = ["closed", "done", "archived", "abandoned"];
    ["state", "status"]
        .iter()
        .any(|f| row.get(*f).and_then(Value::as_str).map(str::trim).is_some_and(|s| ENDED.contains(&s)))
}

/// Format an epoch instant to `YYYY-MM-DDTHH:MMZ` for resident watch pages.
pub(super) fn stamp_minute(epoch: f64) -> String {
    fleetd_infra::time::UtcTimestamp::from_unix_parts(epoch as i64, 0)
        .map_or_else(|| "?".into(), |t| format!("{}Z", &t.format_utc_seconds()[..16]))
}

/// Deliver one keyed watch page once: records `key` in `told` on send (`Ok(Some(key))`) or `REUSED` (`Ok(None)`).
pub(super) fn tell_once(
    tell: &Tell,
    told: &mut std::collections::BTreeSet<String>,
    to: &str,
    text: &str,
    key: String,
    id: &str,
) -> Result<Option<String>, String> {
    match tell(to, text, &key) {
        Ok(()) => {
            told.insert(key.clone());
            Ok(Some(key))
        }
        Err(why) if why.starts_with(fleetd_bones::bnw::REUSED) => {
            told.insert(key);
            Ok(None)
        }
        Err(why) => Err(format!("{id}: page undelivered ({why})")),
    }
}

/// Mount a periodic task-row watch tick sharing one `told` set across passes.
pub(super) fn mount_row_watch<F>(
    bones: &fleetd_bones::Bones,
    tick: &str,
    doc: &str,
    first_look_s: f64,
    mut run_pass: F,
) -> Result<(), String>
where
    F: FnMut(&Path, f64, &mut std::collections::BTreeSet<String>) -> (f64, fleetd_bones::clock::Outcome) + Send + 'static,
{
    mount_row_watch_on(bones, tick, None, doc, first_look_s, move |root, now, told, _| run_pass(root, now, told))
}

/// How long a woken row watch gathers further events before its one run.
pub(super) const GATHER: f64 = 1.0;

/// [`mount_row_watch`] that also runs [`GATHER`] seconds after an event of kind `wake_on`, once for all that came meanwhile;
/// `run_pass` is handed the seats those events named.
pub(super) fn mount_row_watch_on<F>(
    bones: &fleetd_bones::Bones,
    tick: &str,
    wake_on: Option<&str>,
    doc: &str,
    first_look_s: f64,
    run_pass: F,
) -> Result<(), String>
where
    F: FnMut(&Path, f64, &mut std::collections::BTreeSet<String>, std::collections::BTreeSet<String>) -> (f64, fleetd_bones::clock::Outcome)
        + Send
        + 'static,
{
    struct Watch<F> {
        root: PathBuf,
        told: std::collections::BTreeSet<String>,
        run_pass: F,
        /// When the run the first of the gathered events asked for is due, and the seats they named.
        woken: Option<f64>,
        seats: std::collections::BTreeSet<String>,
    }
    impl<F> fleetd_bones::clock::Body for Watch<F>
    where
        F: FnMut(&Path, f64, &mut std::collections::BTreeSet<String>, std::collections::BTreeSet<String>) -> (f64, fleetd_bones::clock::Outcome)
            + Send
            + 'static,
    {
        fn run(&mut self, ctx: &mut fleetd_bones::clock::Ctx) -> fleetd_bones::clock::Outcome {
            let now = secs(ctx.now);
            if ctx.trigger.starts_with("event:") {
                self.seats.extend(ctx.events().iter().filter_map(|e| e.data["seat"].as_str().map(str::to_owned)));
                self.woken.get_or_insert(now + GATHER);
            }
            if let Some(at) = self.woken.filter(|at| now < *at) {
                ctx.wake_in(safe_duration(at - now + 0.001));
                return fleetd_bones::clock::Outcome::Unchanged;
            }
            self.woken = None;
            let (next_s, outcome) = (self.run_pass)(&self.root, now, &mut self.told, std::mem::take(&mut self.seats));
            ctx.wake_in(safe_duration(next_s));
            outcome
        }
    }
    let root = bones.state_root().to_path_buf();
    bones.mount(
        tick,
        fleetd_bones::clock::Mount {
            inputs: wake_on.map(|kind| fleetd_bones::clock::Input::Event(kind.to_owned())).into_iter().collect(),
            due_in: Some(safe_duration(first_look_s)),
            at_start: false,
            doc: doc.into(),
            body: Box::new(Watch { root, told: Default::default(), run_pass, woken: None, seats: Default::default() }),
        },
    )
}

#[cfg(test)]
pub(super) mod watch_test_support {
    use super::{rowclock::LeadOf, Tell};
    use std::sync::{Arc, Mutex};

    pub(super) type Said = Arc<Mutex<Vec<(String, String, String)>>>;

    pub(super) fn lead() -> LeadOf {
        Arc::new(|p: &str| Ok(format!("{p}-lead")))
    }

    /// A lead lookup that answers the given word, Ok or Err, for the pass that must say so in the file.
    pub(super) fn lead_answering(res: Result<&'static str, &'static str>) -> LeadOf {
        match res {
            Ok(s) => Arc::new(move |_| Ok(s.to_owned())),
            Err(e) => Arc::new(move |_| Err(e.to_owned())),
        }
    }

    pub(super) fn sink() -> (Tell, Said) {
        let said: Said = Arc::default();
        let log = Arc::clone(&said);
        (
            Arc::new(move |to: &str, text: &str, key: &str| {
                log.lock().unwrap().push((to.into(), text.into(), key.into()));
                Ok(())
            }),
            said,
        )
    }
}
