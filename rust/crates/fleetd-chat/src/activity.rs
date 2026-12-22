//! What each fleet seat spent its time on: 30-minute buckets over the last 48 hours, from the chat store.
//!
//! Source (read-only): the fleet chat store — every room file `<chat_dir>/*.jsonl` and every DM lane
//! `<chat_dir>/dm/*.jsonl`. Each row is `{"from", "id", "text", "ts"}`. A sender counts as a seat when the chat
//! roster (`<chat_dir>/.roster.json`) lists it, plus the seats named by the `activity_extra_seats` setting; other senders are services and are left out,
//! counted in the footnote.
//!
//! Incremental: [`ActivityCache`] keeps each file's `(ino, byte offset)` and the per-seat per-bucket scores; a pass
//! stats the files and reads only bytes appended since the last pass. Row ids already counted are kept (pruned with
//! the window), so a rewritten file never counts a row twice. The first pass (cold cache) reads the window once. It
//! reads [`LOOKBACK_S`] more than it charts, so a seat already working before the window starts is present at its
//! left edge instead of ramping in at its first post inside it.
//!
//! Classifier (model-free): each post scores every category by keyword hits in its text (lane names included, since a
//! lane name is text), plus a small bonus from the room it was posted in; seats of other projects score "other
//! project". A seat's category in a bucket is the category with the highest summed score over its posts in that
//! bucket. A bucket with no post is "quiet". Subagents are not counted.
//!
//! [`seat_last_24h`] is the small reader a page draws for ONE seat: its last 24 hours as 48 values (a category index
//! or [`QUIET`]), the same buckets the board's stack draws.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use serde_json::{json, Map, Value};
use fleetd_infra::fs::{open_no_follow, read_regular, replace_atomic_ino, ReplaceOptions};
use fleetd_infra::time::UtcTimestamp;

/// 30-minute buckets, 48-hour window: the board's chart shape.
pub const BUCKET_S: i64 = 1800;
pub const WINDOW_S: i64 = 48 * 3600;
/// Read 6 h before the window too, so a seat active then is present from the window's first bucket instead of
/// ramping in at its first post inside it.
pub const LOOKBACK_S: i64 = 6 * 3600;
/// The setting key whose value (a list of seat names) adds agent seats that post but are not on the chat roster.
/// Read from the settings root; an absent or wrong-shaped value is an empty list. Which seats count is the owner's
/// setting to choose, not a name in tracked source.
const EXTRA_SEAT_SETTING: &str = "activity_extra_seats";
/// The setting key whose value (a list of host names) adds host names to the hub category's keyword pattern. Same
/// shape and reasoning as [`EXTRA_SEAT_SETTING`].
const EXTRA_HOST_SETTING: &str = "activity_extra_hosts";
/// The setting key whose value (a list of room names) adds rooms that get the hub room bonus. Same shape.
const EXTRA_ROOM_SETTING: &str = "activity_extra_rooms";
/// The setting key whose value (a list of seat-name prefixes) marks a seat as belonging to another project, so its
/// posts score "other project" rather than a fleet category. Read from the settings root; an absent or wrong-shaped
/// value is an empty list (no seat is treated as another project's). The prefixes are not hardcoded here: which
/// projects count as "other" is the owner's setting to choose, not a name in tracked source.
const OTHER_PROJECT_SETTING: &str = "activity_other_project_prefixes";
/// The cache version: bump when the classifier or bucket shape changes, so a stale cache is rebuilt.
const VERSION: i64 = 7;
/// Chars of a post scored: the topic is in its first lines, and the scan is the cold-pass cost.
const TEXT_CAP: usize = 1200;
/// Hits per pattern per post are capped, so a long post weighs more but not without bound.
const HIT_CAP: usize = 3;

/// (key, label), the stack order bottom up; "quiet" is drawn on top. The index into a bucket's category is the
/// position in this list.
pub const CATS: &[(&str, &str)] = &[
    ("build", "port / build"),
    ("regress", "regression fix"),
    ("legacy", "legacy fix"),
    ("land", "landing & release"),
    ("hub", "hub / env firefighting"),
    ("review", "review / meld"),
    ("coord", "coordination / routing"),
    ("other", "other project"),
    ("quiet", "quiet (no post: idle, walled or silent)"),
];
/// The category index of "quiet": a bucket with no post.
pub const QUIET: usize = 8;
const K: [&str; 9] = ["build", "regress", "legacy", "land", "hub", "review", "coord", "other", "quiet"];

/// One (category, weight, pattern) rule, compiled once. A pattern that needs what the engine lacks (lookaround) is
/// refused by name at compile, never matched some other way.
struct Rule {
    cat: &'static str,
    weight: f64,
    re: &'static fleetd_infra::regex::Regex,
}

/// The rules, in the order the combined scan numbers them. Each is a hand-written pattern the engine reads as
/// Python `re` would (no lookaround: the one negative lookahead in the Python reader is handled by a post-check).
fn rules() -> &'static [Rule] {
    static RULES: OnceLock<Vec<Rule>> = OnceLock::new();
    RULES.get_or_init(|| {
        let defs: &[(&str, &[(f64, &str)])] = &[
            ("build", &[
                (2.0, r"\bduty ?\d\d?\b|batch [a-z]\b|scripts/land|\bdivergen"),
                (1.0, r"\brust\b|\bcrates?/|\bcargo\b|\.rs\b|fleetd-rs|\bport(ed|ing|s)?\b|\bparity\b"),
            ]),
            ("regress", &[
                (4.0, r"\bregress|red on main|main'?s (own )?(fault|red)|\bre-?broke|time[- ]?bomb|reboot[- ]loss|used to work|\bcame back\b|back again|\bwas working\b|lost (at|in|since|by) (the )?(reboot|swap|rollout|compaction)|since the (reboot|swap|rollout)"),
                (2.0, r"\brestor(e|ed|es|ing)\b|\bre-?wir(e|ed|ing)\b|\bbroke\b|\bbroken since\b"),
            ]),
            ("legacy", &[
                (3.0, r"\bhotfix(ed|es)?\b|legacy release (flip|follow)"),
                (1.0, r"\btraceback|fleetd/[a-z_]+\.py\b"),
            ]),
            ("land", &[
                (2.0, r"\bland(ed|s|ing)?\b|fleet land|\btrains?\b|\bkeeper\b|\brelease|\bflip(ped)?\b|push rung|\brung\b|fast-forward|\brevert|whole[- ]suite"),
                (1.0, r"\bmerged?\b|\btrunk\b|\bred\b|\bgreen\b|\bverdict|\bpushed\b|origin/main|focused"),
            ]),
            ("hub", &[
                (2.0, r"\bfront\b|fleetd-front|\bhooks?\b|\bload ?1?\b|\boom|cgroup|\bfab ?nodes?\b|\bdisk\b|firefight|\bp99\b|hub cost|\bsocket\b"),
                (1.0, r"\bcpu\b|\brss\b|\bmemory\b|\bslice\b|timeout|i/o|restart|\bhub\b|latency|\bbeacon|\bproxy\b|ttft|\bcrash|\bwedged?\b|\bstuck\b"),
            ]),
            ("review", &[
                (2.0, r"\breview|\bmeld\b|\bagreed\b|\brefut|\bpatch\b|\bfindings?\b"),
                (1.0, r"\bnit\b|\bapprove|\bread (it|the|your)\b|\bconcur|\bobject"),
            ]),
            ("coord", &[
                (1.0, r"\broute[ds]?\b|\bbrief|\bdispatch|\bassign|\bclaim|\bowner\b|\bask(ed|s)?\b|\back(ed)?\b|\bhandoff|\bwake|\bplan\b|\bqueue|\beta\b|\bheadline|\bstanding by\b|\bnext\b|\bseat\b"),
            ]),
            ("quiet", &[
                (4.0, r"\bwalled\b|usage limit|rate limit|\b429\b|out of credit"),
            ]),
        ];
        let mut out = Vec::new();
        for (cat, rules) in defs {
            for (weight, pat) in *rules {
                let re = fleetd_infra::regex::python(pat)
                    .unwrap_or_else(|e| panic!("the activity rule {cat} pattern compiles: {e}"));
                out.push(Rule { cat, weight: *weight, re: Box::leak(Box::new(re)) });
            }
        }
        out
    })
}

fn build_anchor() -> &'static fleetd_infra::regex::Regex {
    static RE: OnceLock<fleetd_infra::regex::Regex> = OnceLock::new();
    RE.get_or_init(|| fleetd_infra::regex::python(r"\bduty ?\d\d?\b|batch [a-z]\b|scripts/land|\brust\b|\bcrates?/|\bcargo\b|\.rs\b").expect("the build anchor compiles"))
}

fn legacy_anchor() -> &'static fleetd_infra::regex::Regex {
    static RE: OnceLock<fleetd_infra::regex::Regex> = OnceLock::new();
    RE.get_or_init(|| fleetd_infra::regex::python(r"fleetd/[a-z_]+\.py\b|\btraceback\b").expect("the legacy anchor compiles"))
}

/// The room a post was made in adds a small bonus to a category (the Python reader's `room_bonus`). The hub rooms
/// beyond `alerts` come from the [`EXTRA_ROOM_SETTING`] key, so no room name is hardcoded here.
fn room_bonus(room: &str, extra_rooms: &[String]) -> Vec<(&'static str, f64)> {
    if room.starts_with("dm/") {
        Vec::new()
    } else if room.starts_with("meld-") && !room.contains("standing") {
        vec![("review", 2.0)]
    } else if room.starts_with("meld-0-standing") {
        vec![("review", 1.0)]
    } else if matches!(room, "lands" | "release-proof" | "main") {
        vec![("land", 2.0)]
    } else if room == "alerts" || extra_rooms.iter().any(|r| r == room) {
        vec![("hub", 1.0)]
    } else if room == "seats" {
        vec![("coord", 1.0)]
    } else {
        Vec::new()
    }
}

/// The other-project seat-name prefixes, read through `settings`'s [`OTHER_PROJECT_SETTING`] key. An absent,
/// non-array, or empty value is an empty list: no seat is treated as another project's.
fn other_project_prefixes(settings: &crate::settings::Settings) -> Vec<String> {
    settings.foreign(OTHER_PROJECT_SETTING)
        .and_then(|v| v.as_array().map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect()))
        .unwrap_or_default()
}

/// A list-of-strings setting read through `settings`: the [`EXTRA_SEAT_SETTING`], [`EXTRA_HOST_SETTING`] and
/// [`EXTRA_ROOM_SETTING`] keys. An absent, non-array or empty value is an empty list. These name the owner's
/// environment (which seats post off-roster, which hosts and rooms score hub); they are settings, not tracked names.
fn string_setting(settings: &crate::settings::Settings, key: &str) -> Vec<String> {
    settings.foreign(key)
        .and_then(|v| v.as_array().map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect()))
        .unwrap_or_default()
}

/// Score one post into categories: keyword hits (capped per pattern per post) plus the room bonus, with the
/// generation-anchor correction. A post with no technical anchor is talk about the work, i.e. coordination.
/// The host names that score hub come from the [`EXTRA_HOST_SETTING`] key (each a weight-1.0 hub hit, capped), so no
/// host name is hardcoded here.
fn classify(seat: &str, room: &str, text: &str, other_prefixes: &[String], extra_hosts: &[String], extra_rooms: &[String]) -> Vec<(&'static str, f64)> {
    if other_prefixes.iter().any(|p| seat.starts_with(p.as_str())) {
        return vec![("other", 1.0)];
    }
    let low: String = text.chars().take(TEXT_CAP).collect::<String>().to_lowercase();
    let mut sc: BTreeMap<&'static str, f64> = BTreeMap::new();
    for rule in rules().iter() {
        // Hits per pattern per post are capped (HIT_CAP), so a long post weighs more but not without bound.
        let count = rule.re.find_iter(&low).take(HIT_CAP).count();
        if count > 0 {
            *sc.entry(rule.cat).or_insert(0.0) += rule.weight * count as f64;
        }
    }
    // The owner's host names: each present host adds one weight-1.0 hub hit, capped like a pattern's hits.
    let host_hits = extra_hosts.iter()
        .filter(|h| !h.is_empty() && low.contains(&h.to_lowercase()))
        .take(HIT_CAP)
        .count();
    if host_hits > 0 {
        *sc.entry("hub").or_insert(0.0) += 1.0 * host_hits as f64;
    }
    for (cat, b) in room_bonus(room, extra_rooms) {
        *sc.entry(cat).or_insert(0.0) += b;
    }
    // The generation-anchor correction: a land word in a post anchored to one generation is that generation's work.
    if sc.contains_key("land") {
        let is_build = build_anchor().is_match(&low);
        let is_legacy = legacy_anchor().is_match(&low);
        if is_build != is_legacy {
            if let Some(land) = sc.remove("land") {
                let to = if is_build { "build" } else { "legacy" };
                *sc.entry(to).or_insert(0.0) += land;
            }
        }
    }
    if sc.is_empty() {
        sc.insert("coord", 0.5);
    }
    sc.into_iter().collect()
}

/// The seat set: the chat roster's seats plus the [`EXTRA_SEAT_SETTING`] key's seats (agent seats that post but are
/// not on the roster). A sender not in this set is a service.
/// The roster's seat names and why it did not read, as one held snapshot.
#[derive(Clone)]
struct RosterSeats {
    names: BTreeSet<String>,
    why: Option<String>,
}

fleetd_infra::heap_size!(RosterSeats; names, why);

/// Entry cap on [`ROSTER_HOLD`]: one estate in production, up to 256 distinct roots in parallel test suites.
const ROSTER_HOLD_CAP: usize = 256;

static ROSTER_HOLD: OnceLock<crate::statkey::StatCache<Arc<RosterSeats>>> = OnceLock::new();

fn roster_hold() -> &'static crate::statkey::StatCache<Arc<RosterSeats>> {
    ROSTER_HOLD.get_or_init(|| crate::statkey::StatCache::with_cap(ROSTER_HOLD_CAP))
}

/// `<chat_dir>/.roster.json`'s seat names, stat-cached by the file's settled stamp (2 s racy-clean): a warm read costs
/// one stat, not the roster's bytes (a 32-seat roster is ~80 KiB read on every /progress draw).
fn roster_seats(chat_dir: &Path) -> (BTreeSet<String>, Option<String>) {
    let roster = chat_dir.join(".roster.json");
    let pre = crate::statkey::settled(&roster);
    if let Some(stamp) = pre {
        if let Some(hit) = roster_hold().get(&roster, stamp, true) {
            return (hit.names.clone(), hit.why.clone());
        }
    }
    // fail-open-allow: a roster that will not open is availability unknown, said as a warning, never a clean empty set;
    // symlinks/non-regular files are refused via `read_regular`, and errors are never negative-cached.
    let held = match read_regular(&roster) {
        Err(_) => RosterSeats { names: BTreeSet::new(), why: Some("roster unread".to_owned()) },
        Ok(bytes) => match serde_json::from_slice::<Value>(&bytes) {
            Ok(Value::Object(map)) => RosterSeats {
                names: map.into_iter().filter(|(_, v)| v.is_object()).map(|(k, _)| k).collect(),
                why: None,
            },
            _ => RosterSeats { names: BTreeSet::new(), why: Some("roster unread".to_owned()) },
        },
    };
    if held.why.is_none() {
        if let (Some(one), Some(two)) = (pre, crate::statkey::settled(&roster)) {
            if one == two {
                roster_hold().put_settled(roster, two, Arc::new(held.clone()));
            }
        }
    }
    (held.names, held.why)
}

fn seat_set(chat_dir: &Path, extra_seats: &[String]) -> (BTreeSet<String>, Option<String>) {
    let mut seats: BTreeSet<String> = extra_seats.iter().cloned().collect();
    let (names, why) = roster_seats(chat_dir);
    seats.extend(names);
    (seats, why)
}

/// A census older than this is not a reading of now: its seats are not live.
const CENSUS_MAX_AGE_S: f64 = 15.0 * 60.0;

/// The seats the roster census reads live now, and why it is trusted or not. A census older than
/// [`CENSUS_MAX_AGE_S`] is not a reading of now, so its seats are not live. The Python reader falls back to
/// `fleet seat list --json`; this reader reads the census alone and reports the warning when it is stale or absent,
/// so a page knows the liveness is not fresh.
fn live_seats(chat_dir: &Path) -> (BTreeSet<String>, Option<String>) {
    let now = UtcTimestamp::now().map(|t| t.as_unix_f64()).unwrap_or_else(|| 0.0);
    let census = chat_dir.join(".roster.json.census.json");
    // fail-open-allow: a census that will not open is liveness unknown, said as a warning, never a clean empty set
    let Ok(bytes) = std::fs::read(&census) else {
        return (BTreeSet::new(), Some("roster census unread".to_owned()));
    };
    let Ok(Value::Object(c)) = serde_json::from_slice::<Value>(&bytes) else {
        return (BTreeSet::new(), Some("roster census unread".to_owned()));
    };
    let at = c.get("at").and_then(Value::as_f64);
    let Some(at) = at else {
        return (BTreeSet::new(), Some("roster census not used: no reading time".to_owned()));
    };
    if now - at > CENSUS_MAX_AGE_S {
        let mins = ((now - at) / 60.0) as i64;
        return (BTreeSet::new(), Some(format!(
            "roster census not used: last written {mins} min ago (over {} min); a seat is present only up to its last post",
            (CENSUS_MAX_AGE_S / 60.0) as i64
        )));
    }
    let mut live = BTreeSet::new();
    if let Some(seats) = c.get("seats").and_then(Value::as_array) {
        for s in seats {
            if s.get("live").and_then(Value::as_bool) == Some(true) {
                if let Some(seat) = s.get("seat").and_then(Value::as_str) {
                    live.insert(seat.to_owned());
                }
            }
        }
    }
    (live, None)
}

/// One file's incremental state: `(ino, byte offset)`.
#[derive(Default, Clone, serde::Serialize, serde::Deserialize)]
pub struct FileState {
    ino: u64,
    off: u64,
}

/// One seat's one bucket: the category scores and the post count and newest post time.
#[derive(Default, Clone, serde::Serialize, serde::Deserialize)]
pub struct BucketCell {
    #[serde(rename = "_n")]
    n: u64,
    #[serde(rename = "_t", default, skip_serializing_if = "Option::is_none")]
    t: Option<i64>,
    scores: BTreeMap<String, f64>,
}

/// The incremental cache: per-file `(ino, offset)`, per-seat per-bucket cells, seen row ids, service counts.
#[derive(Default, Clone, serde::Serialize, serde::Deserialize)]
pub struct ActivityCache {
    version: i64,
    bucket_s: i64,
    files: HashMap<String, FileState>,
    cells: HashMap<String, HashMap<String, BucketCell>>,
    ids: HashMap<String, i64>,
    services: HashMap<String, HashMap<String, u64>>,
}

fleetd_infra::heap_opaque!(FileState);
fleetd_infra::heap_size!(BucketCell; scores);
fleetd_infra::heap_size!(ActivityCache; files, cells, ids, services);

/// Bounded LRU entry cap on [`ACTIVITY_HOLD`]: one estate in production, generous for parallel test suites.
const ACTIVITY_HOLD_CAP: usize = 128;

static ACTIVITY_HOLD: OnceLock<crate::statkey::StatCache<Arc<ActivityCache>>> = OnceLock::new();

fn activity_hold() -> &'static crate::statkey::StatCache<Arc<ActivityCache>> {
    ACTIVITY_HOLD.get_or_init(|| crate::statkey::StatCache::with_cap(ACTIVITY_HOLD_CAP))
}

/// Bounded activity roster and parsed-cache stat holds for the front's heap census.
pub(crate) fn census() -> Vec<fleetd_infra::heap::Reading> {
    use fleetd_infra::heap::HeapSize;
    let mut out = Vec::new();
    if let Some(held) = ROSTER_HOLD.get() {
        out.push(held.census_reading(
            "chat.activity.roster",
            "activity.rs:ROSTER_HOLD",
            "ROSTER_HOLD_CAP",
            |v| v.heap_bytes(),
        ));
    }
    if let Some(held) = ACTIVITY_HOLD.get() {
        out.push(held.census_reading(
            "chat.activity.cache",
            "activity.rs:ACTIVITY_HOLD",
            "ACTIVITY_HOLD_CAP",
            |v| v.heap_bytes(),
        ));
    }
    out
}

impl ActivityCache {
    /// Load the cache, or a cold one when it is absent, unreadable, or from another version or bucket shape. A settled
    /// file's parsed cache is held by its `(dev, ino, size, mtime, ctime)` stamp (2 s racy-clean) and answered with
    /// zero file reads while the stamp holds; [`Self::save_arc`] refreshes that held copy write-through.
    fn load(path: &Path) -> (Arc<ActivityCache>, bool) {
        // The stamp comes from the file's own stat, NOT only once settled: a write-through entry saved by `save_arc`
        // serves the pass right after while the file is still inside the 2 s racy window (`*wt || settled`), so a
        // refresh that rewrote the cache reads it back 0 bytes while the published inode+stamp holds.
        let pre = std::fs::symlink_metadata(path)
            .ok()
            .filter(|m| m.file_type().is_file())
            .and_then(|m| {
                let stamp = crate::statkey::checked_stamp_of(&m)?;
                Some((stamp, crate::statkey::is_settled(stamp)))
            });
        if let Some((stamp, settled)) = pre {
            if let Some(hit) = activity_hold().get(path, stamp, settled) {
                return (hit, false);
            }
        }
        // fail-open-allow: an absent, symlinked, or unreadable cache is a cold start, not a failure; the pass rebuilds it
        if let Ok(bytes) = read_regular(path) {
            if let Ok(c) = serde_json::from_slice::<ActivityCache>(&bytes) {
                if c.version == VERSION && c.bucket_s == BUCKET_S {
                    let c = Arc::new(c);
                    if let Some((stamp, true)) = pre {
                        if crate::statkey::settled(path) == Some(stamp) {
                            activity_hold().put_settled(path.to_path_buf(), stamp, Arc::clone(&c));
                        }
                    }
                    return (c, false);
                }
            }
        }
        (Arc::new(Self { version: VERSION, bucket_s: BUCKET_S, ..Default::default() }), true)
    }

    /// Write the snapshot atomically and hold it write-through: the next `load` on this process answers it with zero
    /// file reads while the written inode and stamp hold (inside the racy window too, verified against `replace_atomic_ino`).
    fn save_arc(path: &Path, snap: &Arc<ActivityCache>) -> std::io::Result<()> {
        let bytes = serde_json::to_vec(&**snap).map_err(std::io::Error::other)?;
        let ino = replace_atomic_ino(path, &bytes, ReplaceOptions { mode: 0o600 })
            .map_err(std::io::Error::other)?;
        activity_hold().put_written(path, Arc::clone(snap), ino, bytes.len() as u64);
        Ok(())
    }
}

/// One seat's last 24 hours: 48 values (a category index, or [`QUIET`] for a bucket with no post), the same buckets
/// the board's stack draws. `None` where the seat posted nothing in the window.
#[derive(Default, Clone, serde::Serialize, serde::Deserialize)]
pub struct SeatDay {
    pub seat: String,
    /// 48 category indices, oldest bucket first; a bucket with no post is [`QUIET`].
    pub buckets: Vec<usize>,
    /// The category index of the seat's most-used category over the day, else [`QUIET`].
    pub top: usize,
}

pub fn cache_path(chat_dir: &Path) -> PathBuf {
    chat_dir.join("activity-cache.json")
}

/// Read the chat store incrementally and refresh the cache, then return the whole board's activity document.
pub fn refresh(chat_dir: &Path, settings: &crate::settings::Settings, cache_path: &Path) -> Result<Value, String> {
    let now = UtcTimestamp::now().map(|t| t.as_unix_f64()).unwrap_or_else(|| 0.0);
    let start = ((now - WINDOW_S as f64 - LOOKBACK_S as f64) / BUCKET_S as f64).floor() as i64 * BUCKET_S;
    let shown = ((now - WINDOW_S as f64) / BUCKET_S as f64).floor() as i64 * BUCKET_S;
    let start_iso = iso_of(start);
    let (mut cache_arc, cold) = ActivityCache::load(cache_path);
    let mut dirty = cold;
    let extra_seats = string_setting(settings, EXTRA_SEAT_SETTING);
    let extra_hosts = string_setting(settings, EXTRA_HOST_SETTING);
    let extra_rooms = string_setting(settings, EXTRA_ROOM_SETTING);
    let (seats, roster_why) = seat_set(chat_dir, &extra_seats);
    let other_prefixes = other_project_prefixes(settings);
    let (mut stat_n, mut read_bytes, mut rows) = (0u64, 0u64, 0u64);

    // Every room file and every DM lane, stat-keyed, read only past the last offset.
    for (sub, prefix) in [("", ""), ("dm", "dm/")] {
        let dir = if sub.is_empty() { chat_dir.to_path_buf() } else { chat_dir.join(sub) };
        let Ok(names) = std::fs::read_dir(&dir) else { continue };
        for entry in names.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if !name.ends_with(".jsonl") { continue; }
            let path = dir.join(&name);
            let Ok(st) = std::fs::symlink_metadata(&path) else { continue };
            stat_n += 1;
            let ino = st.ino();
            let size = st.len();
            let path_key = path.to_string_lossy();
            let prev = cache_arc.files.get(path_key.as_ref()).cloned();
            // A file first seen whose mtime is before the window: skip it (its posts are out of the window).
            if prev.is_none() && st.mtime() < start { continue; }
            let mut off = 0u64;
            if let Some(p) = &prev {
                if p.ino == ino && p.off <= size { off = p.off; }
            }
            if off == size {
                if prev.as_ref().is_none_or(|p| p.ino != ino || p.off != off) {
                    dirty = true;
                    Arc::make_mut(&mut cache_arc).files.insert(path_key.into_owned(), FileState { ino, off });
                }
                continue;
            }
            let room = format!("{prefix}{}", &name[..name.len() - 6]);
            // Read only the bytes appended since the last pass, up to the last complete line.
            let blob = match read_from(&path, off) {
                Ok(b) => b,
                Err(_) => continue,
            };
            let end = blob.iter().rposition(|b| *b == b'\n').map(|p| p + 1).unwrap_or(0);
            read_bytes += end as u64;
            let new_off = off + end as u64;
            if end == 0 && prev.as_ref().is_some_and(|p| p.ino == ino && p.off == new_off) {
                continue;
            }
            dirty = true;
            let cache = Arc::make_mut(&mut cache_arc);
            cache.files.insert(path.to_string_lossy().to_string(), FileState { ino, off: new_off });
            for line in blob[..end].split(|b| *b == b'\n') {
                if line.is_empty() { continue; }
                // Skip a row older than the window without parsing it (the ts is at a fixed offset).
                if let Some(ts) = ts_field(line) {
                    if ts.len() >= 20 && &ts[..20] < start_iso.as_str() { continue; }
                }
                let Ok(Value::Object(m)) = serde_json::from_slice::<Value>(line) else { continue };
                let Some(ts) = m.get("ts").and_then(Value::as_str) else { continue };
                let Some(e) = epoch_of(ts) else { continue };
                if (e as i64) < start || e > now + 300.0 { continue; }
                let bucket = ((e as i64) / BUCKET_S * BUCKET_S).to_string();
                if let Some(id) = m.get("id").and_then(Value::as_str) {
                    if !id.is_empty() {
                        if let Some(&b) = cache.ids.get(id) {
                            if b < start { cache.ids.insert(id.to_owned(), (e as i64) / BUCKET_S * BUCKET_S); } else { continue; }
                        } else {
                            cache.ids.insert(id.to_owned(), (e as i64) / BUCKET_S * BUCKET_S);
                        }
                    }
                }
                rows += 1;
                let who = m.get("from").and_then(Value::as_str).unwrap_or("?").to_owned();
                if !seats.contains(&who) {
                    let sv = cache.services.entry(who).or_default();
                    *sv.entry(bucket.clone()).or_insert(0) += 1;
                    continue;
                }
                let cell = cache.cells.entry(who.clone()).or_default().entry(bucket.clone()).or_default();
                cell.n += 1;
                cell.t = Some(cell.t.unwrap_or(0).max(e as i64));
                for (cat, s) in classify(&who, &room, m.get("text").and_then(Value::as_str).unwrap_or(""), &other_prefixes, &extra_hosts, &extra_rooms) {
                    *cell.scores.entry(cat.to_owned()).or_insert(0.0) += s;
                }
            }
        }
    }

    // Prune to the window: gone files, ids and cells older than `start`. Only clone and rewrite when something changed.
    let needs_prune = cache_arc.files.keys().any(|p| !Path::new(p).exists())
        || cache_arc.ids.values().any(|b| *b < start)
        || cache_arc.cells.values().any(|cells| {
            cells.is_empty() || cells.keys().any(|b| !b.parse::<i64>().is_ok_and(|v| v >= start))
        })
        || cache_arc.services.values().any(|sv| {
            sv.is_empty() || sv.keys().any(|b| !b.parse::<i64>().is_ok_and(|v| v >= start))
        });
    if needs_prune {
        dirty = true;
        let cache = Arc::make_mut(&mut cache_arc);
        cache.files.retain(|p, _| Path::new(p).exists());
        cache.ids.retain(|_, b| *b >= start);
        for seat_cells in cache.cells.values_mut() {
            seat_cells.retain(|b, _| b.parse::<i64>().map(|v| v >= start).unwrap_or(false));
        }
        cache.cells.retain(|_, cells| !cells.is_empty());
        for sv in cache.services.values_mut() {
            sv.retain(|b, _| b.parse::<i64>().map(|v| v >= start).unwrap_or(false));
        }
        cache.services.retain(|_, sv| !sv.is_empty());
    }

    if dirty {
        let _ = ActivityCache::save_arc(cache_path, &cache_arc);
    }
    let cache: &ActivityCache = &cache_arc;

    // Assemble the board's document: the grid, the stack, the per-seat rows.
    let mut buckets = Vec::new();
    let mut b = shown;
    while b <= (now as i64) / BUCKET_S * BUCKET_S {
        buckets.push(b);
        b += BUCKET_S;
    }
    let cur = buckets.last().copied().unwrap_or(shown);
    let (live, live_why) = live_seats(chat_dir);
    let mut grid = Map::new();
    let mut stack: Vec<Vec<u64>> = vec![vec![0u64; buckets.len()]; K.len()];
    let mut seat_rows = Vec::new();
    let mut seats_sorted: Vec<&String> = cache.cells.keys().collect();
    seats_sorted.sort();
    for seat in seats_sorted {
        let cells = &cache.cells[seat];
        let mut bs: Vec<i64> = cells.keys().filter_map(|k| k.parse().ok()).collect();
        bs.sort();
        let (Some(first), Some(last0)) = (bs.first().copied(), bs.last().copied()) else { continue };
        // A seat posted only in the lookback (before the window) is not drawn. A seat live now is drawn to the
        // current bucket even if its last post is older.
        let is_live = live.contains(seat);
        let mut last = last0;
        if last < shown {
            continue;
        }
        if is_live {
            last = cur;
        }
        let mut row = Vec::with_capacity(buckets.len());
        for &bk in &buckets {
            if bk < first || bk > last {
                row.push(Value::Null);
                continue;
            }
            let Some(cell) = cells.get(&bk.to_string()) else {
                stack[QUIET][row.len()] += 1;
                row.push(json!(QUIET));
                continue;
            };
            // The category with the highest summed score; ties break to the earlier category (the Python `max` with
            // `-K.index(k)` as the tiebreak).
            let mut best: Option<(usize, f64)> = None;
            for (k, &s) in &cell.scores {
                if let Some(idx) = K.iter().position(|x| *x == k) {
                    if best.as_ref().is_none_or(|(bi, bs)| s > *bs || (s == *bs && idx < *bi)) {
                        best = Some((idx, s));
                    }
                }
            }
            let idx = best.map(|(i, _)| i).unwrap_or(QUIET);
            stack[idx][row.len()] += 1;
            row.push(json!(idx));
        }
        grid.insert(seat.clone(), Value::Array(row.clone()));
        let present = row.iter().filter(|v| !v.is_null()).count();
        // Posts counted over the shown window only (the Python reader sums the cells whose bucket is at or after
        // `shown`), so a seat's lookback posts do not inflate the count that sorts the seats table.
        let posts: u64 = cells.iter()
            .filter(|(b, _)| b.parse::<i64>().is_ok_and(|bk| bk >= shown))
            .map(|(_, c)| c.n).sum();
        let mut share: HashMap<&str, u32> = HashMap::new();
        for v in row.iter().filter(|v| !v.is_null()) {
            if let Some(idx) = v.as_u64() {
                if let Some(k) = K.get(idx as usize) {
                    *share.entry(k).or_insert(0) += 1;
                }
            }
        }
        // The Python reader's `round(v / len(present), 3)`: shares are three-decimal fractions.
        let share_val: Map<String, Value> = share.into_iter()
            .map(|(k, v)| (k.to_owned(), json!(((v as f64 / present.max(1) as f64) * 1000.0).round() / 1000.0)))
            .collect();
        // The seat's newest post: exact when its bucket cell carries a post time, else the bucket's start.
        let last_post = cells.iter()
            .filter_map(|(b, c)| (c.n > 0).then(|| b.parse::<i64>().ok().map(|bk| (bk, c))).flatten())
            .max_by_key(|(bk, c)| c.t.unwrap_or(*bk));
        let (last_post_epoch, last_post_exact) = match last_post {
            Some((bk, c)) => (json!(c.t.unwrap_or(bk)), json!(c.t.is_some())),
            None => (Value::Null, Value::Null),
        };
        seat_rows.push(json!({"seat": seat, "buckets_present": present, "posts": posts, "live": is_live, "last_post_epoch": last_post_epoch, "last_post_exact": last_post_exact, "share": share_val}));
    }
    seat_rows.sort_by(|a, b| b.get("posts").and_then(Value::as_u64).cmp(&a.get("posts").and_then(Value::as_u64)));

    let svc_posts: u64 = cache.services.values().flat_map(|sv| sv.values()).sum();
    // The stack is an object keyed by category (the Python reader's `{k: [0] * len(buckets) for k in K}`), one
    // count array per category in stack order; the console reads it at `/stack/{key}`.
    let stack_doc: Map<String, Value> = stack.iter().zip(K.iter())
        .map(|(col, k)| (k.to_string(), json!(col))).collect();
    Ok(json!({
        "schema": "activity/1",
        "at": iso_of(now as i64),
        "at_epoch": now,
        "bucket_s": BUCKET_S,
        "window_s": WINDOW_S,
        "buckets": buckets,
        "categories": CATS.iter().map(|(k, l)| json!({"key": k, "label": l})).collect::<Vec<_>>(),
        "stack": stack_doc,
        "grid": grid,
        "seats": seat_rows,
        "services": {"senders": cache.services.len(), "posts": svc_posts},
        "cost": {"cold": cold, "files_stat": stat_n, "bytes_read": read_bytes, "rows_new": rows},
        "source": chat_dir.to_string_lossy(),
        "roster_warning": roster_why,
        "live_warning": live_why,
    }))
}

/// One seat's last 24 hours: the small reader a page draws for ONE seat. 48 values (a category index or [`QUIET`]),
/// oldest bucket first. Reads the cache [`refresh`] wrote (or refreshes once when the cache is absent), so a page
/// gets one seat's day without re-running the whole board pass.
pub fn seat_last_24h(chat_dir: &Path, settings: &crate::settings::Settings, cache_path: &Path, seat: &str) -> Result<SeatDay, String> {
    // A cold cache: refresh once so the seat's day is present.
    if !cache_path.exists() {
        refresh(chat_dir, settings, cache_path)?;
    }
    let (cache, cold) = ActivityCache::load(cache_path);
    if cold {
        return Err("the activity cache does not read".to_owned());
    }
    let now = UtcTimestamp::now().map(|t| t.as_unix_f64()).unwrap_or_else(|| 0.0);
    let shown = ((now - WINDOW_S as f64) / BUCKET_S as f64).floor() as i64 * BUCKET_S;
    let mut buckets = Vec::new();
    let mut b = shown;
    while b <= (now as i64) / BUCKET_S * BUCKET_S {
        buckets.push(b);
        b += BUCKET_S;
    }
    let cells = cache.cells.get(seat);
    let mut day = Vec::with_capacity(buckets.len());
    let mut top: Option<(usize, f64)> = None;
    for &bk in &buckets {
        let Some(cell) = cells.and_then(|c| c.get(&bk.to_string())) else {
            day.push(QUIET);
            continue;
        };
        let mut best: Option<(usize, f64)> = None;
        for (k, &s) in &cell.scores {
            if let Some(idx) = K.iter().position(|x| *x == k) {
                if best.as_ref().is_none_or(|(bi, bs)| s > *bs || (s == *bs && idx < *bi)) {
                    best = Some((idx, s));
                }
            }
        }
        let idx = best.map(|(i, _)| i).unwrap_or(QUIET);
        day.push(idx);
        if let Some((i, s)) = best {
            if top.as_ref().is_none_or(|(_ti, ts)| s > *ts) { top = Some((i, s)); }
        }
    }
    Ok(SeatDay { seat: seat.to_owned(), buckets: day, top: top.map(|(i, _)| i).unwrap_or(QUIET) })
}

/// Read `path` from `off` to the end (a bounded read; the caller trims to the last complete line).
fn read_from(path: &Path, off: u64) -> std::io::Result<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = open_no_follow(path, std::fs::OpenOptions::new().read(true), true)?;
    let size = file.metadata().map_err(std::io::Error::other)?.len();
    if off >= size { return Ok(Vec::new()); }
    file.seek(SeekFrom::Start(off)).map_err(std::io::Error::other)?;
    let mut buf = Vec::new();
    file.read_to_end(&mut buf).map_err(std::io::Error::other)?;
    Ok(buf)
}

/// The row's `ts` field, found by scanning for `"ts": "` (the fixed offset the Python reader uses), so a row older
/// than the window is skipped without a full parse.
fn ts_field(line: &[u8]) -> Option<String> {
    let i = line.windows(7).rposition(|w| w == b"\"ts\": \"")? + 7;
    let rest = &line[i..];
    let end = rest.iter().position(|b| *b == b'"')?;
    Some(String::from_utf8_lossy(&rest[..end]).to_string())
}

/// The epoch seconds of an ISO-8601 UTC `ts` (the chat store's `ts` is `YYYY-MM-DDTHH:MM:SSZ`).
fn epoch_of(ts: &str) -> Option<f64> {
    UtcTimestamp::parse_iso_utc(ts).map(|t| t.as_unix_f64())
}

/// An epoch seconds as the ISO string the Python reader compares against (the window's left edge).
fn iso_of(epoch: i64) -> String {
    UtcTimestamp::from_unix_parts(epoch, 0)
        .map(|t| t.format_utc_seconds())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn the_classifier_scores_the_categories() {
        let none: Vec<String> = Vec::new();
        let build = classify("seat-a", "ops", "the rust port, cargo test, parity check", &none, &none, &none);
        assert!(build.iter().any(|(k, _)| *k == "build"), "a build post scores build: {build:?}");
        let regress = classify("seat-a", "ops", "this red on main, it used to work, re-broke at the reboot", &none, &none, &none);
        assert!(regress.iter().any(|(k, _)| *k == "regress"), "a regression post scores regress: {regress:?}");
        let coord = classify("seat-a", "ops", "hello there, how are you", &none, &none, &none);
        assert!(coord.iter().any(|(k, _)| *k == "coord"), "a post with no anchor is coordination: {coord:?}");
    }

    /// A seat of another project scores "other project", whatever it posted. The prefixes come from the setting.
    #[test]
    fn another_projects_seat_scores_other() {
        let none: Vec<String> = Vec::new();
        let prefixes = vec!["example-".to_string()];
        let sc = classify("example-inc-codex", "ops", "the rust port, cargo test", &prefixes, &none, &none);
        assert_eq!(sc, vec![("other", 1.0)], "an other-project seat scores other project: {sc:?}");
        // Without the prefix, the same seat scores a fleet category (the rust/cargo hit), not "other".
        let sc = classify("example-inc-codex", "ops", "the rust port, cargo test", &none, &none, &none);
        assert!(sc.iter().any(|(k, _)| *k == "build"), "without the prefix the seat is a fleet seat: {sc:?}");
        // A host name from the setting scores hub: a post naming the owner's host adds the hub category.
        let hosts = vec!["example-host".to_string()];
        let sc = classify("seat-a", "ops", "the example-host disk is full", &none, &hosts, &none);
        assert!(sc.iter().any(|(k, _)| *k == "hub"), "an owner host name scores hub: {sc:?}");
    }

    /// The room bonus: a meld room adds review, a lands room adds land, a dm adds nothing.
    #[test]
    fn the_room_bonus_adds_to_a_category() {
        let none: Vec<String> = Vec::new();
        assert!(room_bonus("meld-0-standing-ops", &none).is_empty() || room_bonus("meld-0-standing-ops", &none).iter().any(|(k, _)| *k == "review"));
        assert!(room_bonus("lands", &none).iter().any(|(k, _)| *k == "land"));
        assert!(room_bonus("dm/ops", &none).is_empty());
        // An owner room from the setting scores hub; a room not in the setting does not.
        let rooms = vec!["example-room".to_string()];
        assert!(room_bonus("example-room", &rooms).iter().any(|(k, _)| *k == "hub"), "an owner room scores hub");
        assert!(room_bonus("example-room", &none).is_empty(), "a room not in the setting scores nothing");
    }

    /// The seat set reads the roster plus the extra seats.
    #[test]
    fn the_seat_set_reads_the_roster() {
        let dir = std::env::temp_dir().join(format!("fleet-activity-roster-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(".roster.json"), r#"{"seat-a": {"attendance": {}}, "seat-b": {"attendance": {}}, "not-a-seat": 1}"#).unwrap();
        // With no extra seats from the setting, the set is just the roster's seats.
        let (seats, why) = seat_set(&dir, &[]);
        assert!(why.is_none());
        assert!(seats.contains("seat-a") && seats.contains("seat-b"), "roster seats are in the set: {seats:?}");
        assert!(!seats.contains("not-a-seat"), "a non-object roster entry is not a seat: {seats:?}");
        // An extra seat from the setting is added to the set.
        let extra = vec!["example-agy".to_string()];
        let (seats, why) = seat_set(&dir, &extra);
        assert!(why.is_none());
        assert!(seats.contains("example-agy"), "the extra seat from the setting is in the set: {seats:?}");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The ts field is found by scanning, so a row older than the window is skipped without a full parse.
    #[test]
    fn the_ts_field_is_found_by_scanning() {
        let line = br#"{"from": "seat-a", "id": "x1", "text": "hi", "ts": "2026-12-16T00:00:00Z"}"#;
        assert_eq!(ts_field(line).as_deref(), Some("2026-12-16T00:00:00Z"));
        assert!(ts_field(br#"{"no": "ts here"}"#).is_none());
    }

    /// An ISO-8601 UTC ts parses to an epoch; the window's left edge formats back to an ISO string.
    #[test]
    fn the_epoch_and_iso_round_trip() {
        let e = epoch_of("2026-12-16T00:00:00Z").expect("the ts parses");
        assert!(e > 1_700_000_000.0, "the epoch is a real timestamp: {e}");
        let iso = iso_of(e as i64);
        assert!(iso.starts_with("2026-12-16"), "the epoch formats back to its day: {iso}");
    }

    /// A post with land keywords and no generation anchor must keep its "land" score instead of
    /// dropping it; a single generation anchor shifts "land" into that generation; both anchors keep "land".
    #[test]
    fn land_posts_without_generation_anchor_score_land() {
        let none: Vec<String> = Vec::new();
        let sc = classify("seat-a", "ops", "the train landed on main", &none, &none, &none);
        assert!(sc.iter().any(|(k, v)| *k == "land" && *v > 0.0),
            "a land post with no generation anchor must score land: {sc:?}");
        let sc_room = classify("seat-a", "lands", "pushed green", &none, &none, &none);
        assert!(sc_room.iter().any(|(k, v)| *k == "land" && *v > 0.0),
            "a post in room lands with no generation anchor must score land: {sc_room:?}");
        let sc_build = classify("seat-a", "ops", "cargo test the train landed", &none, &none, &none);
        assert!(!sc_build.iter().any(|(k, _)| *k == "land"),
            "a build-anchored land post shifts land into build: {sc_build:?}");
        assert!(sc_build.iter().any(|(k, v)| *k == "build" && *v >= 5.0),
            "the build score must absorb the shifted land score: {sc_build:?}");
        let sc_both = classify("seat-a", "ops", "cargo test fleetd/console.py the train landed", &none, &none, &none);
        assert!(sc_both.iter().any(|(k, v)| *k == "land" && *v > 0.0),
            "when both generation anchors appear, land stays land: {sc_both:?}");
    }

    /// refresh() must stack QUIET for present seats with no post in a bucket, extend live seats whose
    /// last post is inside the shown window to the current bucket, and skip seats that posted only in lookback.
    #[test]
    fn refresh_stacks_quiet_buckets_and_extends_live_seats_to_current_bucket() {
        let root = std::env::temp_dir().join(format!("fleet-activity-quiet-live-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let chat_dir = root.join("chat");
        std::fs::create_dir_all(&chat_dir).unwrap();
        std::fs::write(
            chat_dir.join(".roster.json"),
            r#"{"seat-live": {"attendance": {}}, "seat-gap": {"attendance": {}}, "seat-lookback": {"attendance": {}}}"#,
        ).unwrap();
        let now = UtcTimestamp::now().unwrap().as_unix_f64();
        let cur = (now as i64) / BUCKET_S * BUCKET_S;
        std::fs::write(
            chat_dir.join(".roster.json.census.json"),
            serde_json::to_vec(&json!({
                "at": now,
                "seats": [
                    {"seat": "seat-live", "live": true},
                    {"seat": "seat-gap", "live": false},
                    {"seat": "seat-lookback", "live": true}
                ]
            })).unwrap(),
        ).unwrap();
        let row = |from: &str, id: &str, text: &str, epoch: i64| {
            format!("{}\n", json!({"from": from, "id": id, "text": text, "ts": iso_of(epoch)}))
        };
        let mut ops = String::new();
        // seat-live posted 4 buckets (2h) ago with a pure land post and is live now -> must extend to cur as QUIET.
        ops.push_str(&row("seat-live", "l1", "the train landed, keeper pushed", cur - 4 * BUCKET_S + 60));
        // seat-gap posted 8 buckets ago and 2 buckets ago -> 5 quiet gap buckets in between.
        ops.push_str(&row("seat-gap", "g1", "cargo test the rust port", cur - 8 * BUCKET_S + 60));
        ops.push_str(&row("seat-gap", "g2", "cargo test the rust port", cur - 2 * BUCKET_S + 60));
        // seat-lookback posted only in the 6h lookback (50h ago) -> must not be drawn even though live.
        ops.push_str(&row("seat-lookback", "o1", "cargo test the rust port", cur - WINDOW_S - 2 * BUCKET_S + 60));
        std::fs::write(chat_dir.join("ops.jsonl"), ops).unwrap();

        let settings = crate::settings::Settings::new(&root);
        let cache = cache_path(&chat_dir);
        let doc = refresh(&chat_dir, &settings, &cache).expect("refresh succeeds");

        let grid = doc.get("grid").and_then(Value::as_object).expect("grid object");
        assert!(grid.contains_key("seat-live"), "seat-live is in grid");
        assert!(grid.contains_key("seat-gap"), "seat-gap is in grid");
        assert!(!grid.contains_key("seat-lookback"), "lookback-only seat must not be drawn: {grid:?}");

        // seat-live must be present all the way to the rightmost (current) bucket as QUIET,
        // and its post bucket must classify as "land" (index 3).
        let live_row = grid["seat-live"].as_array().unwrap();
        assert_eq!(live_row.last().and_then(Value::as_u64), Some(QUIET as u64),
            "live seat must extend to current bucket as QUIET: {:?}", &live_row[live_row.len().saturating_sub(6)..]);
        assert!(live_row.iter().any(|v| v.as_u64() == Some(3)),
            "seat-live's land post must classify as land (index 3): {:?}", &live_row[live_row.len().saturating_sub(6)..]);

        // Invariant: for every bucket and every category (including "quiet"), stack[cat][i] must equal
        // the exact count of grid rows holding that category index at bucket i.
        let buckets_n = doc.get("buckets").and_then(Value::as_array).unwrap().len();
        let stack = doc.get("stack").and_then(Value::as_object).unwrap();
        let mut quiet_total = 0u64;
        for i in 0..buckets_n {
            for (ci, k) in K.iter().enumerate() {
                let expected = grid.values()
                    .filter(|r| r.as_array().and_then(|a| a.get(i)).and_then(Value::as_u64) == Some(ci as u64))
                    .count() as u64;
                let got = stack[*k].as_array().unwrap()[i].as_u64().unwrap();
                assert_eq!(got, expected, "stack[{k}][{i}] must match grid count");
                if ci == QUIET { quiet_total += got; }
            }
        }
        assert!(quiet_total >= 9, "quiet buckets from both seat-live tail and seat-gap interior must stack: {quiet_total}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// extra_hosts checks past HIT_CAP entries (case-insensitively), and ts_field scans from the right
    /// so a quoted old `"ts": "..."` inside message text does not falsely drop a current post.
    #[test]
    fn extra_hosts_checks_past_hit_cap_and_ts_field_uses_last_timestamp() {
        let none: Vec<String> = Vec::new();
        let hosts: Vec<String> = ["h1", "h2", "h3", "H4-Host"].iter().map(|s| (*s).to_owned()).collect();
        let sc = classify("seat-a", "ops", "h4-host is warm", &none, &hosts, &none);
        assert!(sc.iter().any(|(k, v)| *k == "hub" && *v >= 1.0),
            "4th extra_host must still score hub: {sc:?}");
        let line = br#"{"from": "seat-a", "id": "x2", "text": "quoted \"ts\": \"2020-01-01T00:00:00Z\"", "ts": "2026-12-20T20:00:00Z"}"#;
        assert_eq!(ts_field(line).as_deref(), Some("2026-12-20T20:00:00Z"));
    }

    #[test]
    fn activity_caches_refuse_symlinks_skip_unchanged_rewrite_invalidate_and_register_census() {
        let root = std::env::temp_dir().join(format!("fleet-activity-qc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let chat_dir = root.join("chat");
        std::fs::create_dir_all(&chat_dir).unwrap();

        // 1. Symlinked .roster.json must be refused (never followed or cached).
        let target_roster = root.join("real-roster.json");
        std::fs::write(&target_roster, r#"{"seat-a": {"attendance": {}}}"#).unwrap();
        let roster_path = chat_dir.join(".roster.json");
        std::os::unix::fs::symlink(&target_roster, &roster_path).unwrap();
        let (seats, why) = roster_seats(&chat_dir);
        assert!(seats.is_empty() && why.is_some(), "symlinked roster must be refused: {seats:?} {why:?}");
        std::fs::remove_file(&roster_path).unwrap();

        // 2. Corrupt settled .roster.json must never be negative-cached.
        std::fs::write(&roster_path, b"not-json").unwrap();
        {
            let _clk = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(5));
            let (seats_bad, why_bad) = roster_seats(&chat_dir);
            assert!(seats_bad.is_empty() && why_bad.is_some(), "corrupt roster must report unread");
            let stamp_bad = crate::statkey::settled(&roster_path).expect("corrupt roster settled");
            assert!(
                roster_hold().get(&roster_path, stamp_bad, true).is_none(),
                "unreadable/corrupt roster must never be negative-cached"
            );
        }
        std::fs::write(&roster_path, r#"{"seat-a": {"attendance": {}}}"#).unwrap();
        {
            let _clk = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(5));
            let (seats_ok, why_ok) = roster_seats(&chat_dir);
            assert!(why_ok.is_none() && seats_ok.contains("seat-a"), "valid roster must load cleanly");
        }

        // 3. Warm unchanged refresh must not rewrite activity-cache.json on disk.
        let now = UtcTimestamp::now().unwrap().as_unix_f64();
        let cur = (now as i64) / BUCKET_S * BUCKET_S;
        let row = format!(
            "{}\n",
            json!({"from": "seat-a", "id": "r1", "text": "cargo test rust port", "ts": iso_of(cur - 60)})
        );
        std::fs::write(chat_dir.join("ops.jsonl"), row).unwrap();
        let settings = crate::settings::Settings::new(&root);
        let cache = cache_path(&chat_dir);
        let first = refresh(&chat_dir, &settings, &cache).expect("cold refresh");
        let meta1 = std::fs::symlink_metadata(&cache).expect("cache written on cold refresh");
        let second = refresh(&chat_dir, &settings, &cache).expect("warm unchanged refresh");
        let meta2 = std::fs::symlink_metadata(&cache).expect("cache still present");
        assert_eq!(
            (meta1.ino(), meta1.mtime(), meta1.mtime_nsec()),
            (meta2.ino(), meta2.mtime(), meta2.mtime_nsec()),
            "warm unchanged refresh must not rewrite activity-cache.json"
        );
        assert_eq!(first["grid"], second["grid"]);

        // 4. External atomic replacement inside the 2s racy window must invalidate write-through cache immediately.
        let mut ext = ActivityCache { version: VERSION, bucket_s: BUCKET_S, ..Default::default() };
        ext.ids.insert("external-marker".to_owned(), cur);
        let ext_bytes = serde_json::to_vec(&ext).unwrap();
        replace_atomic_ino(&cache, &ext_bytes, ReplaceOptions { mode: 0o600 }).unwrap();
        let (loaded, cold) = ActivityCache::load(&cache);
        assert!(!cold && loaded.ids.contains_key("external-marker"), "external atomic replace inside racy window must miss wt cache");

        // 5. Symlinked activity-cache.json must be refused (treated as cold).
        let ext_file = root.join("other-cache.json");
        std::fs::write(&ext_file, &ext_bytes).unwrap();
        std::fs::remove_file(&cache).unwrap();
        std::os::unix::fs::symlink(&ext_file, &cache).unwrap();
        let (sym_loaded, sym_cold) = ActivityCache::load(&cache);
        assert!(sym_cold && !sym_loaded.ids.contains_key("external-marker"), "symlinked cache must fail closed to cold");

        // 6. Both activity stat caches must appear in fleetd_chat::heap_census() with explicit bounds.
        let readings = crate::heap_census();
        for want in ["chat.activity.roster", "chat.activity.cache"] {
            let r = readings
                .iter()
                .find(|r| r.owner == want)
                .unwrap_or_else(|| panic!("missing {want} in heap_census: {readings:?}"));
            assert!(r.bound.is_some(), "{want} must report an explicit bound: {r:?}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The port matches the Python reader it replaces: the same fixture chat store, run through `activity.py` and
    /// through [`refresh`], draws the same grid. This is the parity the whole port stands on.
    #[test]
    fn the_reader_matches_the_python_reader() {
        // The external Python reference script is opt-in via env so no absolute or host-specific path is committed.
        let Some(script) = std::env::var_os("FLEET_ACTIVITY_PY").map(PathBuf::from).filter(|p| p.exists()) else {
            return;
        };
        let root = std::env::temp_dir().join(format!("fleet-activity-parity-{}", std::process::id()));
        std::fs::remove_dir_all(&root).ok();
        std::fs::create_dir_all(root.join("chat/dm")).unwrap();
        // A roster of two seats, plus the extra seat.
        std::fs::write(root.join("chat/.roster.json"),
            r#"{"seat-a": {"attendance": {}}, "seat-b": {"attendance": {}}}"#).unwrap();
        let now = UtcTimestamp::now().map(|t| t.as_unix_f64()).unwrap_or(0.0) as i64;
        let ts = |off: i64| iso_of(now - off);
        let row = |from: &str, id: &str, text: &str, off: i64| {
            let mut s = String::from("{\"from\": \"");
            s.push_str(from);
            s.push_str("\", \"id\": \"");
            s.push_str(id);
            s.push_str("\", \"text\": \"");
            s.push_str(text);
            s.push_str("\", \"ts\": \"");
            s.push_str(&ts(off));
            s.push_str("\"}\n");
            s
        };
        let mut room = String::new();
        room += &row("seat-a", "a1", "the rust port, cargo test, parity check", 3600);
        room += &row("seat-a", "a2", "this red on main, it used to work, re-broke at the reboot", 1800);
        room += &row("seat-b", "b1", "hello there, dispatch the next seat", 900);
        room += &row("keeper", "s1", "the train landed", 600);
        std::fs::write(root.join("chat/ops.jsonl"), room).unwrap();
        std::fs::write(root.join("chat/dm/seat-a.jsonl"),
            row("seat-a", "d1", "ack, the queue is next", 300).as_str()).unwrap();

        // Run the Python reader against this fixture: copy the script, point its CHAT/OUT/CACHE at the fixture.
        let py = std::fs::read_to_string(script).unwrap();
        let py = py.replace("CHAT = \"/dev/shm/fleet-chat\"",
            &format!("CHAT = \"{}\"", root.join("chat").to_string_lossy().replace('\\', "\\\\")));
        let py = py.replace("OUT = os.path.join(HERE, \"activity.json\")",
            &format!("OUT = \"{}\"", root.join("activity.json").to_string_lossy().replace('\\', "\\\\")));
        let py = py.replace("CACHE = os.path.join(HERE, \"activity-cache.json\")",
            &format!("CACHE = \"{}\"", root.join("activity-cache.json").to_string_lossy().replace('\\', "\\\\")));
        std::fs::write(root.join("activity.py"), &py).unwrap();
        let out = std::process::Command::new("python3")
            .arg(root.join("activity.py"))
            .output()
            .expect("python3 runs the reader");
        assert!(out.status.success(), "the Python reader ran: {}", String::from_utf8_lossy(&out.stderr));

        // Run the Rust reader on the same fixture (no settings.json beside it: every owner-named list is empty).
        let cache_path = root.join("rust-cache.json");
        let settings = crate::settings::Settings::new(&root);
        let doc = refresh(&root.join("chat"), &settings, &cache_path).expect("the Rust reader runs");

        // Compare the grid: the same seats, the same per-bucket category indices.
        let py_doc: Value = serde_json::from_slice(&std::fs::read(root.join("activity.json")).unwrap()).unwrap();
        let py_grid = py_doc.get("grid").and_then(Value::as_object).expect("the Python doc has a grid");
        let rust_grid = doc.get("grid").and_then(Value::as_object).expect("the Rust doc has a grid");
        assert_eq!(py_grid.len(), rust_grid.len(), "the same seats are drawn: py {:?} rust {:?}",
            py_grid.keys().collect::<Vec<_>>(), rust_grid.keys().collect::<Vec<_>>());
        for (seat, py_row) in py_grid {
            let rust_row = rust_grid.get(seat).and_then(Value::as_array)
                .unwrap_or_else(|| panic!("the seat {seat} is drawn by both"));
            let py_row = py_row.as_array().unwrap();
            // Compare only the buckets both draw (the window edges can differ by a bucket as the clocks tick).
            let n = py_row.len().min(rust_row.len());
            for i in 0..n {
                assert_eq!(py_row[i], rust_row[i], "seat {seat} bucket {i} matches the Python reader");
            }
        }
        std::fs::remove_dir_all(&root).ok();
    }
}