//! Bounded typed readers over the files neighbouring duties own.

use crate::byte_cache::ByteCache;
use crate::registry::{Page, SourceKind};
use crate::roster::epoch_secs;
use crate::settings::ConsoleSettings;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use fleetd_infra::crypto::blake2b_hex;
use fleetd_infra::fs::{open_no_follow, HeldDirectory};
use fleetd_infra::json::encode_compact_sorted;
use fleetd_infra::time::UtcTimestamp;
use fleetd_seats::identity::{by_name, parse_face_rows};
use std::collections::BTreeMap;

/// The reason of an agent added and never started. Its own page links to a step instead where one is shown (crate::http).
pub(crate) fn never_started_reason(seat: &str) -> String { format!("Added and never started. `fleet seat spawn {seat}` starts it.") }
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
#[cfg(test)]
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReadLimits {
    pub max_json_document_bytes: usize,
    pub max_log_read_bytes: usize,
    pub max_log_rows: usize,
    pub lands_shown: usize,
    pub max_directory_records: usize,
    pub events_tail_bytes: usize,
    pub signing_rows_shown: usize,
    pub signing_seats_ttl_ms: u64,
    pub morning_trend_file: String,
}

impl ReadLimits {
    pub fn from_settings(settings: &ConsoleSettings) -> Self {
        let ttl_ms = if settings.signing_seats_ttl_s.is_finite() && settings.signing_seats_ttl_s > 0.0 {
            (settings.signing_seats_ttl_s * 1000.0).min(u64::MAX as f64).round() as u64
        } else {
            0
        };
        Self {
            max_json_document_bytes: settings.max_json_document_bytes,
            max_log_read_bytes: settings.max_log_read_bytes,
            max_log_rows: settings.max_log_rows,
            lands_shown: settings.lands_shown,
            max_directory_records: settings.max_directory_records,
            events_tail_bytes: settings.events_tail_bytes,
            signing_rows_shown: settings.signing_rows_shown,
            signing_seats_ttl_ms: ttl_ms,
            morning_trend_file: settings.morning_trend_file.clone(),
        }
    }
}

/// Seat notary reader callback bound from `fleetd-front` (`NotaryDuty`), returning `/signing`'s `seats` document.
pub type SigningSeats = Arc<dyn Fn() -> Value + Send + Sync>;

/// Single seat-notary entry reader callback bound from `fleetd-front` (`NotaryDuty`), serving `/signing?entry=SEAT:SEQ`.
pub type SigningEntry = Arc<dyn Fn(&str, u64) -> Value + Send + Sync>;

/// Fresh `fab capacity --json` reader callback bound from `fleetd-front` (`fleetd-bones`'s `stack-fab` look),
/// returning `Some(doc)` when the resident already holds a fresh reading for `argv` so `/nodes` and
/// `/supply` avoid spawning duplicate `fab capacity --json` subprocesses.
pub type FabCapacity = Arc<dyn Fn(&[String]) -> Option<Value> + Send + Sync>;

#[derive(Clone)]
struct FabCapacityReader(FabCapacity);

impl std::fmt::Debug for FabCapacityReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FabCapacityReader(..)")
    }
}

#[derive(Clone)]
struct SigningSeatsReader(SigningSeats);

impl std::fmt::Debug for SigningSeatsReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SigningSeatsReader(..)")
    }
}

#[derive(Clone)]
struct SigningEntryReader(SigningEntry);

impl std::fmt::Debug for SigningEntryReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SigningEntryReader(..)")
    }
}

#[derive(Clone)]
struct FollowRowsReader(crate::home_work::TaskRows);

impl std::fmt::Debug for FollowRowsReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FollowRowsReader(..)")
    }
}

#[derive(Clone, Debug)]
pub struct BackingStore {
    root: PathBuf,
    global_root: Option<PathBuf>,
    limits: ReadLimits,
    follow: Arc<Mutex<crate::estate_readers::FollowCache>>,
    follow_fill: Arc<Mutex<()>>,
    follow_rows: Option<FollowRowsReader>,
    signing_seats: Option<SigningSeatsReader>,
    signing_entry: Option<SigningEntryReader>,
    fab_capacity: Option<FabCapacityReader>,
    signing_seats_cache: Arc<Mutex<Option<(std::time::Instant, Value)>>>,
    signing_seats_cold_lock: Arc<Mutex<()>>,
    signing_seats_refreshing: Arc<AtomicBool>,
    /// The front's map index behind `/map` and Home's Map tile (crate::map_page), bound by `Console::with_map`.
    map: Option<Arc<crate::map_page::MapReader>>,
    settings: ConsoleSettings,
}

#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
pub struct SourceReport {
    pub name: String,
    pub path: String,
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    pub bounded: bool,
    pub bytes_read: u64,
}

impl SourceReport {
    pub fn ready(name: &str, path: &Path, bounded: bool, bytes_read: u64) -> Self {
        Self {
            name: name.to_owned(),
            path: path.display().to_string(),
            state: "ok".into(),
            why: None,
            bounded,
            bytes_read,
        }
    }

    pub fn unknown(name: &str, path: &Path, bounded: bool, why: impl Into<String>) -> Self {
        Self {
            name: name.to_owned(),
            path: path.display().to_string(),
            state: "unknown".into(),
            why: Some(why.into()),
            bounded,
            bytes_read: 0,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PageData {
    pub state: String,
    pub sources: Vec<SourceReport>,
    #[serde(default, flatten)]
    pub facts: Map<String, Value>,
}

impl PageData {
    pub fn unknown(report: SourceReport) -> Self {
        let mut facts = Map::new();
        facts.insert("document".into(), Value::Null);
        Self {
            state: "unknown".into(),
            sources: vec![report],
            facts,
        }
    }

    /// Whether this read found nothing at all: every source is absent, or its record list is empty. Looking again costs
    /// next to nothing, so a person's visit is never served such an answer from the hold (a gauge's draw is, as any other).
    pub(crate) fn found_nothing(&self) -> bool {
        let absent = ReadError::NotFound.to_string();
        let no_source = !self.sources.is_empty() && self.sources.iter().all(|s| s.state == "unknown" && s.why.as_deref() == Some(absent.as_str()));
        // Not read yet is no answer either: the next draw asks again.
        let not_yet = self.facts.get("lands").is_some_and(|l| l["pending"] == true)
            || self.sources.iter().any(|s| s.why.as_deref() == Some(crate::engine_lands::STILL_READING));
        no_source || not_yet || self.facts.get("records").and_then(Value::as_array).is_some_and(Vec::is_empty)
    }

    pub fn ready(reports: Vec<SourceReport>, facts: Map<String, Value>) -> Self {
        let state = if reports.iter().any(|report| report.state == "ok") {
            "ok"
        } else {
            "unknown"
        };
        Self {
            state: state.into(),
            sources: reports,
            facts,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) enum ReadError {
    NotFound,
    TooLarge,
    Shape(String),
    Io(String),
}

impl std::fmt::Display for ReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound => write!(f, "not found"),
            Self::TooLarge => write!(f, "source exceeds the configured byte bound"),
            Self::Shape(why) => write!(f, "shape unreadable: {why}"),
            Self::Io(why) => write!(f, "read failed: {why}"),
        }
    }
}

/// Seat records as read: each file's stem and its document.
type NamedRecords = Vec<(String, Map<String, Value>)>;

impl BackingStore {
    pub fn new(root: impl Into<PathBuf>, limits: ReadLimits) -> Self {
        Self {
            root: root.into(),
            global_root: None,
            limits,
            follow: Arc::new(Mutex::new(Default::default())),
            follow_fill: Arc::new(Mutex::new(())),
            follow_rows: None,
            signing_seats: None,
            signing_entry: None,
            fab_capacity: None,
            signing_seats_cache: Arc::new(Mutex::new(None)),
            signing_seats_cold_lock: Arc::new(Mutex::new(())),
            signing_seats_refreshing: Arc::new(AtomicBool::new(false)),
            map: None,
            settings: ConsoleSettings::default(),
        }
    }

    pub fn with_global_root(mut self, global: impl Into<PathBuf>) -> Self {
        self.global_root = Some(global.into());
        self
    }

    /// Bind the console's own settings, so a reader whose count is the owner's day reads its zone from them.
    pub fn with_settings(mut self, settings: ConsoleSettings) -> Self {
        self.settings = settings;
        self
    }

    pub(crate) fn settings(&self) -> &ConsoleSettings {
        &self.settings
    }

    /// Bind the front's map index (duty 1's `fleet map` index) to `/map` and Home's Map tile.
    pub(crate) fn with_map(mut self, reader: Arc<crate::map_page::MapReader>) -> Self {
        self.map = Some(reader);
        self
    }

    pub fn with_follow_rows(mut self, rows: crate::home_work::TaskRows) -> Self {
        self.follow_rows = Some(FollowRowsReader(rows));
        self
    }

    /// Bind a seat notary reader (`fleetd-front`'s `NotaryDuty`) so `/signing`, `/seats` and `/health`
    /// serve live seat notary status and cards.
    pub fn with_signing_seats(mut self, reader: SigningSeats) -> Self {
        self.signing_seats = Some(SigningSeatsReader(reader));
        self
    }

    /// Bind a single seat-notary entry reader (`fleetd-front`'s `NotaryDuty`) so `/signing?entry=SEAT:SEQ`
    /// serves the requested signed entry directly.
    pub fn with_signing_entry(mut self, reader: SigningEntry) -> Self {
        self.signing_entry = Some(SigningEntryReader(reader));
        self
    }

    /// Bind a fresh in-process `fab capacity --json` reader (from `fleetd-bones`'s `stack-fab` look)
    /// so `/nodes` and `/supply` reuse the resident's reading instead of spawning `fab` again.
    pub fn with_fab_capacity(mut self, reader: FabCapacity) -> Self {
        self.fab_capacity = Some(FabCapacityReader(reader));
        self
    }

    pub(crate) fn read_fab_capacity_if_bound(&self, argv: &[String]) -> Option<Value> {
        self.fab_capacity.as_ref().and_then(|r| (r.0)(argv))
    }

    pub(crate) fn read_signing_entry_if_bound(&self, seat: &str, seq: u64) -> Option<Value> {
        self.signing_entry.as_ref().map(|r| (r.0)(seat, seq))
    }

    /// The seat notary doc, held `signing_seats_ttl_ms`. A stale doc is served while one background refresh
    /// rewrites it: the reader calls the witness over SSH (about 3 s on the live hub), so the request thread must
    /// not wait on it once a doc is held; only a reader with nothing held reads synchronously.
    fn read_signing_seats(&self) -> Value {
        let Some(reader) = &self.signing_seats else {
            return signing_seats_divergence();
        };
        let ttl_ms = self.limits.signing_seats_ttl_ms;
        if ttl_ms == 0 {
            return (reader.0)();
        }
        let max_age = std::time::Duration::from_millis(ttl_ms);
        let held = self.signing_seats_cache.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(|(at, doc)| (at.elapsed() < max_age, doc.clone()));
        match held {
            Some((true, doc)) => doc,
            Some((false, doc)) => {
                self.kick_signing_seats_refresh(reader);
                doc
            }
            None => {
                let _flight = self.signing_seats_cold_lock.lock().unwrap_or_else(|e| e.into_inner());
                if let Some((_, doc)) = self.signing_seats_cache.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                    return doc.clone();
                }
                let doc = (reader.0)();
                *self.signing_seats_cache.lock().unwrap_or_else(|e| e.into_inner()) = Some((std::time::Instant::now(), doc.clone()));
                doc
            }
        }
    }

    /// Whether a seat notary reader is bound at all.
    pub(crate) fn signing_seats_bound(&self) -> bool {
        self.signing_seats.is_some()
    }

    /// The held seat notary doc at any age, fresh or stale, without the wait: one background refresh is kicked when it is stale or absent, and `None` comes back only while nothing is held yet.
    pub(crate) fn held_signing_seats(&self) -> Option<Value> {
        let reader = self.signing_seats.as_ref()?;
        if self.limits.signing_seats_ttl_ms == 0 {
            return Some((reader.0)());
        }
        let max_age = std::time::Duration::from_millis(self.limits.signing_seats_ttl_ms);
        let held = self.signing_seats_cache.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(|(at, doc)| (at.elapsed() < max_age, doc.clone()));
        match held {
            Some((fresh, doc)) => {
                if !fresh {
                    self.kick_signing_seats_refresh(reader);
                }
                Some(doc)
            }
            None => {
                self.kick_signing_seats_refresh(reader);
                None
            }
        }
    }

    /// One background refresh of the seat notary doc, however stale or absent the held one is.
    fn kick_signing_seats_refresh(&self, reader: &SigningSeatsReader) {
        // Clear the flag however the refresh ends, so a panicking reader never freezes the held doc stale.
        if self.signing_seats_refreshing.swap(true, Ordering::SeqCst) {
            return;
        }
        let ttl_ms = self.limits.signing_seats_ttl_ms;
        let (reader, cache, flag, cold) = (
            Arc::clone(&reader.0),
            Arc::clone(&self.signing_seats_cache),
            Arc::clone(&self.signing_seats_refreshing),
            Arc::clone(&self.signing_seats_cold_lock),
        );
        let spawned = std::thread::Builder::new().name("signing-seats-refresh".into()).spawn(move || {
            struct Clear(Arc<AtomicBool>);
            impl Drop for Clear {
                fn drop(&mut self) { self.0.store(false, Ordering::SeqCst); }
            }
            let _clear = Clear(flag);
            let _flight = cold.lock().unwrap_or_else(|e| e.into_inner());
            let warm = cache
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .is_some_and(|(at, _)| std::time::Duration::from_millis(ttl_ms) > at.elapsed());
            if warm {
                return;
            }
            let fresh = fleetd_infra::dutyio::fold("signing-seats-refresh", || reader());
            *cache.lock().unwrap_or_else(|e| e.into_inner()) = Some((std::time::Instant::now(), fresh));
        });
        if spawned.is_err() {
            self.signing_seats_refreshing.store(false, Ordering::SeqCst);
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub(crate) fn limits(&self) -> &ReadLimits { &self.limits }
    pub(crate) fn follow_cache(&self) -> &Mutex<crate::estate_readers::FollowCache> { &self.follow }
    pub(crate) fn follow_fill(&self) -> &Mutex<()> { &self.follow_fill }
    pub(crate) fn follow_rows(&self) -> Option<&crate::home_work::TaskRows> {
        self.follow_rows.as_ref().map(|r| &r.0)
    }

    pub(crate) fn global_dir(&self) -> PathBuf {
        if let Some(g) = &self.global_root {
            return g.clone();
        }
        let child = self.root.join("_global");
        if child.exists() {
            return child;
        }
        if let Some(parent) = self.root.parent() {
            if parent.file_name().and_then(|n| n.to_str()) == Some("_global") {
                return parent.to_path_buf();
            }
        }
        child
    }

    pub(crate) fn global_path(&self, name: &str) -> PathBuf {
        self.global_dir().join(name)
    }

    pub(crate) fn run_path(&self, name: &str) -> PathBuf {
        self.root.join("run").join(name)
    }

    pub(crate) fn user_home(&self) -> Option<PathBuf> {
        let g = self.global_dir();
        if g.file_name().and_then(|n| n.to_str()) != Some("_global") {
            return None;
        }
        let fleet = g.parent()?;
        fleet.parent().map(Path::to_path_buf)
    }

    pub(crate) fn user_cache_fleet(&self) -> Option<PathBuf> {
        self.user_home().map(|h| h.join(".cache/fleet"))
    }

    pub fn read_page(&self, page: &Page, query: &Map<String, Value>) -> PageData {
        // The console's own settings, for the one reader that names a count in the owner's day.
        let settings = &self.settings;
        match page.source {
            // Home and Work have no file of their own: the console reads them through its bound readers
            // (crate::home_work), and a store asked for them directly says so.
            SourceKind::Aggregate | SourceKind::TaskFold => PageData::unknown(SourceReport::unknown(
                page.key,
                &self.root,
                true,
                "read through the console's bound readers (home_work), never a file of its own",
            )),
            // On You counts his cards by their last row, which only the console's bound store holds (crate::decisions).
            SourceKind::DecisionQueue => PageData::unknown(SourceReport::unknown(
                page.key,
                &self.root,
                true,
                "read through the console's bound store of cards (crate::decisions), never a file of its own",
            )),
            SourceKind::Activity => PageData::unknown(SourceReport::unknown(
                page.key,
                &self.root,
                true,
                "read through the chat store's activity reader (crate::activity_page), never a file of its own",
            )),
            SourceKind::DueTruth => PageData::unknown(SourceReport::unknown(
                page.key,
                &self.root,
                true,
                "read through the console's bound stamped-row reader (crate::due_truth), never a file of its own",
            )),
            // The chat page reads duty 9's store through chat::ChatPage, bound by the composition; a console without it
            // says so rather than reading a room file of its own.
            SourceKind::ChatLog => PageData::unknown(SourceReport::unknown(
                "chat store",
                &self.root.join("chat"),
                true,
                "the chat store is not bound to this console",
            )),
            SourceKind::SeatRecords | SourceKind::RosterRecords => self.read_seats(),
            // Duty 10's board, read through the front's op (crate::live::capacity); the seat records carry no running, cap or
            // room, and reading them drew every row "?".
            SourceKind::Capacity => PageData::unknown(SourceReport::unknown(
                "capacity board",
                Path::new("<in-process>"),
                true,
                "the board that shares out helpers is not connected to this console",
            )),
            SourceKind::Burndown => self.read_document_page("burndown", self.global("burndown.json")),
            SourceKind::ProjectRegistry => {
                self.read_document_page("project registry", self.global("registry.json"))
            }
            SourceKind::LaneRegistry => {
                self.read_document_page("lane registry", self.global("registry.json"))
            }
            SourceKind::Vitals => self.read_document_page("vitals", self.run("vitals.json")),
            SourceKind::SettingsFold => {
                self.read_document_page("settings fold", self.root.join("settings/fold.json"))
            }
            SourceKind::Features => self.read_features(),
            SourceKind::Experts => self.read_directory_page("experts", &self.root.join("experts")),
            SourceKind::Nodes => self.read_document_page("node capacity", self.global("capacity.json")),
            SourceKind::Actuators => self.read_document_page("actuators", self.global("actuators.json")),
            SourceKind::Plan => self.read_document_page("planner read-out", self.global("plan.json")),
            SourceKind::Health => PageData::unknown(SourceReport::unknown(
                "front in-memory gauges",
                Path::new("<in-memory>"),
                true,
                "front gauges are not bound to this console",
            )),
            SourceKind::Quota => self.read_document_page("accounts", self.global("accounts.json")),
            SourceKind::Sessions => {
                self.read_document_page("session catalog", self.global("session-catalog.json"))
            }
            SourceKind::Fire => self.read_document_page("fire record", self.run("fire-record.json")),
            SourceKind::Configs => self.read_document_page("configs", self.global("configs.json")),
            // The front's one map index, the reader `fleet map` answers from (crate::map_page), never a file of its own.
            SourceKind::AgentMap => crate::map_page::read(self.map.as_deref(), query),
            SourceKind::Models => self.read_document_page("models", self.global("models.json")),
            SourceKind::MorningLog => self.read_jsonl_page("morning satisfaction", self.morning_trend_path()),
            SourceKind::Landed => self.read_jsonl_page("land ledger", self.global("lands.jsonl")),
            SourceKind::Signing => self.read_signing_with_query(query),
            // The Rainbow Compact's read: the weekly friction census `fleet friction --days 7 --json`
            // with the three counts beside it, the console's own settings naming the
            // owner's day. `settings` is what `read_page` hands every reader that needs one.
            SourceKind::RainbowCompact => crate::estate_readers::read_compact(self, settings, None),
            SourceKind::Climbs => crate::climbs_page::read(self),
            SourceKind::Guards => crate::estate_readers::read_guards(self, None, None, None),
        }
    }

    /// `/signing?part=receipts`: the receipts fab keeps for its jobs, which nothing hands this console.
    pub fn read_signing_receipts(&self) -> PageData {
        let mut data = PageData::unknown(SourceReport::unknown(
            "fab receipts",
            Path::new("records.list"),
            true,
            "not connected: fleet cannot show the receipts fab keeps yet",
        ));
        data.facts.insert("part".into(), Value::String("receipts".into()));
        data.facts.insert("rows".into(), Value::Null);
        data
    }

    fn global(&self, name: &str) -> PathBuf {
        self.global_path(name)
    }

    fn run(&self, name: &str) -> PathBuf {
        self.run_path(name)
    }

    fn morning_trend_path(&self) -> PathBuf {
        let template = &self.limits.morning_trend_file;
        let gdir = self.global_dir();
        let global_str = gdir.display().to_string();
        let fleet_str = gdir.parent().unwrap_or(&self.root).display().to_string();
        let resolved = template
            .replace("{global}", &global_str)
            .replace("{fleet}", &fleet_str);
        let candidate = PathBuf::from(&resolved);
        if candidate.exists() {
            candidate
        } else {
            self.global("morning-satisfaction.jsonl")
        }
    }

    fn read_seats(&self) -> PageData {
        self.read_seats_stated(None)
    }

    /// The seat records under `<root>/seats`, each named by its own `seat` or else its file's stem, and, when `walk` is
    /// bound, each stated by it (`state`, `reason`) over the record as it reads, never over a field the record carries.
    pub fn read_seats_stated(&self, walk: Option<&dyn crate::seat_walk::SeatWalk>) -> PageData {
        self.read_seats_with_walk(walk).0
    }

    /// The seat records' folder, read. A folder nobody has made yet in a state root that is there is no seat added so
    /// far, which is none and no failed read. Where a claims book stands agents have worked here, so their folder is
    /// lost, not missing; that and every other failure is a failed read.
    fn seat_records(&self) -> Result<(NamedRecords, u64), ReadError> {
        match read_json_dir_named::<Map<String, Value>>(&self.root.join("seats"), self.limits.max_directory_records, self.limits.max_json_document_bytes) {
            Err(ReadError::NotFound) if self.root.is_dir() && matches!(self.root.join("seats").symlink_metadata(), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
                && crate::estate_readers::live_claims(self, crate::cache::now_unix_s()).is_err_and(|why| why == crate::estate_readers::NO_CLAIMS_BOOK) => {
                Ok((Vec::new(), 0))
            }
            read => read,
        }
    }

    /// Read seats still running on an older Orca daemon/terminal-host for the `/health` page.
    pub fn read_old_orca_daemons(&self, walk: &dyn crate::seat_walk::SeatWalk) -> Option<Value> {
        let Ok((named, _)) = self.seat_records() else {
            return None;
        };
        let records: Vec<(String, Map<String, Value>)> = named
            .into_iter()
            .map(|(stem, map)| {
                let seat = map.get("seat").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or(&stem).to_owned();
                (seat, map)
            })
            .collect();
        walk.old_orca_daemon_seats(&records, fleetd_seats::record::now_epoch())
    }

    /// Same as [`Self::read_seats_stated`], also returning the walk's process census when walked so `/team` and `/roster`
    /// reuse the exact same walk without walking `/proc` twice.
    pub(crate) fn read_seats_with_walk(
        &self,
        walk: Option<&dyn crate::seat_walk::SeatWalk>,
    ) -> (PageData, Option<fleetd_seats::census::Census>) {
        let path = self.root.join("seats");
        match self.seat_records() {
            Ok((named, bytes)) => {
                // A stub a read imported from a renamed seat's old folder is no seat of its own: every register read drops
                // it (Register::renamed_stub), so this one does, or the former name lists as a Crashed seat of its own.
                let named = match walk.and_then(|walk| walk.global_dir()) {
                    Some(global) => {
                        let register = fleetd_seats::record::Register::new(&path, global.join("seats")).with_global_dir(global);
                        named.into_iter().filter(|(stem, map)| !register.renamed_stub(stem, map)).collect()
                    }
                    None => named,
                };
                let stems: Vec<String> = named.iter().map(|(stem, _)| stem.clone()).collect();
                let named: Vec<(String, Map<String, Value>)> = named
                    .into_iter()
                    .map(|(stem, map)| {
                        let seat = map.get("seat").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or(&stem).to_owned();
                        (seat, map)
                    })
                    .collect();
                // No seat, no walk: a new install has an empty seats folder, and reading every process for it finds nothing.
                let walked = walk.filter(|_| !named.is_empty()).map(|walk| crate::seat_walk::coalesced_walk(&self.root, walk, &named));
                // The walk's own books (crate::seat_card): each row's nine trait badges, and a stopped test seat past its
                // end date archived where the gatherer reads it.
                let books = walk.and_then(|walk| walk.global_dir()).map(|global| {
                    (global, read_face_book(global, self.limits.max_json_document_bytes), fleetd_seats::record::now_epoch())
                });
                let show_claimed_faces = walk.is_none_or(|walk| walk.show_claimed_faces());
                // The board's version sensor (crate::seat_walk::versions): each seat's harness badge, and the Orca line.
                let versions = match (&books, walk) {
                    (Some((_, _, now)), Some(walk)) => walk.versions(*now).map(|v| (v, *now)),
                    _ => None,
                };
                let shared_culture = books.as_ref().map(|(global, _, _)| {
                    let walked_culture = walked.as_ref().and_then(|w| w.culture.clone()).unwrap_or_default();
                    let hub = global.join("skills-hub");
                    let snap = crate::seat_culture::HubSnapshot::load(&hub);
                    let culture = crate::seat_culture::Culture {
                        vendor_words: walked_culture.vendor_words,
                        user_home: walked_culture.user_home,
                        hub: Some(hub),
                        assistant_on_path: walked_culture.assistant_on_path,
                        assistant_name: walked_culture.assistant_name,
                        hook_rows: Some(std::sync::Arc::new(fleetd_seats::seathooks::HookRows::of_estate(global))),
                        guides: walked_culture.guides,
                        names: Some(std::sync::Arc::new(
                            fleetd_seats::record::judge_names(global, named.iter().map(|(seat, map)| (seat.as_str(), Ok(Some(map)))))
                                .into_iter().map(|row| (row.seat.clone(), row)).collect(),
                        )),
                    };
                    (culture, snap)
                });
                let shared_carry = books.as_ref().map(|(global, _, now)| {
                    crate::seat_card::CarrySnapshot::load(&self.root, global, self.limits.max_json_document_bytes, *now)
                });
                // Each seat's land share over the window (crate::land_share), read once for every row from the ledger
                // Landed reads; a seat with no decided ticket carries no field.
                let lands = crate::land_share::read_shares(self);
                let teams = books.as_ref().map(|(global, _, _)| team_projects(global)).unwrap_or_default();
                if let Some(global) = books.as_ref().map(|(global, _, _)| *global).or(self.global_root.as_deref()) {
                    let mut homes: Vec<PathBuf> = Vec::new();
                    let mut seen = std::collections::HashSet::new();
                    for (i, (_, map)) in named.iter().enumerate() {
                        let dead = walked.as_ref().and_then(|w| w.states.get(i)).is_some_and(|(state, _)| {
                            ["gone", "archived", "retired"].into_iter().any(|d| state.eq_ignore_ascii_case(d))
                        });
                        if dead {
                            continue;
                        }
                        if let Some(path) = map.get("worktree").and_then(Value::as_str).filter(|p| !p.is_empty()) {
                            if seen.insert(path.to_owned()) {
                                homes.push(PathBuf::from(path));
                            }
                        }
                    }
                    fleetd_seats::seathome::warm_all(Some(global), &homes);
                }
                let mut rows = Vec::with_capacity(named.len());
                for (i, (seat, map)) in named.iter().enumerate() {
                    let mut row = match serde_json::from_value::<SeatRecord>(Value::Object(map.clone())) {
                        Ok(rec) => serde_json::to_value(rec).unwrap_or(Value::Null),
                        Err(err) => {
                            let why = format!("{}: {err}", path.join(format!("{seat}.json")).display());
                            return (PageData::unknown(SourceReport::unknown("seat records", &path, true, why)), None);
                        }
                    };
                    if let Some(obj) = row.as_object_mut() {
                        obj.insert("seat".into(), Value::String(seat.clone()));
                        obj.extend(fleetd_seats::seatwords::five_words(seat, map));
                        // Its record may name no project while a team lists it (`team set --add`, or opened in the checkout).
                        if map.get("project").and_then(Value::as_str).is_none_or(|p| p.trim().is_empty()) {
                            if let Some(Some(project)) = teams.get(&seat.to_ascii_lowercase()) { obj.insert("team_project".into(), project.as_str().into()); }
                        }
                        if !show_claimed_faces { obj.remove("face"); }
                        if let Ok((policy, shares)) = &lands {
                            if let Some(share) = shares.get(seat).filter(|s| s.decided() > 0) {
                                obj.insert("lands".into(), crate::land_share::card_field(Some(share), policy));
                            }
                        }
                        let mut walked_state: Option<String> = None;
                        if let Some((state, reason)) = walked.as_ref().and_then(|w| w.states.get(i)) {
                            let ended = books.as_ref().and_then(|(global, _, now)| crate::seat_card::archive_if_ended(global, seat, map, state, *now));
                            let (state, reason) = match ended {
                                Some(because) => ("Archived".to_owned(), because),
                                None => (state.clone(), reason.clone()),
                            };
                            walked_state = Some(state.clone());
                            let (state, reason) = if fleetd_seats::record::added_never_started(&state, map) {
                                let held = books.as_ref().and_then(|(global, _, now)| fleetd_seats::wake::policy::standing_rest(
                                    &fleetd_seats::wake::read::rest_record(global, seat), seat, *now, false, &fleetd_seats::wake::rest::owner_names(global),
                                ));
                                (fleetd_seats::state::NOT_STARTED.to_owned(), match held {
                                    Some(why) => format!("Added and never started. {why}"),
                                    None => never_started_reason(seat),
                                })
                            } else { (state, reason) };
                            obj.insert("state".into(), Value::String(state));
                            obj.insert("reason".into(), Value::String(reason));
                        }
                        if !obj.get("state").and_then(Value::as_str).is_some_and(|s| ["gone", "archived", "retired"].iter().any(|dead| s.eq_ignore_ascii_case(dead))) {
                            let global = books.as_ref().map(|(global, _, _)| *global).or(self.global_root.as_deref());
                            obj.insert("behind".into(), fleetd_seats::seathome::home_of(global, seat, map).behind.into());
                        }
                        if let Some((global, faces, _)) = &books {
                            let waiter = match walked.as_ref().and_then(|w| w.waiters.as_ref()) {
                                Some(map) => match map.get(seat) {
                                    Some(ids) if !ids.is_empty() => crate::seat_culture::WaiterState::Live(ids.clone()),
                                    _ => match walked
                                        .as_ref()
                                        .and_then(|w| w.census.as_ref())
                                        .and_then(|c| c.waiters_unproven.get(seat))
                                        .and_then(|v| v.first())
                                    {
                                        Some((pid, why)) => crate::seat_culture::WaiterState::Unproven(*pid, why.clone()),
                                        None => crate::seat_culture::WaiterState::None,
                                    },
                                },
                                None => crate::seat_culture::WaiterState::Unmeasured,
                            };
                            let (culture, hub_snap) = match &shared_culture {
                                Some((c, s)) => (c.clone(), s.as_ref()),
                                None => (crate::seat_culture::Culture::default(), None),
                            };
                            // One reading: `walked_state` is the state this row states, and it is what the waiter badge reads too.
                            let live = crate::seat_culture::Live { waiter, culture, max_bytes: self.limits.max_json_document_bytes };
                            let mut traits = crate::seat_card::traits_cached(
                                (seat, &stems[i], map),
                                (&self.root, global),
                                faces,
                                &live,
                                hub_snap,
                                shared_carry.as_ref(),
                                walked_state.as_deref(),
                            );
                            if let (Some(project), Some(badges)) = (obj.get("team_project").cloned(), traits.as_object_mut()) {
                                badges.insert("project".into(), crate::seat_card::badge("green", project.as_str().unwrap_or_default()));
                            }
                            if let (Some((v, now)), Some(badges)) = (&versions, traits.as_object_mut()) {
                                badges.insert("harness".into(), crate::seat_card::eval_harness(seat, v, *now));
                            }
                            if !show_claimed_faces {
                                if let Some(face) = traits.get_mut("face").filter(|face| face["color"] == "green") {
                                    face["detail"] = Value::String("face claimed".into());
                                }
                            }
                            obj.insert("traits".into(), traits);
                        }
                    }
                    rows.push(row);
                }
                let report = SourceReport::ready("seat records", &path, true, bytes);
                let mut facts = Map::new();
                facts.insert("count".into(), Value::from(rows.len()));
                facts.insert("compaction_check".into(), crate::seat_carry::daily_check(&self.root, self.limits.max_json_document_bytes));
                // Three looks missed: the watch over these signs (fleetd_seats::seatdots) stands still.
                if let Some((at, every)) = fleetd_seats::seatdots::looked(&self.global_dir()) {
                    if fleetd_seats::record::now_epoch() - at > 3.0 * every {
                        facts.insert("not_watched_since".into(), Value::from(at));
                    }
                }
                if let Err(why) = lands {
                    facts.insert("lands_error".into(), Value::String(why));
                }
                facts.insert("records".into(), Value::Array(rows));
                if let Some(orca) = versions.as_ref().and_then(|(v, _)| v.get("orca")) {
                    facts.insert("orca".into(), orca.clone());
                }
                if let Some((_, Faces::Ready(faces), _)) = books {
                    if show_claimed_faces {
                        let worn: Map<String, Value> = named.iter().filter_map(|(seat, _)| {
                            let face = faces.get(seat).filter(|face| !face.trim().is_empty())?;
                            Some((seat.clone(), Value::String(face.clone())))
                        }).collect();
                        if !worn.is_empty() { facts.insert("faces".into(), Value::Object(worn)); }
                    }
                }
                let census = if let Some(w) = walked {
                    match w.panes {
                        Some(Ok(n)) => {
                            facts.insert("panes".into(), Value::from(n));
                        }
                        Some(Err(why)) => {
                            facts.insert("pane_error".into(), Value::String(why));
                        }
                        None => {}
                    }
                    w.census
                } else {
                    None
                };
                (PageData::ready(vec![report], facts), census)
            }
            Err(why) => {
                let mut data = PageData::unknown(SourceReport::unknown(
                    "seat records",
                    &path,
                    true,
                    why.to_string(),
                ));
                data.facts.insert("records".into(), Value::Null);
                (data, None)
            }
        }
    }

    /// crate::sensors::agents over this estate.
    pub(crate) fn agents(&self) -> Option<Vec<crate::sensors::Agent>> { crate::sensors::agents(&self.root, &self.limits) }

    /// The agents' newest words on the seat records (crate::sensors::enrich_said).
    pub(crate) fn enrich_said(&self, data: &mut PageData, only: Option<&str>, known: bool) {
        if let Some(records) = data.facts.get_mut("records").and_then(Value::as_array_mut) {
            crate::sensors::enrich_said(records, &self.root, &self.global_dir(), &self.limits, only, known);
        }
    }

    /// A screen read off `seat`'s window, cleaned as its last words are (crate::sensors::screened).
    pub(crate) fn screened(&self, seat: &str, text: &str) -> Result<String, String> { crate::sensors::screened(seat, text, &self.root, &self.global_dir(), &self.limits) }

    /// The exchanges of the agent whose lane is open (crate::sensors::lane_said).
    pub(crate) fn lane_said(&self, seat: &str) -> Value { crate::sensors::lane_said(seat, &self.root, &self.global_dir(), &self.limits) }

    /// What each agent answered to the words he last typed to it (crate::sensors::answers).
    pub(crate) fn answers(&self, wrote: &std::collections::HashMap<String, crate::chat::Wrote>, days: f64) -> std::collections::HashMap<String, Value> { crate::sensors::answers(wrote, days, &self.root, &self.global_dir(), &self.limits) }

    /// The transcript behind an open lane, followed from `at` (crate::sensors::follow).
    pub(crate) fn follow(&self, lane: &str, at: u64) -> Option<crate::sensors::Follow> { crate::sensors::follow(lane, at, &self.root, &self.global_dir(), &self.limits) }

    /// What each of these agents last said has changed (crate::sensors::statuses).
    pub(crate) fn statuses(&self, seats: &[(&str, &str, &str)]) -> Vec<Value> { crate::sensors::statuses(seats, &self.root, &self.global_dir(), &self.limits) }

    pub(crate) fn read_signing_with_query(&self, query: &Map<String, Value>) -> PageData {
        let mut data = self.read_signing();
        if let Some(raw) = query.get("entry").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
            if let Some((seat, seq_str)) = raw.rsplit_once(':') {
                let valid_seat = !seat.is_empty()
                    && seat.len() <= 81
                    && seat.as_bytes()[0].is_ascii_alphanumeric()
                    && seat.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
                if valid_seat {
                    if let Ok(seq) = seq_str.parse::<u64>() {
                        if let Some(rec) = self.read_signing_entry_if_bound(seat, seq) {
                            data.facts.insert("record".into(), rec);
                        }
                    }
                }
            }
        }
        data
    }

    pub(crate) fn read_signing(&self) -> PageData {
        let chain_state = self.global(".state/attest-chain.jsonl");
        let chain_path = if chain_state.exists() {
            chain_state
        } else {
            self.global("attest-chain.jsonl")
        };
        let raw = match read_cached_bounded_bytes(&chain_path, self.limits.max_log_read_bytes) {
            Ok(bytes) => bytes,
            Err(why) => {
                let mut data = PageData::unknown(SourceReport::unknown(
                    "attestation chain",
                    &chain_path,
                    true,
                    why.to_string(),
                ));
                data.facts.insert("rows".into(), Value::Null);
                data.facts.insert("parts".into(), serde_json::json!(["receipts"]));
                let seats = self.read_signing_seats();
                if self.signing_seats.is_some() {
                    let seats_state = seats.get("state").and_then(Value::as_str).unwrap_or("unknown");
                    if seats_state == "ok" {
                        data.sources.push(SourceReport::ready("seat notary", &self.global("seats"), true, 0));
                        data.facts.insert(
                            "chain".into(),
                            serde_json::json!({"state": "UNKNOWN", "why": why.to_string(), "path": chain_path.display().to_string()}),
                        );
                        if let Some(now) = UtcTimestamp::now() {
                            data.facts.insert("read_at".into(), serde_json::json!(now.as_unix_f64()));
                        }
                        data.state = "ok".into();
                    } else {
                        let why_s = seats.get("why").and_then(Value::as_str).unwrap_or("seat notary unread");
                        data.sources.push(SourceReport::unknown("seat notary", &self.global("seats"), true, why_s));
                    }
                }
                data.facts.insert("seats".into(), seats);
                return data;
            }
        };
        let bytes_read = raw.len() as u64;
        let (tail_rows, chain_doc) =
            build_signing_chain_doc(&chain_path, &raw, self.limits.signing_rows_shown);
        let mut reports = vec![SourceReport::ready("attestation chain", &chain_path, true, bytes_read)];
        let mut facts = Map::new();
        facts.insert("rows".into(), Value::Array(tail_rows));
        facts.insert("parts".into(), serde_json::json!(["receipts"]));
        let seats = self.read_signing_seats();
        if self.signing_seats.is_some() {
            let seats_state = seats.get("state").and_then(Value::as_str).unwrap_or("unknown");
            reports.push(if seats_state == "ok" {
                SourceReport::ready("seat notary", &self.global("seats"), true, 0)
            } else {
                SourceReport::unknown(
                    "seat notary",
                    &self.global("seats"),
                    true,
                    seats.get("why").and_then(Value::as_str).unwrap_or("seat notary unread"),
                )
            });
        }
        facts.insert("seats".into(), seats);
        let Some(chain) = chain_doc else {
            return PageData::ready(reports, facts);
        };
        facts.insert("chain".into(), chain);

        let ev_state = self.global(".state/events.jsonl");
        let ev_path = if ev_state.exists() {
            ev_state
        } else {
            self.global("events.jsonl")
        };
        let (ev_doc, ev_report) = read_events_tail_doc(
            &ev_path,
            self.limits.events_tail_bytes,
            self.limits.signing_rows_shown,
        );
        if let Some(rep) = ev_report {
            reports.push(rep);
        }
        facts.insert("events".into(), ev_doc);
        if let Some(now) = UtcTimestamp::now() {
            facts.insert("read_at".into(), serde_json::json!(now.as_unix_f64()));
        }
        PageData::ready(reports, facts)
    }

    fn read_document_page(&self, name: &str, path: PathBuf) -> PageData {
        crate::estate_readers::read_document_named(self, name, path)
    }

    fn read_jsonl_page(&self, name: &str, path: PathBuf) -> PageData {
        crate::estate_readers::read_jsonl_named(self, name, path)
    }

    fn read_directory_page(&self, _name: &str, path: &Path) -> PageData {
        crate::estate_readers::read_experts(self, path)
    }

    fn read_features(&self) -> PageData {
        crate::estate_readers::read_features(self)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SeatRecord {
    #[serde(default)]
    pub seat: String,
    #[serde(default)]
    pub family: Option<String>,
    #[serde(default)]
    pub harness: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub project: Option<String>,
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub session: Option<String>,
    #[serde(default)]
    pub updated: Option<f64>,
    #[serde(default, flatten)]
    pub extra: Map<String, Value>,
}

/// A state file opened for reading without following a symlink at its last component, and only when it is a regular
/// file: a planted link or a FIFO is an unreadable source, never another file's bytes or a hung read.
pub(crate) fn open_read(path: &Path) -> std::io::Result<File> {
    let file = open_no_follow(path, OpenOptions::new().read(true), true)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a regular file"));
    }
    Ok(file)
}

/// Bounded, symlink-safe, racy-clean (2 s) stat-keyed cache for console backing reads
/// (`read_json_document`, `read_json_dir_named`, `read_bounded_text`, `read_jsonl_tail`,
/// `roster`, `seat_card`, `sensors`, `estate_readers`, and `owner_reads`). Sized to hold the live estate working set (seat records,
/// harness-sessions, fire trajectories, sensor ledgers, and loop tails) without LRU thrashing.
const FILE_CACHE_MAX_ENTRIES: usize = 4096;
const FILE_CACHE_MAX_BYTES: usize = 64 << 20;
/// One entry may fill up to 4 MiB. It was a flat 2 MiB: the owner's record reader
/// (`decisions.rs::read_owner_words`) reads a 4 MiB tail of a 6.9 MB `owner-words.jsonl` on every `/on-you` and
/// `/home` draw, and the 2 MiB ceiling silently dropped the insert so every draw re-read the 4 MiB from disk.
/// Keeping it pinned at 4 MiB even when `FILE_CACHE_MAX_BYTES` rises to 64 MiB preserves `seats_readiness`'s > 4.5
/// MiB packed-refs exclusion.
const FILE_CACHE_MAX_ITEM_BYTES: usize = 4 << 20;
const FILE_CACHE_TAIL_PROBE_BYTES: usize = 64;

pub(crate) use fleetd_infra::filecache::FileStamp;

/// The settled stamp of a regular non-symlink file, or `None` when
/// missing, symlinked, non-regular, or still inside the racy-clean window (`FileStamp::settled`).
pub(crate) fn settled_file_stamp(path: &Path) -> Option<FileStamp> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    fleetd_infra::filecache::settled_stamp(&meta)
}

/// Settled stamp for a directory target (following a symlink to the target directory), or `None`
/// when missing, not a directory, or inside the racy-clean window.
pub(crate) fn settled_dir_stamp(path: &Path) -> Option<FileStamp> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_dir() {
        return None;
    }
    fleetd_infra::filecache::settled_stamp(&meta)
}

/// Settled `lstat` stamp for any existing path (detects symlink retargeting), or `None` if absent
/// or inside the racy-clean window.
pub(crate) fn settled_link_stamp(path: &Path) -> Option<FileStamp> {
    let meta = fs::symlink_metadata(path).ok()?;
    fleetd_infra::filecache::settled_stamp(&meta)
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Ord, PartialOrd)]
enum CacheSlice {
    Whole,
    Tail(u64),
}

/// One held read: the file state it proved, where its bytes start, the bytes, and the tail probe an
/// append reads past. The order and the bounds are `crate::byte_cache::ByteCache`'s now.
struct CachedFileEntry {
    stamp: FileStamp,
    start: u64,
    bytes: Arc<[u8]>,
    tail_probe: Vec<u8>,
}

/// The entry's share of the memory's byte count, as the hand-rolled cache reckoned it.
fn file_entry_bytes(key: &(PathBuf, CacheSlice), bytes: usize, tail_probe: usize) -> usize {
    key.0
        .as_os_str()
        .len()
        .saturating_add(bytes)
        .saturating_add(tail_probe)
        .saturating_add(96)
}

/// The raw-byte face of the one file memory: the per-item and whole bounds stay here, the order is
/// [`ByteCache`]'s — the longest unused goes first and the entry just put in is the last to go.
struct StatFileCache {
    entries: ByteCache<(PathBuf, CacheSlice), CachedFileEntry>,
}

impl Default for StatFileCache {
    fn default() -> Self {
        Self { entries: ByteCache::new(FILE_CACHE_MAX_ENTRIES, FILE_CACHE_MAX_BYTES) }
    }
}

impl StatFileCache {
    fn remove_key(&mut self, key: &(PathBuf, CacheSlice)) {
        self.entries.remove(key);
    }

    fn insert(
        &mut self,
        key: (PathBuf, CacheSlice),
        stamp: FileStamp,
        start: u64,
        bytes: Arc<[u8]>,
        tail_probe: Vec<u8>,
    ) {
        // An entry too large to keep leaves the old one standing, as the hand-rolled insert did.
        if bytes.len() > FILE_CACHE_MAX_ITEM_BYTES {
            return;
        }
        let approx_bytes = file_entry_bytes(&key, bytes.len(), tail_probe.len());
        if approx_bytes > FILE_CACHE_MAX_BYTES {
            return;
        }
        self.entries.insert(key, CachedFileEntry { stamp, start, bytes, tail_probe }, approx_bytes);
    }
}

static FILE_CACHE: OnceLock<Mutex<StatFileCache>> = OnceLock::new();

fn file_cache() -> &'static Mutex<StatFileCache> {
    FILE_CACHE.get_or_init(|| {
        Mutex::new(StatFileCache::default())
    })
}

/// Stat-keyed, symlink-safe bounded whole-file read returning shared bytes (`Arc<[u8]>`).
/// Preserves `open_read` / `read_bounded_file` semantics on symlinks, FIFOs, missing, and oversize files.
pub(crate) fn read_cached_bounded_bytes(path: &Path, max_bytes: usize) -> Result<Arc<[u8]>, ReadError> {
    let key = (path.to_path_buf(), CacheSlice::Whole);
    let pre = match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_file() => {
            if meta.len() > max_bytes as u64 {
                if let Ok(mut c) = file_cache().lock() {
                    c.remove_key(&key);
                }
                return Err(ReadError::TooLarge);
            }
            let (stamp, settled) = fleetd_infra::filecache::meta_stamp(&meta);
            if settled {
                if let Ok(mut c) = file_cache().lock() {
                    if c.entries.peek(&key).is_some_and(|e| e.stamp == stamp) {
                        if let Some(entry) = c.entries.get(&key) {
                            return Ok(Arc::clone(&entry.bytes));
                        }
                    }
                }
            }
            Some(stamp)
        }
        _ => {
            if let Ok(mut c) = file_cache().lock() {
                c.remove_key(&key);
            }
            None
        }
    };
    let file = match open_read(path) {
        Ok(f) => f,
        Err(e) => {
            if let Ok(mut c) = file_cache().lock() {
                c.remove_key(&key);
            }
            return Err(map_io(e));
        }
    };
    let post_meta = file.metadata().map_err(map_io)?;
    let bytes = read_bounded_file(file, max_bytes)?;
    let arc: Arc<[u8]> = Arc::from(bytes);
    let (post_stamp, post_settled) = fleetd_infra::filecache::meta_stamp(&post_meta);
    if pre == Some(post_stamp) && post_settled {
        if let Ok(mut c) = file_cache().lock() {
            c.insert(key, post_stamp, 0, Arc::clone(&arc), Vec::new());
        }
    }
    Ok(arc)
}

/// [`read_cached_bounded_bytes`] without its hold.
pub(crate) fn read_bounded_unheld(path: &Path, max_bytes: usize) -> Result<Vec<u8>, ReadError> {
    read_bounded_file(open_read(path).map_err(map_io)?, max_bytes)
}

/// [`read_cached_append_tail_bytes`] without holding the raw bytes in `FILE_CACHE` — for callers
/// that hold only a compact parsed summary keyed by `FileStamp` instead of pinning multi-MiB tails.
pub(crate) fn read_tail_unheld(path: &Path, max_bytes: usize) -> Result<(Vec<u8>, u64), ReadError> {
    let mut file = open_read(path).map_err(map_io)?;
    let meta = file.metadata().map_err(map_io)?;
    if !meta.is_file() {
        return Err(ReadError::Io("not a regular file".into()));
    }
    let len = meta.len();
    let start = len.saturating_sub(max_bytes as u64);
    if start > 0 {
        file.seek(SeekFrom::Start(start)).map_err(map_io)?;
    }
    let mut bytes = Vec::new();
    file.take(max_bytes as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(map_io)?;
    if bytes.len() > max_bytes {
        bytes.truncate(max_bytes);
    }
    Ok((bytes, start))
}

#[cfg(test)]
pub(crate) fn file_cache_contains(path: &Path) -> bool {
    FILE_CACHE
        .get()
        .and_then(|c| c.lock().ok())
        .is_some_and(|st| st.entries.iter().any(|(k, _)| k.0.as_path() == path))
}

struct TailAppendCandidate {
    stamp: FileStamp,
    start: u64,
    bytes: Arc<[u8]>,
    probe: Vec<u8>,
}

/// The whole lines of a tail read's bytes: a read that began mid-file (`cut`) has a torn first
/// line — the slice starts after the first newline, or is empty when the slice holds none. This is
/// the one place the torn-first-line rule lives; every `(bytes, start)`/`cut` tail reader slices
/// through it. A trailing partial line is the caller's to keep or drop.
pub(crate) fn whole_tail_lines<'a>(bytes: &'a [u8], cut: bool) -> &'a [u8] {
    if !cut {
        return bytes;
    }
    match bytes.iter().position(|&b| b == b'\n') {
        Some(nl) => &bytes[nl + 1..],
        None => &[],
    }
}

/// Stat-keyed, symlink-safe bounded tail read returning `(raw_tail_bytes, start_offset)`, for proven append-only or
/// atomic-replace ledgers (`read_jsonl_tail`, `read_events_tail_rows`, `owner-words.jsonl`).
/// On strict append-only growth (`len > prev_len`, same `(dev, ino)`, `delta < max_bytes`),
/// verifies a 64-byte boundary probe at `prev_len - 64..prev_len` and reads only the appended
/// delta instead of re-reading multi-MiB tails. Fails closed to a full tail re-read on
/// probe mismatch, truncation, rotation, same-length edits, or symlinks; because the boundary
/// probe checks `prev_len - 64..prev_len`, files that may be edited in-place before `prev_len - 64`
/// must not be read through it.
pub(crate) fn read_cached_append_tail_bytes(path: &Path, max_bytes: usize) -> Result<(Arc<[u8]>, u64), ReadError> {
    let key = (path.to_path_buf(), CacheSlice::Tail(max_bytes as u64));
    let mut append_candidate: Option<TailAppendCandidate> = None;
    let pre = match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_file() => {
            let (stamp, settled) = fleetd_infra::filecache::meta_stamp(&meta);
            if let Ok(mut c) = file_cache().lock() {
                if settled && c.entries.peek(&key).is_some_and(|e| e.stamp == stamp) {
                    if let Some(entry) = c.entries.get(&key) {
                        return Ok((Arc::clone(&entry.bytes), entry.start));
                    }
                }
                if let Some(entry) = c.entries.peek(&key) {
                    let same_inode = entry.stamp.dev == stamp.dev && entry.stamp.ino == stamp.ino;
                    let grew = stamp.len > entry.stamp.len;
                    let delta = stamp.len.saturating_sub(entry.stamp.len);
                    let same_unsettled = stamp == entry.stamp;
                    if same_inode
                        && (same_unsettled || (grew && delta < max_bytes as u64))
                        && !entry.tail_probe.is_empty()
                        && entry.stamp.len >= entry.tail_probe.len() as u64
                    {
                        append_candidate = Some(TailAppendCandidate {
                            stamp: entry.stamp,
                            start: entry.start,
                            bytes: Arc::clone(&entry.bytes),
                            probe: entry.tail_probe.clone(),
                        });
                    }
                }
            }
            Some(stamp)
        }
        _ => {
            if let Ok(mut c) = file_cache().lock() {
                c.remove_key(&key);
            }
            None
        }
    };
    let mut file = match open_read(path) {
        Ok(f) => f,
        Err(e) => {
            if let Ok(mut c) = file_cache().lock() {
                c.remove_key(&key);
            }
            return Err(map_io(e));
        }
    };
    let post_meta = file.metadata().map_err(map_io)?;
    if !post_meta.is_file() {
        if let Ok(mut c) = file_cache().lock() {
            c.remove_key(&key);
        }
        return Err(ReadError::Io("not a regular file".into()));
    }
    let len = post_meta.len();
    let (post_stamp, _) = fleetd_infra::filecache::meta_stamp(&post_meta);

    if let Some(TailAppendCandidate { stamp: prev_stamp, start: prev_start, bytes: prev_bytes, probe: prev_probe }) = append_candidate {
        let same_inode = post_stamp.dev == prev_stamp.dev && post_stamp.ino == prev_stamp.ino;
        let probe_len = prev_probe.len();
        if same_inode
            && len == prev_stamp.len
            && post_stamp == prev_stamp
            && probe_len > 0
            && prev_stamp.len >= probe_len as u64
        {
            let read_start = prev_stamp.len - probe_len as u64;
            let mut probe = vec![0u8; probe_len];
            if file.seek(SeekFrom::Start(read_start)).is_ok()
                && file.read_exact(&mut probe).is_ok()
                && probe == prev_probe
                && fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_file() && fleetd_infra::filecache::meta_stamp(&m).0 == post_stamp)
            {
                if let Ok(mut c) = file_cache().lock() {
                    // The entry the probe just proved is a use: marked, not served twice.
                    if c.entries.peek(&key).is_some_and(|e| e.stamp == prev_stamp) {
                        let _ = c.entries.get(&key);
                    }
                }
                return Ok((prev_bytes, prev_start));
            }
        } else if same_inode && len > prev_stamp.len && probe_len > 0 && prev_stamp.len >= probe_len as u64 {
            let delta = len - prev_stamp.len;
            // The shared overlap-verified delta read: it re-proves the probe at the old end, reads
            // only the appended bytes and confirms the file held at its stamp through the read.
            // Anything it cannot prove falls through to the bounded tail re-read below.
            if delta < max_bytes as u64 {
                if let Ok(fleetd_infra::filecache::AppendDelta::Delta { buf, stamp: delta_stamp, .. }) =
                    fleetd_infra::filecache::read_append_delta_retry(path, prev_stamp, prev_stamp.len, &prev_probe)
                {
                    let dlen = delta_stamp.len;
                    let new_start = dlen.saturating_sub(max_bytes as u64);
                    if prev_start <= new_start && dlen - prev_stamp.len < max_bytes as u64 {
                        let appended = &buf[probe_len..];
                        let keep_from = usize::try_from(new_start - prev_start).unwrap_or(prev_bytes.len());
                        let expected_len = usize::try_from(dlen - new_start).unwrap_or(0);
                        let kept = prev_bytes.len().saturating_sub(keep_from);
                        if kept.saturating_add(appended.len()) == expected_len {
                            let mut out = Vec::with_capacity(expected_len);
                            if keep_from < prev_bytes.len() {
                                out.extend_from_slice(&prev_bytes[keep_from..]);
                            }
                            out.extend_from_slice(appended);
                            let keep_probe = FILE_CACHE_TAIL_PROBE_BYTES.min(out.len());
                            let new_probe = out[out.len() - keep_probe..].to_vec();
                            let arc: Arc<[u8]> = Arc::from(out);
                            if let Ok(mut c) = file_cache().lock() {
                                c.insert(key, delta_stamp, new_start, Arc::clone(&arc), new_probe);
                            }
                            return Ok((arc, new_start));
                        }
                    }
                }
            }
        }
        if let Ok(mut c) = file_cache().lock() {
            c.remove_key(&key);
        }
    }

    let start = len.saturating_sub(max_bytes as u64);
    file.seek(SeekFrom::Start(start)).map_err(map_io)?;
    let mut bytes = Vec::new();
    file.take(max_bytes as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(map_io)?;
    if bytes.len() > max_bytes {
        bytes.truncate(max_bytes);
    }
    let keep_probe = FILE_CACHE_TAIL_PROBE_BYTES.min(bytes.len());
    let tail_probe = bytes[bytes.len() - keep_probe..].to_vec();
    let arc: Arc<[u8]> = Arc::from(bytes);
    if pre == Some(post_stamp)
        && fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_file() && fleetd_infra::filecache::meta_stamp(&m).0 == post_stamp)
    {
        if let Ok(mut c) = file_cache().lock() {
            c.insert(key, post_stamp, start, Arc::clone(&arc), tail_probe);
        }
    }
    Ok((arc, start))
}

/// The one bounded JSON file read: the stat-keyed cached bytes and the serde parse every
/// `read_json_*` caller shares. [`read_json_document`] keeps the byte count;
/// [`read_json_document_bytes`] keeps the bytes for callers that digest or rewrite them.
pub(crate) fn read_json_document_bytes(path: &Path, max_bytes: usize) -> Result<(Value, Arc<[u8]>), ReadError> {
    let bytes = read_cached_bounded_bytes(path, max_bytes)?;
    let value = serde_json::from_slice(&bytes).map_err(|err| ReadError::Shape(err.to_string()))?;
    Ok((value, bytes))
}

pub(crate) fn read_json_document(path: &Path, max_bytes: usize) -> Result<(Value, u64), ReadError> {
    read_json_document_bytes(path, max_bytes).map(|(value, bytes)| (value, bytes.len() as u64))
}

/// Claim book projected by seat name. Unreadable is not the same as unclaimed.
pub enum Faces { Absent, Ready(BTreeMap<String, String>), Broken(String) }

fn decode_face_bytes(bytes: &[u8], path: &Path) -> Faces {
    match serde_json::from_slice::<Map<String, Value>>(bytes) {
        // The old console reader accepted a seat-name-to-string book.
        Ok(map) if map.values().all(Value::is_string) => Faces::Ready(
            map.into_iter()
                .filter_map(|(name, face)| if let Value::String(face) = face { Some((name, face)) } else { None })
                .collect(),
        ),
        Ok(map) => match parse_face_rows(map) {
            Ok(rows) => Faces::Ready(by_name(&rows)),
            Err(e) => Faces::Broken(format!("{}: {e}", path.display())),
        },
        Err(e) => Faces::Broken(format!("{}: {e}", path.display())),
    }
}

/// Read the canonical `.state/faces.json`, falling back to the old root-level book only when absent.
/// Uses the stat-keyed `FILE_CACHE` on normal non-symlink directories so steady-state polls read zero bytes,
/// falling back to `HeldDirectory` on any symlink or unexpected error so refusal semantics stay identical.
pub fn read_face_book(global_dir: &Path, max_bytes: usize) -> Faces {
    if let Ok(root_meta) = fs::symlink_metadata(global_dir) {
        if root_meta.file_type().is_dir() {
            let state_path = global_dir.join(".state");
            let state_ok = match fs::symlink_metadata(&state_path) {
                Ok(m) if m.file_type().is_dir() => Some(true),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(false),
                _ => None,
            };
            if let Some(has_state) = state_ok {
                let mut candidates = Vec::with_capacity(2);
                if has_state {
                    candidates.push(state_path.join("faces.json"));
                }
                candidates.push(global_dir.join("faces.json"));
                let mut fallback = false;
                for cand in candidates {
                    match read_cached_bounded_bytes(&cand, max_bytes) {
                        Ok(bytes) => return decode_face_bytes(&bytes, &cand),
                        Err(ReadError::NotFound) => continue,
                        Err(_) => {
                            fallback = true;
                            break;
                        }
                    }
                }
                if !fallback {
                    return Faces::Absent;
                }
            }
        }
    }
    let root = match std::path::absolute(global_dir).and_then(|path| HeldDirectory::open(&path)) {
        Ok(dir) => dir,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Faces::Absent,
        Err(e) => return Faces::Broken(format!("{}: {e}", global_dir.display())),
    };
    let state_path = global_dir.join(".state");
    let state = match root.open_dir_child(OsStr::new(".state")) {
        Ok(dir) => Some(dir),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Faces::Broken(format!("{}: {e}", state_path.display())),
    };
    let dirs = state.as_ref().map(|dir| (dir, state_path.as_path())).into_iter().chain([(&root, global_dir)]);
    let name = OsStr::new("faces.json");
    for (dir, parent) in dirs {
        let file = match dir.open_read(name) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Faces::Broken(format!("{}: {e}", parent.join(name).display())),
        };
        let path = parent.join(name);
        return match read_bounded_file(file, max_bytes) {
            Ok(bytes) => decode_face_bytes(&bytes, &path),
            Err(e) => Faces::Broken(format!("{}: {e}", path.display())),
        };
    }
    Faces::Absent
}

pub(crate) fn read_jsonl_tail<T: for<'de> Deserialize<'de>>(
    path: &Path,
    max_bytes: usize,
    max_rows: usize,
) -> Result<(Vec<T>, u64), ReadError> {
    let (raw, start) = read_cached_append_tail_bytes(path, max_bytes)?;
    let bytes_read = raw.len() as u64;
    let slice: &[u8] = whole_tail_lines(&raw, start > 0);
    let mut rows = Vec::new();
    for line in slice
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .rev()
        .take(max_rows)
    {
        rows.push(
            serde_json::from_slice::<T>(line).map_err(|err| ReadError::Shape(err.to_string()))?,
        );
    }
    rows.reverse();
    Ok((rows, bytes_read))
}

/// The records of a folder, in order. The bound counts records alone: a lock, a log or a queue beside them takes
/// the place of none, or an agent past the bound left every page without a word.
pub(crate) fn record_paths(path: &Path, max_records: usize) -> Result<Vec<PathBuf>, ReadError> {
    let mut paths = Vec::new();
    for entry in fs::read_dir(path).map_err(map_io)? {
        let entry = entry.map_err(map_io)?;
        if entry.file_name().to_str().and_then(fleetd_infra::seat_name::record_of).is_none() { continue; }
        if paths.len() == max_records { return Err(ReadError::TooLarge); }
        paths.push(entry.path());
    }
    paths.sort();
    Ok(paths)
}

/// [`read_json_dir_named`], each row beside its file's stem.
pub(crate) fn read_json_dir_named<T: for<'de> Deserialize<'de>>(
    path: &Path,
    max_records: usize,
    max_document_bytes: usize,
) -> Result<(Vec<(String, T)>, u64), ReadError> {
    let names = record_paths(path, max_records)?;
    let mut rows = Vec::new();
    let mut bytes_read = 0;
    for name in names {
        let (value, bytes) = read_json_document(&name, max_document_bytes)?;
        bytes_read += bytes;
        let stem = name.file_stem().and_then(|s| s.to_str()).unwrap_or("").to_owned();
        rows.push((
            stem,
            serde_json::from_value(value).map_err(|err| ReadError::Shape(err.to_string()))?,
        ));
    }
    Ok((rows, bytes_read))
}

pub(crate) fn read_bounded_text(path: &Path, max_bytes: usize) -> Result<(String, u64), ReadError> {
    let bytes = read_cached_bounded_bytes(path, max_bytes)?;
    let text = std::str::from_utf8(&bytes)
        .map_err(|err| ReadError::Shape(err.to_string()))?
        .to_owned();
    let len = text.len() as u64;
    Ok((text, len))
}

/// Each team member's project, by its name in small letters; None for one two teams list, and empty where no team reads.
fn team_projects(global: &Path) -> std::collections::HashMap<String, Option<String>> {
    let mut of = std::collections::HashMap::new();
    let doc = |path: &Path| read_json_document(path, 8 << 20).ok().map(|(v, _)| v);
    let read = || Some((
        doc(&fleetd_seats::team::authored_path(global))?,
        fleetd_seats::team::home_policy(global).ok()?,
        doc(&fleetd_infra::fs::shared_target(&global.join("registry.json")).ok()?)?,
    ));
    let Some((authored, policy, registry)) = read() else { return of };
    let Some(authored) = authored.as_object() else { return of };
    for (key, rec) in registry["projects"].as_object().into_iter().flatten() {
        let at = rec.get("path").and_then(Value::as_str).unwrap_or("");
        let Ok(Some(team)) = fleetd_seats::team::team_in(authored, key, at, &policy) else { continue };
        for seat in team.members.iter().filter_map(|m| m["seat"].as_str()) {
            of.entry(seat.to_ascii_lowercase())
                .and_modify(|held: &mut Option<String>| if held.as_deref() != Some(key.as_str()) { *held = None })
                .or_insert_with(|| Some(key.clone()));
        }
    }
    of
}

fn map_io(err: std::io::Error) -> ReadError {
    if err.kind() == std::io::ErrorKind::NotFound {
        ReadError::NotFound
    } else {
        ReadError::Io(err.to_string())
    }
}

const ATTEST_CORE_KEYS: [&str; 11] = [
    "v",
    "op",
    "premise_id",
    "root",
    "project",
    "digest",
    "ts",
    "source",
    "attest_by",
    "supersedes",
    "supersedes_record",
];

fn read_bounded_file(file: File, max_bytes: usize) -> Result<Vec<u8>, ReadError> {
    let meta = file.metadata().map_err(map_io)?;
    if !meta.is_file() {
        return Err(ReadError::Io("not a regular file".into()));
    }
    if meta.len() > max_bytes as u64 {
        return Err(ReadError::TooLarge);
    }
    let mut bytes = Vec::new();
    file.take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(map_io)?;
    if bytes.len() > max_bytes {
        return Err(ReadError::TooLarge);
    }
    Ok(bytes)
}

fn verify_premise_chain(records: &[Map<String, Value>]) -> (bool, String) {
    let mut prev = "";
    for (i, rec) in records.iter().enumerate() {
        let rec_prev = rec.get("prev").and_then(Value::as_str).unwrap_or("");
        let pid = rec.get("premise_id").and_then(Value::as_str).unwrap_or("");
        if rec_prev != prev {
            return (false, format!("record {i} ({pid}): prev breaks the chain"));
        }
        let mut core = Map::new();
        for key in ATTEST_CORE_KEYS {
            let val = rec
                .get(key)
                .cloned()
                .unwrap_or_else(|| Value::String(String::new()));
            core.insert(key.to_owned(), val);
        }
        let canon = encode_compact_sorted(&Value::Object(core)).unwrap_or_default();
        let expected = blake2b_hex(format!("{canon}{prev}").as_bytes(), 32);
        let got = rec.get("rec_hash").and_then(Value::as_str).unwrap_or("");
        if got != expected {
            return (
                false,
                format!("record {i} ({pid}): rec_hash does not recompute"),
            );
        }
        prev = got;
    }
    let suffix = if records.len() == 1 { "" } else { "s" };
    (true, format!("chain verified ({} record{suffix})", records.len()))
}

pub(crate) fn notary_summary_line(row: &Value) -> String {
    let status = row.get("status").unwrap_or(&Value::Null);
    if let Some(line) = status.get("line").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
        return line.to_owned();
    }
    let seat = status
        .get("seat")
        .and_then(Value::as_str)
        .or_else(|| row.get("seat").and_then(Value::as_str))
        .unwrap_or("seat");
    let count = status
        .get("entries")
        .and_then(Value::as_u64)
        .map_or_else(|| "entry count unknown".to_owned(), |n| format!("{n} entries recorded"));
    let head = status
        .get("witnessed_seq")
        .and_then(Value::as_u64)
        .map_or_else(|| "no witnessed head".to_owned(), |s| format!("last witnessed head: entry {s}"));
    let check = status
        .get("check")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("unchecked");
    let standing = status
        .get("standing_gap")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map_or_else(String::new, |s| format!("; standing: {s}"));
    format!("{seat} notary: {count}; {head}; check: {check}{standing}")
}

fn signing_seats_divergence() -> Value {
    serde_json::json!({
        "state": "no reader",
        "why": "the seat notary status and digest machinery lives in fleetd-front (notary serve); fleetd-front uses fleetd-console, not the reverse",
    })
}

fn build_signing_chain_doc(path: &Path, raw: &[u8], shown: usize) -> (Vec<Value>, Option<Value>) {
    let partial = !raw.is_empty() && !raw.ends_with(b"\n");
    let complete = if partial {
        raw.iter()
            .rposition(|&b| b == b'\n')
            .map_or(&raw[..0], |i| &raw[..i])
    } else {
        raw
    };
    let mut non_empty = 0usize;
    let mut records: Vec<Map<String, Value>> = Vec::new();
    for line in complete.split(|&b| b == b'\n') {
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        non_empty += 1;
        if let Ok(Value::Object(map)) = serde_json::from_slice::<Value>(line) {
            records.push(map);
        }
    }
    let bad_lines = non_empty.saturating_sub(records.len());
    let tail_start = records.len().saturating_sub(shown);
    let tail_rows: Vec<Value> = records[tail_start..]
        .iter()
        .cloned()
        .map(Value::Object)
        .collect();
    let is_snapshot = bad_lines == 0
        && records
            .iter()
            .any(|m| m.get("signing_snapshot").and_then(Value::as_bool) == Some(true));
    if is_snapshot {
        return (tail_rows, None);
    }

    let (ok, detail) = if non_empty == 0 {
        (true, String::new())
    } else if records.is_empty() {
        let s = if bad_lines == 1 { "" } else { "s" };
        (
            false,
            format!("{bad_lines} unparseable or non-object line{s} in chain (0 valid records)"),
        )
    } else {
        let (mut ok, mut detail) = verify_premise_chain(&records);
        if bad_lines > 0 {
            let s = if bad_lines == 1 { "" } else { "s" };
            let note = format!("{bad_lines} unparseable or non-object line{s} in chain");
            detail = if ok { note } else { format!("{detail}; {note}") };
            ok = false;
        }
        (ok, detail)
    };

    let head = records.last();
    let prefix_verified = ok;
    let (verified_val, detail_out) = if partial && ok {
        let note = match head {
            Some(h) => {
                let idx = h
                    .get("chain_index")
                    .filter(|v| !v.is_null())
                    .map_or_else(
                        || "?".to_owned(),
                        |v| v.as_str().map_or_else(|| v.to_string(), str::to_owned),
                    );
                format!("links unbroken through #{idx}; final record incomplete")
            }
            None => "no complete records; final record incomplete".to_owned(),
        };
        (Value::Null, note)
    } else if ok {
        (Value::Bool(true), String::new())
    } else {
        (Value::Bool(false), detail)
    };

    let oldest = records.first().and_then(|r| r.get("ts")).and_then(epoch_secs);
    let newest = head.and_then(|r| r.get("ts")).and_then(epoch_secs);
    let head_index = head
        .and_then(|r| r.get("chain_index").cloned())
        .unwrap_or(Value::Null);
    let head_hash = head
        .and_then(|r| r.get("rec_hash").and_then(Value::as_str))
        .unwrap_or("");
    let shown_records: Vec<Value> = if shown == 0 {
        Vec::new()
    } else {
        records[tail_start..]
            .iter()
            .rev()
            .cloned()
            .map(Value::Object)
            .collect()
    };
    let chain = serde_json::json!({
        "state": "ok",
        "path": path.display().to_string(),
        "count": records.len(),
        "verified": verified_val,
        "detail": detail_out,
        "prefix_verified": prefix_verified,
        "partial": partial,
        "head_index": head_index,
        "head_hash": head_hash,
        "newest": newest,
        "oldest": oldest,
        "records": shown_records,
    });
    (tail_rows, Some(chain))
}

fn read_events_tail_rows(
    path: &Path,
    tail_bytes: usize,
    shown: usize,
) -> Result<(Vec<Value>, u64), ReadError> {
    let (raw, start) = read_cached_append_tail_bytes(path, tail_bytes)?;
    let bytes_read = raw.len() as u64;
    let slice: &[u8] = whole_tail_lines(&raw, start > 0);
    let mut rows = Vec::new();
    for line in slice.split(|byte| *byte == b'\n').rev() {
        if rows.len() >= shown {
            break;
        }
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let Ok(Value::Object(obj)) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        let mut projected = Map::new();
        for key in ["ts", "actor", "verb", "target", "summary"] {
            projected.insert(key.to_owned(), obj.get(key).cloned().unwrap_or(Value::Null));
        }
        rows.push(Value::Object(projected));
    }
    Ok((rows, bytes_read))
}

fn read_events_tail_doc(
    path: &Path,
    tail_bytes: usize,
    shown: usize,
) -> (Value, Option<SourceReport>) {
    match read_events_tail_rows(path, tail_bytes, shown) {
        Ok((rows, bytes_read)) => (
            serde_json::json!({
                "state": "ok",
                "path": path.display().to_string(),
                "rows": rows,
            }),
            Some(SourceReport::ready("host activity journal", path, true, bytes_read)),
        ),
        Err(ReadError::NotFound) => (
            serde_json::json!({
                "state": "absent",
                "path": path.display().to_string(),
                "rows": [],
            }),
            None,
        ),
        Err(err) => (
            serde_json::json!({
                "state": "unreadable",
                "path": path.display().to_string(),
                "why": err.to_string(),
                "rows": [],
            }),
            None,
        ),
    }
}

#[cfg(test)]
mod p3_read_rate_tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::time::Duration;

    fn thread_rchar() -> u64 {
        let raw = fs::read_to_string("/proc/thread-self/io").expect("read /proc/thread-self/io");
        raw.lines()
            .find_map(|l| l.strip_prefix("rchar:")?.trim().parse::<u64>().ok())
            .expect("rchar line")
    }

    #[test]
    fn a_helper_list_beside_a_record_is_no_seat() {
        let root = std::env::temp_dir().join(format!("g5-console-helper-list-{}", std::process::id()));
        let seats_dir = root.join("seats");
        fs::create_dir_all(&seats_dir).unwrap();
        fs::write(seats_dir.join("me.json"), r#"{"seat":"me","config_home":"/h"}"#).unwrap();
        fs::write(fleetd_seats::helperdoor::path(&seats_dir, "me"), r#"{"seat":"me","phase":"done","helpers":[]}"#).unwrap();

        for i in 0..64 { fs::write(seats_dir.join(format!("a{i}.lock")), "").unwrap(); }
        let (rows, _) = read_json_dir_named::<Map<String, Value>>(&seats_dir, 1, 1 << 20).unwrap();
        let register = fleetd_seats::record::Register::new(&seats_dir, root.join("_global/seats"));
        let (shown, named) = (rows.into_iter().map(|(stem, _)| stem).collect::<Vec<_>>(), register.own_names().unwrap());
        let _ = fs::remove_dir_all(&root);
        assert_eq!((shown, named), (vec!["me".to_owned()], vec!["me".to_owned()]));
    }

    #[test]
    fn p3_console_file_cache_drops_steady_state_rchar_and_preserves_edit_and_symlink_invariants() {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("g5-console-rr-p3-{}-{nanos}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let seats_dir = root.join("seats");
        fs::create_dir_all(&seats_dir).unwrap();

        // Plant 50 seat JSON files (~2 KiB each = ~100 KiB) + a 512 KiB JSONL tail file.
        let pad = "s".repeat(1900);
        for i in 0..50 {
            let doc = serde_json::json!({"seat": format!("seat-{i:02}"), "state": "Alive", "pad": pad});
            fs::write(seats_dir.join(format!("seat-{i:02}.json")), serde_json::to_vec(&doc).unwrap()).unwrap();
        }
        let log_path = root.join("events.jsonl");
        let mut log_buf = String::new();
        let lpad = "e".repeat(400);
        for i in 0..1200 {
            let row = serde_json::json!({"id": format!("ev-{i}"), "ts": "2026-12-13T10:00:00Z", "op": "tick", "pad": lpad});
            log_buf.push_str(&row.to_string());
            log_buf.push('\n');
        }
        fs::write(&log_path, log_buf.as_bytes()).unwrap();

        // Settle only this reader's clock, not the other tests sharing this process.
        let settled = fleetd_infra::time::advance_test_clock(Duration::from_secs(3));

        // Cold pass: reads all 50 seat JSONs (~100 KiB) + 512 KiB tail (~612 KiB total).
        let b0 = thread_rchar();
        let (rows0, bytes0) = read_json_dir_named::<Map<String, Value>>(&seats_dir, 512, 1 << 20).unwrap();
        let (tail0, tbytes0) = read_jsonl_tail::<Value>(&log_path, 512 << 10, 64).unwrap();
        let cold_rchar = thread_rchar().saturating_sub(b0);
        assert_eq!(rows0.len(), 50);
        assert_eq!(tail0.len(), 64);
        assert!(bytes0 >= 90_000 && tbytes0 >= 500_000);
        assert!(cold_rchar >= 550_000, "cold pass should read >= 550 KiB, got {cold_rchar}");

        // Warm steady-state: 20 full passes over all 50 seats + 512 KiB tail (would be ~12 MiB uncached!).
        let b1 = thread_rchar();
        for _ in 0..20 {
            let (rows, bytes) = read_json_dir_named::<Map<String, Value>>(&seats_dir, 512, 1 << 20).unwrap();
            let (tail, tbytes) = read_jsonl_tail::<Value>(&log_path, 512 << 10, 64).unwrap();
            assert_eq!(rows.len(), 50);
            assert_eq!(bytes, bytes0);
            assert_eq!(tail.len(), 64);
            assert_eq!(tbytes, tbytes0);
        }
        let warm_rchar = thread_rchar().saturating_sub(b1);
        eprintln!("P3_BENCH console_backing: cold_1x={cold_rchar} B, warm_20x={warm_rchar} B (uncached_20x~{} B)", cold_rchar * 20);
        assert!(
            warm_rchar < 64_000,
            "20 warm passes must hit stat-keyed cache (got {warm_rchar} B vs cold 1x {cold_rchar} B)"
        );

        drop(settled);
        // Control 1: in-place edit is observed immediately (never serves stale data).
        let edited = seats_dir.join("seat-00.json");
        fs::write(&edited, br#"{"seat":"seat-00","state":"Retired"}"#).unwrap();
        let (doc_after, _) = read_json_document(&edited, 1 << 20).unwrap();
        assert_eq!(doc_after["state"], "Retired");

        // Control 2: replacing a cached file with a symlink fails closed (never hits stale cache or follows symlink).
        let target = root.join("secret.json");
        fs::write(&target, br#"{"secret":true}"#).unwrap();
        let link_seat = seats_dir.join("seat-01.json");
        fs::remove_file(&link_seat).unwrap();
        symlink(&target, &link_seat).unwrap();
        assert!(read_json_document(&link_seat, 1 << 20).is_err(), "symlink must fail closed");

        let _ = fs::remove_dir_all(&root);
    }

    /// Gate 2 resident read rate, console `/on-you` and `/`: `read_owner_words` reads the owner's record through
    /// `read_cached_append_tail_bytes` with a 4 MiB tail, and the 6.9 MB `owner-words.jsonl` makes that a 4 MiB tail.
    /// The file cache's per-item ceiling was 2 MiB, so the insert was silently dropped and the whole 4 MiB tail was
    /// re-read on EVERY console draw that touched `/on-you` or `/home` (measured 4.19 MB a draw by syscall sampling). A
    /// settled tail of 4 MiB must be held like any other stat-keyed entry: the second read reads a stamp, not the file
    /// (a few KB of racy probe, never the 4 MiB).
    #[test]
    fn a_settled_tail_past_two_mib_is_held_by_the_file_cache_not_reread_every_draw() {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("g5-console-bigtail-{}-{nanos}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let path = root.join("owner-words.jsonl");
        // A 5 MiB JSONL record file: the tail of 4 MiB is past the old 2 MiB per-item ceiling.
        let pad = "w".repeat(400);
        let mut buf = String::new();
        while buf.len() < (5 << 20) {
            let row = serde_json::json!({"at": "2026-12-17T00:00:00Z", "text": pad});
            buf.push_str(&row.to_string());
            buf.push('\n');
        }
        fs::write(&path, buf.as_bytes()).unwrap();

        let settled = fleetd_infra::time::advance_test_clock(Duration::from_secs(3));
        let cap = 4 << 20;
        let (first, start0) = read_cached_append_tail_bytes(&path, cap).unwrap();
        assert_eq!(first.len(), cap);
        assert_eq!(start0 as usize, buf.len() - cap);

        let b0 = thread_rchar();
        let (second, start1) = read_cached_append_tail_bytes(&path, cap).unwrap();
        let warm = thread_rchar().saturating_sub(b0);
        drop(settled);
        assert_eq!(second, first, "the cached tail is the same bytes");
        assert_eq!(start1, start0);
        assert!(
            warm < 64_000,
            "a settled 4 MiB tail must be served from the stat-keyed cache; the second read cost {warm} B"
        );

        // Control: a same-length rewrite in place is never served stale.
        let edited = buf.replacen("\"w\":\"w", "\"w\":\"W", 1);
        let old = buf.len();
        fs::write(&path, edited.as_bytes()).unwrap();
        let (third, _) = read_cached_append_tail_bytes(&path, cap).unwrap();
        assert_eq!(third.len(), cap);
        assert_eq!(&third[..], &edited.as_bytes()[old - cap..], "an in-place edit is read again");

        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn read_cached_tail_bytes_incremental_append_is_o_delta_and_fail_closed() {
        use std::io::Write;
        use std::os::unix::fs::symlink;

        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("g5-console-tail-inc-{}-{nanos}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let path = root.join("rows.jsonl");

        let pad = "r".repeat(400);
        let seed_line = format!("{}\n", serde_json::json!({"outcome": "pushed", "pad": pad}));
        let mut expected = Vec::new();
        while expected.len() < (5 << 20) {
            expected.extend_from_slice(seed_line.as_bytes());
        }
        fs::write(&path, &expected).unwrap();

        let cap = 4 << 20;
        let (cold, cold_start) = read_cached_append_tail_bytes(&path, cap).unwrap();
        assert_eq!(cold.len(), cap);
        assert_eq!(cold_start as usize, expected.len() - cap);
        assert_eq!(&cold[..], &expected[expected.len() - cap..]);

        // 8 warm append-only rounds (~256 B each) over a 5 MiB file with 4 MiB tail cap:
        // must read O(delta) (< 128 KiB total), never 8 x 4 MiB = 32 MiB!
        let r0 = thread_rchar();
        let step_pad = "a".repeat(200);
        for step in 0..8 {
            let line = format!("{}\n", serde_json::json!({"outcome": "pushed", "step": step, "pad": step_pad}));
            {
                let mut f = fs::OpenOptions::new().append(true).open(&path).unwrap();
                f.write_all(line.as_bytes()).unwrap();
                f.flush().unwrap();
            }
            expected.extend_from_slice(line.as_bytes());
            let (got, start) = read_cached_append_tail_bytes(&path, cap).unwrap();
            assert_eq!(start as usize, expected.len() - cap, "step {step} start mismatch");
            assert_eq!(got.len(), cap, "step {step} len mismatch");
            assert_eq!(&got[..], &expected[expected.len() - cap..], "step {step} bytes mismatch");
        }
        let warm_rchar = thread_rchar().saturating_sub(r0);
        eprintln!("[METRIC console_tail_8appends] warm_rchar={warm_rchar}B");
        assert!(
            warm_rchar < 128 * 1024,
            "8 warm ~250 B appends over 4 MiB tail read {warm_rchar} B; expected < 128 KiB (O(delta)), not 32 MiB"
        );

        // Fail-closed 1: 1-byte tamper inside the 64-byte boundary probe (prev_len - 64..prev_len) + append forces full re-read.
        let prev_len = expected.len();
        let tamper_pos = prev_len - 16;
        expected[tamper_pos] = if expected[tamper_pos] == b'a' { b'Z' } else { b'a' };
        let extra = b"{\"outcome\":\"pushed\",\"after\":\"tamper\"}\n";
        expected.extend_from_slice(extra);
        {
            let mut f = fs::OpenOptions::new().read(true).write(true).open(&path).unwrap();
            f.seek(SeekFrom::Start(tamper_pos as u64)).unwrap();
            f.write_all(&[expected[tamper_pos]]).unwrap();
            f.seek(SeekFrom::End(0)).unwrap();
            f.write_all(extra).unwrap();
            f.flush().unwrap();
        }
        let (after_tamper, start_t) = read_cached_append_tail_bytes(&path, cap).unwrap();
        assert_eq!(start_t as usize, expected.len() - cap);
        assert_eq!(&after_tamper[..], &expected[expected.len() - cap..], "tamper in 64B boundary probe must reload cleanly");

        // Fail-closed 2: in-place truncation (same inode, smaller len).
        let short = b"{\"outcome\":\"pushed\",\"short\":true}\n";
        fs::write(&path, short).unwrap();
        let (after_trunc, start_s) = read_cached_append_tail_bytes(&path, cap).unwrap();
        assert_eq!(start_s, 0);
        assert_eq!(&after_trunc[..], short);

        // Fail-closed 3: unlink + recreate (new inode).
        fs::remove_file(&path).unwrap();
        let rotated = b"{\"outcome\":\"pushed\",\"rotated\":true}\n";
        fs::write(&path, rotated).unwrap();
        let (after_rot, start_r) = read_cached_append_tail_bytes(&path, cap).unwrap();
        assert_eq!(start_r, 0);
        assert_eq!(&after_rot[..], rotated);

        // Fail-closed 4: replacing cached path with a symlink fails closed.
        let secret = root.join("secret.jsonl");
        fs::write(&secret, b"{\"secret\":true}\n").unwrap();
        fs::remove_file(&path).unwrap();
        symlink(&secret, &path).unwrap();
        assert!(read_cached_append_tail_bytes(&path, cap).is_err(), "symlink must fail closed");

        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn append_during_warm_delta_read_retries_delta_not_full_tail() {
        use std::io::Write;

        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("g5-console-tail-midread-{}-{nanos}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let path = root.join("rows.jsonl");
        let cap = 32usize << 20;
        let mib = vec![b'r'; 1 << 20];
        {
            let mut f = fs::File::create(&path).unwrap();
            for _ in 0..40 {
                f.write_all(&mib).unwrap();
            }
        }
        let (cold, cold_start) = read_cached_append_tail_bytes(&path, cap).unwrap();
        assert_eq!((cold.len(), cold_start as usize + cap), (cap, 40 << 20));

        let delta = vec![b'd'; 12 << 20];
        for _ in 0..4 {
            {
                let mut f = fs::OpenOptions::new().append(true).open(&path).unwrap();
                f.write_all(&delta).unwrap();
            }
            let w = testkit::append_mid_read(&path, "{\"marker\":true}\n");
            let r0 = fleetd_infra::proc::thread_read_bytes().unwrap_or(0);
            let (got, start) = read_cached_append_tail_bytes(&path, cap).unwrap();
            let spent = fleetd_infra::proc::thread_read_bytes().unwrap_or(0).saturating_sub(r0);
            let _ = w.stop();
            let len = fs::metadata(&path).unwrap().len() as usize;
            assert!(
                got.len() == cap
                    && start as usize + got.len() <= len
                    && len - (start as usize + got.len()) <= 8192,
                "the tail still ends at the file's end: start={start} len={len} got={}",
                got.len()
            );
            assert!(
                spent < 34 << 20,
                "a mid-read append cost {spent} B this round; the delta retry reads ~24 MiB, the dropped entry ~44 MiB"
            );
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn read_face_book_caches_warm_reads_invalidates_on_edit_and_rejects_symlinks() {
        use std::os::unix::fs::symlink;
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
        let root = std::env::temp_dir().join(format!("fleet-faces-cache-{}-{nanos}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let state = root.join(".state");
        fs::create_dir_all(&state).unwrap();
        let mut book = Map::new();
        for i in 0..128 {
            book.insert(format!("seat-{i}"), Value::String(format!("face-{i}-{}", "x".repeat(256))));
        }
        let faces_path = state.join("faces.json");
        fs::write(&faces_path, serde_json::to_vec(&book).unwrap()).unwrap();
        let _settled = fleetd_infra::time::advance_test_clock(Duration::from_secs(5));

        let Faces::Ready(cold) = read_face_book(&root, 1 << 20) else {
            panic!("expected Faces::Ready on cold read");
        };
        assert_eq!(cold.len(), 128);

        let b0 = thread_rchar();
        for _ in 0..16 {
            let Faces::Ready(warm) = read_face_book(&root, 1 << 20) else {
                panic!("expected Faces::Ready on warm read");
            };
            assert_eq!(warm, cold);
        }
        let warm_bytes = thread_rchar().saturating_sub(b0);
        assert!(warm_bytes < 4096, "16 warm read_face_book passes should read ~0 bytes, moved {warm_bytes}");

        // Edit invalidates immediately.
        fs::write(&faces_path, br#"{"seat-0":"updated"}"#).unwrap();
        let Faces::Ready(after) = read_face_book(&root, 1 << 20) else {
            panic!("expected Faces::Ready after edit");
        };
        assert_eq!(after.get("seat-0").map(String::as_str), Some("updated"));
        assert_eq!(after.len(), 1);

        // Symlinked faces.json fails closed as Broken.
        let secret = root.join("secret.json");
        fs::write(&secret, br#"{"seat-0":"leak"}"#).unwrap();
        fs::remove_file(&faces_path).unwrap();
        symlink(&secret, &faces_path).unwrap();
        assert!(matches!(read_face_book(&root, 1 << 20), Faces::Broken(_)), "symlinked faces.json must fail closed");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn read_signing_seats_singleflights_concurrent_cold_callers() {
        use std::sync::atomic::AtomicUsize;
        use std::sync::mpsc;

        let root = std::env::temp_dir().join(format!("fleet-signing-sf-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();

        let calls = Arc::new(AtomicUsize::new(0));
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let release_rx = Arc::new(Mutex::new(release_rx));
        let calls_reader = Arc::clone(&calls);
        let mut limits = ReadLimits::from_settings(&ConsoleSettings::default());
        limits.signing_seats_ttl_ms = 60_000;
        let store = BackingStore::new(&root, limits).with_signing_seats(Arc::new(move || {
            let n = calls_reader.fetch_add(1, Ordering::SeqCst) + 1;
            if n == 1 {
                let _ = entered_tx.send(());
                let _ = release_rx.lock().unwrap().recv();
            }
            serde_json::json!({"state": "ok", "call": n})
        }));

        let s1 = store.clone();
        let h1 = std::thread::spawn(move || s1.read_signing_seats());
        entered_rx.recv_timeout(Duration::from_secs(30)).expect("first cold caller enters reader");

        let (t2_done_tx, t2_done_rx) = mpsc::channel();
        let s2 = store.clone();
        let h2 = std::thread::spawn(move || {
            let doc = s2.read_signing_seats();
            let _ = t2_done_tx.send(());
            doc
        });
        // Without singleflight, h2 runs the reader immediately and finishes before release_tx fires.
        // With singleflight, h2 waits on the cold-flight lock until h1 finishes and fills the cache.
        let t2_blocked = t2_done_rx.recv_timeout(Duration::from_millis(80)).is_err();
        let _ = release_tx.send(());

        let d1 = h1.join().unwrap();
        let d2 = h2.join().unwrap();
        assert!(t2_blocked, "second concurrent cold caller bypassed singleflight while first was in flight");
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "2 concurrent cold read_signing_seats callers ran reader {} times (expected 1)",
            calls.load(Ordering::SeqCst)
        );
        assert_eq!(d1["state"], "ok");
        assert_eq!(d1["call"], 1);
        assert_eq!(d2["call"], 1);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn team_projects_resolves_registered_standing_teams_and_stamped_keys() {
        let root = std::env::temp_dir().join(format!("fleet-team-projects-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();

        let live_a = "/srv/alpha-live";
        let old_a = "/srv/alpha-old";
        let live_b = "/srv/beta-live";
        let old_b = "/srv/beta-old";
        let stamped_a = format!("alpha/{}", &fleetd_infra::crypto::sha1_hex(live_a.as_bytes())[..8]);
        let stamped_b = format!("beta/{}", &fleetd_infra::crypto::sha1_hex(live_b.as_bytes())[..8]);

        let member = |seat: &str, role: &str| serde_json::json!({"seat": seat, "family": "claude", "role": role});
        let team = |members: Vec<serde_json::Value>| serde_json::json!({"v": 1, "members": members});

        fs::write(
            root.join("registry.json"),
            serde_json::json!({
                "projects": {
                    "alpha": {"path": live_a},
                    "beta": {"path": live_b},
                }
            })
            .to_string(),
        )
        .unwrap();
        fs::write(
            root.join("registry-authored.json"),
            serde_json::json!({
                "projects": {
                    "alpha": {"path": old_a, "team": team(vec![member("shared-seat", "lead"), member("old-only-seat", "builder")])},
                    stamped_a: {"path": live_a, "team": team(vec![member("shared-seat", "lead"), member("live-only-seat", "builder"), member("both-seat", "reviewer")])},
                    "beta": {"path": old_b, "team": team(vec![])},
                    stamped_b: {"path": live_b, "team": team(vec![member("beta-seat", "lead"), member("both-seat", "builder")])},
                    "unregistered": {"path": "/srv/gone", "team": team(vec![member("ghost-seat", "lead")])},
                }
            })
            .to_string(),
        )
        .unwrap();

        let got = super::team_projects(&root);
        assert_eq!(got.get("shared-seat"), Some(&Some("alpha".to_owned())), "re-registered stamped key must not collide with stale bare key: {got:?}");
        assert_eq!(got.get("live-only-seat"), Some(&Some("alpha".to_owned())), "stamped key must report project key, not key/hash: {got:?}");
        assert_eq!(got.get("beta-seat"), Some(&Some("beta".to_owned())), "stamped key alone must report project key: {got:?}");
        assert_eq!(got.get("old-only-seat"), None, "stale entry at old path must not assign a project: {got:?}");
        assert_eq!(got.get("ghost-seat"), None, "unregistered authored entry must not assign a project: {got:?}");
        assert_eq!(got.get("both-seat"), Some(&None), "seat on two live teams stays ambiguous (None): {got:?}");

        let _ = fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
pub(crate) mod testkit {
    use std::fs;
    use std::io::Write;
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    pub(crate) struct MidRead {
        done: Arc<AtomicBool>,
        fired: std::thread::JoinHandle<bool>,
    }
    impl MidRead {
        pub(crate) fn stop(self) -> bool {
            self.done.store(true, Ordering::Relaxed);
            self.fired.join().unwrap_or(false)
        }
    }

    /// `fd` names `path` and its cursor moved — the delta read's own descriptor.
    fn fd_moved(path: &Path, fd: &fs::DirEntry) -> bool {
        fs::read_link(fd.path()).ok().as_deref() == Some(path)
            && fs::read_to_string(format!("/proc/self/fdinfo/{}", fd.file_name().to_string_lossy()))
                .ok()
                .is_some_and(|info| {
                    info.lines().any(|l| {
                        l.strip_prefix("pos:")
                            .and_then(|v| v.trim().parse::<u64>().ok())
                            .is_some_and(|pos| pos > 0)
                    })
                })
    }

    /// Spawn the watcher for `path`; fires the marker append at most once, mid-read.
    pub(crate) fn append_mid_read(path: &Path, marker: &str) -> MidRead {
        let (path, marker) = (path.to_path_buf(), marker.to_owned());
        let done = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&done);
        let fired = std::thread::spawn(move || {
            for _ in 0..20000 {
                if flag.load(Ordering::Relaxed) {
                    return false;
                }
                let hit = fs::read_dir("/proc/self/fd")
                    .map(|fds| fds.flatten().any(|fd| fd_moved(&path, &fd)))
                    .unwrap_or(false);
                if hit {
                    if let Ok(mut f) = fs::OpenOptions::new().append(true).open(&path) {
                        let _ = f.write_all(marker.as_bytes());
                        return true;
                    }
                }
                // Park between scans: the thread sleeps, it does not spin, and the ~0.1 ms park
                // keeps the watcher ahead of the millisecond-scale delta read it watches for.
                std::thread::park_timeout(Duration::from_micros(100));
            }
            false
        });
        MidRead { done, fired }
    }
}
