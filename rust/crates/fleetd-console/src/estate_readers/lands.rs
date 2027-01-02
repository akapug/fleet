//! The landing ledger: what landed, where, when and under whose hand.
use super::*;

fn trunk_repo_name<'a>(root: &'a str, stem: &'a str) -> &'a str {
    let p = Path::new(root);
    match p.file_name().and_then(std::ffi::OsStr::to_str) { Some(".git") => p.parent().and_then(Path::file_name).and_then(std::ffi::OsStr::to_str), other => other }.filter(|s| !s.is_empty()).unwrap_or(stem)
}

fn is_secondary_trunk_root(root: &str) -> bool {
    let p = Path::new(root);
    p.file_name().and_then(std::ffi::OsStr::to_str) == Some(".git") || p.components().any(|c| c.as_os_str().to_str().is_some_and(|s| s.ends_with("-wt")))
}

fn land_at(v: &Value) -> Option<i64> {
    let number = v.as_f64().or_else(|| v.as_str()?.parse::<f64>().ok());
    number.filter(|n| n.is_finite()).map(|n| n.floor() as i64)
        .or_else(|| fleetd_infra::time::UtcTimestamp::parse_iso_utc(v.as_str()?).map(|t| t.unix_parts().0))
}

fn resolve_landed_common_dir(root: &str) -> Option<PathBuf> {
    if root.is_empty() {
        return None;
    }
    let path = Path::new(root);
    if !path.is_dir() {
        return None;
    }
    fleetd_infra::revlist_cache::gitdirs_no_spawn(path).map(|(_, common)| common)
}

#[derive(Clone)]
struct LandEntry {
    at: Option<i64>,
    sha: String,
    repo: String,
    /// The project's name in the landing system, where its log holds this one: `fleet q main` speaks of it by that name.
    land_project: String,
    root: String,
    lane: String,
    author: String,
    /// The engine's log says the change was taken out again.
    undone: bool,
    legacy: Option<Value>,
}

#[derive(Default)]
struct LandLedger {
    by_sha: BTreeMap<String, LandEntry>,
    unkeyed: Vec<LandEntry>,
    sources: Vec<SourceReport>,
}

impl LandLedger {
    fn insert(&mut self, entry: LandEntry) {
        if entry.sha.is_empty() {
            self.unkeyed.push(entry);
            return;
        }
        // Prefer the latest observation, then a canonical checkout over .git or a worktree.
        let secondary = |e: &LandEntry| is_secondary_trunk_root(&e.root);
        if self.by_sha.get(&entry.sha).is_none_or(|prev| {
            (entry.at, !secondary(&entry), &prev.repo) > (prev.at, !secondary(prev), &entry.repo)
        }) {
            self.by_sha.insert(entry.sha.clone(), entry);
        }
    }
}

fn land_error(path: &Path, err: ReadError) -> SourceReport {
    SourceReport::unknown("land ledger", path, true, err.to_string())
}


/// This estate's fleet settings at one instant: the host's settings.json (an override past its `until` reads as unset,
/// fleetd_infra::settings_until, and `{add, drop}` / keyed words resolve over shipped defaults), else the shipped
/// default. Scoped to the estate, never the console process's HOME.
pub(crate) struct EstateSettings {
    pub(crate) doc: Option<Value>,
    now: f64,
}

impl EstateSettings {
    pub(crate) fn read(store: &BackingStore) -> Result<Self, SourceReport> {
        let path = store.global_dir().join("settings.json");
        let now = now_unix_f64();
        let doc = opt_doc(store, &path).map_err(|e| land_error(&path, e))?.map(|(mut doc, _)| {
            if let Value::Object(map) = &mut doc {
                let mut resolved = fleetd_infra::settings_until::until_view(map, now);
                fleetd_infra::settings_keyed::merge_shipped(&mut resolved, shipped_fleet_raw());
                *map = resolved;
            }
            doc
        });
        Ok(Self { doc, now })
    }

    pub(crate) fn get(&self, key: &str) -> Option<&Value> {
        self.doc.as_ref().and_then(Value::as_object).and_then(|doc| fleetd_infra::settings_until::over(doc, key, self.now))
            .or_else(|| SHIPPED_FLEET.get("keys")?.get(key)?.get("default"))
    }
}

/// One answer of the landing: a change that came to main, or one that was sent back.
pub(crate) struct LandRun {
    pub(crate) landed: bool,
    /// In seconds.
    pub(crate) at: i64,
    pub(crate) lane: String,
    pub(crate) seat: String,
    /// What was handed in.
    pub(crate) tip: String,
}

/// What the landing answered, a project's oldest landing first, then what it sent back.
pub(crate) fn read_land_runs(store: &BackingStore) -> Result<Vec<LandRun>, SourceReport> {
    let mut rows = Vec::new();
    for project in engine_lands(store)? {
        rows.extend(project.said.landed.iter().map(|l| LandRun { landed: true, at: ms_to_s(l.at_ms), lane: l.branch.clone(), seat: l.author.clone(),
            tip: l.asked.as_ref().map(|(tip, _)| tip.to_string()).unwrap_or_default() }));
        rows.extend(project.said.back.iter().map(|b| LandRun { landed: false, at: ms_to_s(b.at_ms), lane: b.branch.clone(), seat: b.author.clone(),
            tip: b.tip.as_ref().map(ToString::to_string).unwrap_or_default() }));
    }
    Ok(rows)
}

fn ms_to_s(ms: u64) -> i64 { i64::try_from(ms / 1000).unwrap_or(i64::MAX) }

fn engine_lands(store: &BackingStore) -> Result<Vec<crate::engine_lands::Project>, SourceReport> {
    crate::engine_lands::read(&store.global_dir()).map_err(|(path, why)| SourceReport::unknown("landing log", &path, true, why))
}

/// What a land-ledger read answers: the heads and the source reports.
struct LandRead {
    entries: Vec<LandEntry>,
    sources: Vec<SourceReport>,
    /// The engine readings these entries hold, so a kept summary knows when they moved.
    engine_turn: u64,
    /// Said when a repo's main moved on long after its newest row here.
    stopped: Option<String>,
}

/// How far a repo's main may be ahead of the newest landing on record before the record is said to have stopped.
const RECORD_STOPPED_AFTER_S: i64 = 3600;

/// Adds what the landing's logs hold: one row a commit, so a landing that a trunk snapshot saw too is counted once, and the
/// landing dates and names it. Answers the number of the readings used.
fn read_engine_lands(store: &BackingStore, ledger: &mut LandLedger) -> Result<u64, SourceReport> {
    let projects = engine_lands(store)?;
    if projects.is_empty() {
        return Ok(0);
    }
    let settings = EstateSettings::read(store)?;
    // The rows of land.next.projects, the estate's own first: one says which repository a project is.
    let shipped = SHIPPED_FLEET.get("keys").and_then(|k| k.get("land.next.projects")?.get("default"));
    let rows: Vec<String> = [settings.get("land.next.projects"), shipped].into_iter().flatten().filter_map(Value::as_array).flatten().filter_map(Value::as_str).map(str::to_owned).collect();
    let mut roots: Vec<String> = ledger.by_sha.values().map(|e| e.root.clone()).filter(|r| !r.is_empty()).collect();
    roots.sort_by_key(|r| (is_secondary_trunk_root(r), r.len(), r.clone()));
    roots.dedup();
    let mut turn = 0;
    let mut root_ids: BTreeMap<&str, String> = BTreeMap::new();
    for project in projects {
        turn += project.turn;
        // The url alone: the shipped row holds no commands, so it is not a whole project.
        let url = rows.iter().filter_map(|r| r.split_once('=')).find(|(name, _)| name.trim() == project.name)
            .and_then(|(_, row)| serde_json::from_str::<Value>(row.trim()).ok())
            .and_then(|row| row["url"].as_str().map(fleetd_infra::routeread::normalize_remote));
        let root = url
            .and_then(|url| {
                roots.iter().find(|r| {
                    let key = r.as_str();
                    if let Some(id) = root_ids.get(key) {
                        return id == &url;
                    }
                    if !Path::new(key).is_dir() {
                        return false;
                    }
                    let id = fleetd_infra::routeread::project_identity(Path::new(key));
                    let matched = id == url;
                    root_ids.insert(key, id);
                    matched
                })
            })
            .cloned()
            .unwrap_or_default();
        let repo = trunk_repo_name(&root, &project.name).to_owned();
        for land in &project.said.landed {
            let sha = land.commit.to_string();
            let known = ledger.by_sha.entry(sha.clone()).or_insert_with(|| LandEntry { at: None, sha, repo: repo.clone(), land_project: String::new(), root: root.clone(),
                lane: String::new(), author: String::new(), undone: false, legacy: None });
            (known.at, known.undone) = (Some(ms_to_s(land.at_ms)), land.out.is_some());
            (known.lane, known.author, known.land_project) = (land.change.0.clone(), land.author.clone(), project.name.clone());
        }
        ledger.sources.push(SourceReport::ready("landing log", &store.global_path("land"), true, 0));
    }
    Ok(turn)
}

/// "this record stopped at TIME": a repo whose main was written here over an hour after the newest landing on record.
/// The ref file's own time is read, so no git runs.
fn record_stopped(store: &BackingStore, ledger: &LandLedger) -> Option<String> {
    let now = now_unix_f64() as i64;
    let mut repos: BTreeMap<&str, (i64, BTreeSet<&str>)> = BTreeMap::new();
    for e in ledger.by_sha.values().filter(|e| !e.repo.is_empty()) {
        let Some(at) = e.at.filter(|at| (0..=now).contains(at)) else { continue };
        let slot = repos.entry(&e.repo).or_default();
        slot.0 = slot.0.max(at);
        slot.1.insert(&e.root);
    }
    let moved = |root: &str| ["refs/remotes/origin/main", "refs/heads/main"].iter()
        .filter(|_| !root.is_empty())
        .filter_map(|r| fs::metadata(Path::new(root).join(".git").join(r)).ok()?.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .max();
    let (repo, at) = repos.iter()
        .filter(|(_, (at, roots))| roots.iter().filter_map(|r| moved(r)).max().is_some_and(|m| m - at > RECORD_STOPPED_AFTER_S))
        .map(|(repo, (at, _))| (*repo, *at))
        .max_by_key(|(_, at)| *at)?;
    let _ = store;
    let zone = fleetd_infra::time::Zone::load(Path::new("/usr/share/zoneinfo"), "America/Los_Angeles").unwrap_or_else(|_| fleetd_infra::time::Zone::utc());
    let stamp = fleetd_infra::time::UtcTimestamp::from_unix_parts(at, 0)?.format_utc_seconds();
    Some(format!("this record stopped at {} ({repo})", crate::decisions::owner_when(&stamp, &zone, now)))
}

const TRUNK_LANDS_CACHE_MAX: usize = 16;

#[derive(Clone, PartialEq, Eq)]
struct TrunkLandsCacheKey {
    stamp: TrunkLandsStamp,
    max_json_document_bytes: usize,
    max_directory_records: usize,
}

/// What one trunk-lands dir keeps: the stamp it was read under, the lands, and the ledger's byte count.
struct TrunkLandsHeld {
    key: TrunkLandsCacheKey,
    entries: Arc<Vec<LandEntry>>,
    /// The ledger's own byte count, reported with the read.
    bytes: u64,
}

/// The entry's share of the memory's byte count, as the hand-rolled cache reckoned it.
fn trunk_lands_held_bytes(dir: &Path, entries: &[LandEntry]) -> usize {
    dir.as_os_str()
        .len()
        .saturating_add(entries.len().saturating_mul(std::mem::size_of::<LandEntry>()))
        .saturating_add(
            entries
                .iter()
                .map(|e| e.sha.capacity() + e.repo.capacity() + e.root.capacity() + e.lane.capacity())
                .sum::<usize>(),
        )
        .saturating_add(256)
}

static TRUNK_LANDS_CACHE: OnceLock<Mutex<ByteCache<PathBuf, TrunkLandsHeld>>> = OnceLock::new();

fn trunk_lands_cache() -> &'static Mutex<ByteCache<PathBuf, TrunkLandsHeld>> {
    TRUNK_LANDS_CACHE.get_or_init(|| {
        // The byte count was always tracked and never bounded; the count is the whole bound.
        Mutex::new(ByteCache::new(TRUNK_LANDS_CACHE_MAX, usize::MAX))
    })
}

type TrunkLandsLoaded = (Arc<Vec<LandEntry>>, u64);

fn read_trunk_lands_cached(store: &BackingStore, dir: &Path) -> Result<Option<TrunkLandsLoaded>, SourceReport> {
    let lim = store.limits();
    let stamp_of = || {
        settled_trunk_lands_stamp(dir, lim.max_directory_records).map(|stamp| TrunkLandsCacheKey {
            stamp,
            max_json_document_bytes: lim.max_json_document_bytes,
            max_directory_records: lim.max_directory_records,
        })
    };
    let before = stamp_of();
    if let (Some(key), Ok(mut c)) = (&before, trunk_lands_cache().lock()) {
        // A held dir under another stamp is not used: the read below is a miss, not a touch.
        if c.peek(dir).is_some_and(|e| e.key == *key) {
            if let Some(e) = c.get(dir) {
                return Ok((!e.entries.is_empty()).then_some((Arc::clone(&e.entries), e.bytes)));
            }
        }
    }
    let parsed = match read_dir_vals(store, dir) {
        Ok((files, bytes)) if !files.is_empty() => {
            let mut out = Vec::new();
            for (stem, doc) in files {
                let root = sv(&doc, "root");
                let repo = trunk_repo_name(root, &stem);
                let rows = doc["lands"]
                    .as_array()
                    .ok_or_else(|| land_error(dir, ReadError::Shape(format!("{stem}: expected lands array"))))?;
                for row in rows {
                    out.push(LandEntry {
                        at: land_at(&row["at"]),
                        sha: sv(row, "sha").to_owned(),
                        repo: repo.to_owned(),
                        land_project: String::new(),
                        root: root.to_owned(),
                        lane: sv(row, "subject").to_owned(),
                        author: String::new(),
                        undone: false,
                        legacy: None,
                    });
                }
            }
            Some((Arc::new(out), bytes))
        }
        Ok(_) | Err(ReadError::NotFound) => None,
        Err(e) => {
            if let Ok(mut c) = trunk_lands_cache().lock() {
                c.remove(dir);
            }
            return Err(land_error(dir, e));
        }
    };
    if let Some(key) = before.filter(|b| stamp_of().as_ref() == Some(b)) {
        let (entries, bytes) = parsed
            .as_ref()
            .map_or_else(|| (Arc::new(Vec::new()), 0), |(e, b)| (Arc::clone(e), *b));
        if let Ok(mut c) = trunk_lands_cache().lock() {
            let approx = trunk_lands_held_bytes(dir, entries.as_slice());
            c.insert(dir.to_path_buf(), TrunkLandsHeld { key, entries, bytes }, approx);
        }
    }
    Ok(parsed)
}

fn land_entries(store: &BackingStore, legacy: Option<&Path>) -> Result<LandRead, SourceReport> {
    let mut ledger = LandLedger::default();
    let dir = store.global_path(".state/trunk-lands");
    if let Some((entries, bytes)) = read_trunk_lands_cached(store, &dir)? {
        ledger.sources.push(SourceReport::ready("land ledger", &dir, true, bytes));
        for entry in entries.iter() {
            ledger.insert(entry.clone());
        }
    }
    let engine_turn = read_engine_lands(store, &mut ledger)?;
    // Even an empty current ledger is an answer. Never resurrect a stale export over it.
    if let Some(legacy) = legacy.filter(|_| ledger.sources.is_empty()) {
        let (rows, bytes) = read_jsonl_tail::<Value>(legacy, store.limits().max_log_read_bytes, usize::MAX)
            .map_err(|e| land_error(legacy, e))?;
        ledger.sources.push(SourceReport::ready("land ledger", legacy, true, bytes));
        for row in rows {
            ledger.insert(LandEntry { at: row.get("ts").or_else(|| row.get("at")).and_then(land_at), sha: sv(&row, "sha").to_owned(),
                repo: sv2(&row, "repo", "project").to_owned(), land_project: String::new(), root: String::new(), lane: String::new(), author: String::new(), undone: false, legacy: Some(row) });
        }
    }
    let stopped = record_stopped(store, &ledger);
    Ok(LandRead {
        engine_turn,
        stopped,
        entries: ledger.by_sha.into_values().chain(ledger.unkeyed).collect(),
        sources: ledger.sources,
    })
}

/// Where a land's commit is held: the checkout its record names, else, where it names none (a landing the landing system
/// made), that system's own clone of the project, which is also what pushed it.
fn land_checkout(store: &BackingStore, e: &LandEntry) -> String {
    if !e.root.is_empty() || e.land_project.is_empty() { return e.root.clone(); }
    store.global_path(&format!("land/{}", e.land_project)).display().to_string()
}

pub(crate) fn read_landed(store: &BackingStore, primary: PathBuf) -> PageData {
    use fleetd_infra::time::UtcTimestamp;
    let LandRead { mut entries, sources, stopped, .. } = match land_entries(store, Some(&primary)) {
        Ok(read) => read,
        Err(report) => return PageData::unknown(report),
    };
    entries.sort_by(|a, b| (a.at, &a.sha, &a.repo).cmp(&(b.at, &b.sha, &b.repo)));
    let cap = store.limits().lands_shown.min(store.limits().max_log_rows);
    entries.drain(..entries.len().saturating_sub(cap));
    // Each land's own words, one git read per checkout; a legacy row already carries them.
    let mut by_common: BTreeMap<PathBuf, Vec<&str>> = BTreeMap::new();
    for e in entries.iter().filter(|e| e.legacy.is_none()) {
        if let Some(common) = resolve_landed_common_dir(&land_checkout(store, e)) { by_common.entry(common).or_default().push(e.sha.as_str()); }
    }
    let subjects: BTreeMap<String, String> = by_common.iter().flat_map(|(common, shas)| commit_subjects(common, shas)).collect();
    drop(by_common);
    let rows: Vec<Value> = entries.into_iter().map(|e| {
        if let Some(row) = e.legacy { return row; }
        let ts = e.at.and_then(|at| UtcTimestamp::from_unix_parts(at, 0)).map(UtcTimestamp::format_utc_seconds);
        let lane = if e.undone { format!("{} (undone)", e.lane) } else { e.lane };
        json!({"ts": ts, "subject": subjects.get(&e.sha), "sha": e.sha, "project": e.repo, "repo": e.repo, "land_project": e.land_project, "lane": lane, "author": e.author, "undone": e.undone})
    }).collect();
    let mut facts = Map::from_iter([("rows".into(), Value::Array(rows))]);
    if let Some(stopped) = stopped {
        facts.insert("stopped".into(), Value::from(stopped));
    }
    PageData::ready(sources, facts)
}

pub(crate) struct LandSummary {
    pub day: usize,
    /// Those of the last hour.
    pub hour: usize,
    pub repos: usize,
    pub newest: Option<(i64, String)>,
    pub stopped: Option<String>,
}

fn land_failure(report: SourceReport) -> String {
    report.why.unwrap_or_else(|| "land ledger unread".into())
}

const LAND_SUMMARY_CACHE_MAX: usize = 32;
/// The oldest held summary a waiting draw is given while it is folded anew behind.
const LAND_SUMMARY_HELD: Duration = Duration::from_secs(600);
/// One fold behind the page at a time.
static LAND_SUMMARY_FOLDING: AtomicBool = AtomicBool::new(false);

#[derive(Clone, PartialEq, Eq)]
struct LandSummaryStamps {
    settings: Option<FileStamp>,
    trunk_dir: Option<FileStamp>,
    trunk_files: Vec<(String, FileStamp)>,
    legacy_file: Option<FileStamp>,
    max_log_read_bytes: usize,
    max_json_document_bytes: usize,
    max_directory_records: usize,
    engine_turn: u64,
}

/// What one summary keeps: the stamps it was folded under, when the ledgers last stood as folded,
/// and the fold's own parts for the caller's `fold`.
struct LandSummaryHeld {
    stamps: LandSummaryStamps,
    /// When the ledgers last stood as this entry was folded from.
    current: std::time::Instant,
    repos: usize,
    dated: Vec<(i64, String)>,
    stopped: Option<String>,
}

/// The entry's share of the memory's byte count, as the hand-rolled cache reckoned it.
fn land_summary_held_bytes(key: &Path, dated: &Vec<(i64, String)>) -> usize {
    key.as_os_str()
        .len()
        .saturating_add(dated.capacity().saturating_mul(std::mem::size_of::<(i64, String)>()))
        .saturating_add(dated.iter().map(|(_, r)| r.capacity()).sum::<usize>())
        .saturating_add(256)
}

static LAND_SUMMARY_CACHE: OnceLock<Mutex<ByteCache<PathBuf, LandSummaryHeld>>> = OnceLock::new();

fn land_summary_cache() -> &'static Mutex<ByteCache<PathBuf, LandSummaryHeld>> {
    LAND_SUMMARY_CACHE.get_or_init(|| {
        // The byte count was always tracked and never bounded; the count is the whole bound.
        Mutex::new(ByteCache::new(LAND_SUMMARY_CACHE_MAX, usize::MAX))
    })
}

/// Settled stamp of an optional regular file: `Some(None)` if NotFound, `Some(Some(stamp))` if
/// settled non-symlink regular file, `None` if symlink, non-regular, unreadable, or unsettled.
fn settled_opt_file_stamp(path: &Path) -> Option<Option<FileStamp>> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(None),
        Err(_) => None,
        Ok(meta) if !meta.file_type().is_file() => None,
        Ok(_) => settled_file_stamp(path).map(Some),
    }
}

type TrunkLandsStamp = (Option<FileStamp>, Vec<(String, FileStamp)>);

/// Settled stamp of `.state/trunk-lands` and every `.json` file inside it.
fn settled_trunk_lands_stamp(dir: &Path, max_records: usize) -> Option<TrunkLandsStamp> {
    match fs::symlink_metadata(dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some((None, Vec::new())),
        Err(_) => return None,
        Ok(meta) if !meta.file_type().is_dir() => return None,
        Ok(_) => {}
    }
    let dir_stamp = settled_dir_stamp(dir)?;
    let rd = fs::read_dir(dir).ok()?;
    let mut files = Vec::new();
    for entry in rd.take(max_records + 1) {
        let entry = entry.ok()?;
        let path = entry.path();
        if path.extension().and_then(|x| x.to_str()) == Some("json") {
            let name = path.file_name()?.to_str()?.to_owned();
            let st = settled_file_stamp(&path)?;
            files.push((name, st));
        }
    }
    if files.len() > max_records {
        return None;
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    Some((Some(dir_stamp), files))
}

fn summarize_cached_lands(repos: usize, dated: &[(i64, String)]) -> LandSummary {
    let now = now_unix_f64() as i64;
    let (mut day, mut hour, mut newest) = (0, 0, None);
    for (at, repo) in dated {
        if !(0..=now).contains(at) {
            continue;
        }
        let age = now - *at;
        if age <= 86_400 {
            day += 1;
        }
        hour += usize::from(age <= 3_600);
        if newest.as_ref().is_none_or(|(best, _)| age < *best) {
            newest = Some((age, repo.clone()));
        }
    }
    LandSummary { day, hour, repos, newest, stopped: None }
}

fn with_land_summary_cache<R>(
    store: &BackingStore,
    fold: impl FnOnce(usize, &[(i64, String)], &Option<String>) -> R,
) -> Result<R, String> {
    let global = store.global_dir();
    let lim = store.limits();
    let legacy_path = store.global_path("lands.jsonl");
    let stamps = |engine_turn: u64| -> Option<LandSummaryStamps> {
        let settings = settled_opt_file_stamp(&store.global_path("settings.json"))?;
        let (trunk_dir, trunk_files) = settled_trunk_lands_stamp(&store.global_path(".state/trunk-lands"), lim.max_directory_records)?;
        Some(LandSummaryStamps {
            settings, trunk_dir, trunk_files, engine_turn,
            legacy_file: settled_opt_file_stamp(&legacy_path)?,
            max_log_read_bytes: lim.max_log_read_bytes,
            max_json_document_bytes: lim.max_json_document_bytes,
            max_directory_records: lim.max_directory_records,
        })
    };
    let before = stamps(engine_lands(store).map_err(land_failure)?.iter().map(|p| p.turn).sum());
    if let Ok(mut c) = land_summary_cache().lock() {
        // The stamp check is a peek: an entry that does not serve is not a use, as before.
        let serve = c.peek(&global).and_then(|e| {
            let same = before.as_ref() == Some(&e.stamps);
            let age = e.current.elapsed();
            (same || (crate::engine_lands::waited() && age <= LAND_SUMMARY_HELD)).then_some((same, age))
        });
        if let Some((same, age)) = serve {
            if !same {
                fold_land_summary_behind(store);
                crate::engine_lands::given_from(age);
            }
            let mut out = None;
            c.update_in_place(&global, |e| {
                if same {
                    e.current = std::time::Instant::now();
                }
                out = Some(fold(e.repos, &e.dated, &e.stopped));
                land_summary_held_bytes(&global, &e.dated)
            });
            return Ok(out.expect("the entry was just read"));
        }
    }
    let LandRead { entries, engine_turn, stopped, .. } = match land_entries(store, Some(&legacy_path)) {
        Ok(read) => read,
        Err(report) => {
            if let Ok(mut c) = land_summary_cache().lock() {
                c.remove(&global);
            }
            return Err(land_failure(report));
        }
    };
    let repos = entries.iter().map(|e| &e.repo).filter(|r| !r.is_empty()).collect::<BTreeSet<_>>().len();
    let dated: Vec<(i64, String)> = entries.iter().filter_map(|e| Some((e.at?, e.repo.clone()))).collect();
    let out = fold(repos, &dated, &stopped);
    if let Some(stamps) = before.filter(|b| stamps(engine_turn).as_ref() == Some(b)) {
        if let Ok(mut c) = land_summary_cache().lock() {
            let approx = land_summary_held_bytes(&global, &dated);
            c.insert(
                global,
                LandSummaryHeld { stamps, current: std::time::Instant::now(), repos, dated, stopped },
                approx,
            );
        }
    }
    Ok(out)
}

fn fold_land_summary_behind(store: &BackingStore) {
    struct Over;
    impl Drop for Over { fn drop(&mut self) { LAND_SUMMARY_FOLDING.store(false, Ordering::Release); } }
    if LAND_SUMMARY_FOLDING.swap(true, Ordering::Acquire) {
        return;
    }
    let (over, store) = (Over, store.clone());
    // A thread that does not start drops `over`, and the next draw tries again.
    let _ = std::thread::Builder::new().name("land-summary".into()).spawn(move || {
        let _over = over;
        // A ledger that does not read empties the entry, so the next draw reads it and says why.
        let _ = fleetd_infra::dutyio::fold("land-summary", || with_land_summary_cache(&store, |_, _, _| ()));
    });
}

/// The landings of the last day, of the same ledgers Landed reads.
/// Uses a bounded, heap-registered, racy-clean stat-keyed cache (`LAND_SUMMARY_CACHE`) over the settled stamps of the small
/// ledgers and the number of the landing logs' last reading, so repeated Home refreshes avoid re-parsing them while `day`
/// and `newest_age_s` stay exact against live `now`.
pub(crate) fn land_summary(store: &BackingStore) -> Result<LandSummary, String> {
    with_land_summary_cache(store, |repos, dated, stopped| {
        let mut summary = summarize_cached_lands(repos, dated);
        summary.stopped.clone_from(stopped);
        summary
    })
}

pub(crate) fn newest_land_by_repo(store: &BackingStore) -> Result<BTreeMap<String, i64>, String> {
    with_land_summary_cache(store, |_repos, dated, _stopped| {
        let now = now_unix_f64() as i64;
        let mut newest: BTreeMap<String, i64> = BTreeMap::new();
        for (at, repo) in dated {
            if repo.is_empty() || !(0..=now).contains(at) {
                continue;
            }
            let slot = newest.entry(repo.clone()).or_insert(*at);
            if *at > *slot {
                *slot = *at;
            }
        }
        newest
    })
}

/// The newest change that landed in one project and was not taken out again: when, and what it is called. It is the one
/// of `repo`, else of the project's own name, as [`newest_land_by_repo`] is asked. None: none landed, or the ledgers did not read.
pub(crate) fn last_land(store: &BackingStore, project: &str, repo: &str) -> Option<(i64, String)> {
    let now = now_unix_f64() as i64;
    let read = land_entries(store, Some(&store.global_path("lands.jsonl"))).ok()?;
    let newest = |repo: &str| read.entries.iter()
        .filter(|e| !repo.is_empty() && e.repo == repo && !e.undone && e.at.is_some_and(|at| (0..=now).contains(&at)))
        .max_by_key(|e| e.at);
    let land = newest(repo).or_else(|| newest(project))?;
    let own = land.legacy.as_ref().map(|row| sv2(row, "subject", "title").to_owned()).filter(|s| !s.is_empty());
    let subject = own.or_else(|| commit_subjects(&resolve_landed_common_dir(&land_checkout(store, land))?, &[&land.sha]).pop().map(|(_, s)| s));
    Some((land.at?, subject.map_or_else(|| land.lane.clone(), |s| crate::veto::plain_subject(&s))))
}

/// What the change of each commit is called, in the Landed table's own words, without the `fix(x):` head and the task
/// number. None: that commit is not here to read.
pub(crate) fn titles(repo: &Path, shas: &[&str]) -> Vec<Option<String>> {
    let said: BTreeMap<String, String> = repo.to_str().and_then(resolve_landed_common_dir).map(|common| commit_subjects(&common, shas)).into_iter().flatten().collect();
    shas.iter().map(|sha| said.get(*sha).map(|s| crate::veto::plain_subject(s))).collect()
}

use crate::veto::{subject_cache, Subject::Resolved};

/// Each commit's own subject line, in one git read of those not yet kept; a land or a bare merge ("land lane/x", "Merge remote-tracking branch
/// ..."), which names no change, is said by the newest change of the side it brought in. A commit this checkout does not
/// hold is left out, and so is every one when git does not answer: the caller then names the land by its lane.
fn commit_subjects(common: &Path, shas: &[&str]) -> Vec<(String, String)> {
    let shas: Vec<&str> = shas.iter().copied().filter(|sha| fleetd_infra::notary_receipt::is_sha(sha)).collect();
    let mut held: BTreeMap<&str, String> = BTreeMap::new();
    {
        let mut cache = subject_cache();
        held.extend(shas.iter().filter_map(|&sha| Some((sha, cache.get(Resolved, common, sha)??))));
    }
    held.extend(read_subjects(common, &shas.iter().copied().filter(|sha| !held.contains_key(sha)).collect::<Vec<_>>()));
    shas.iter().filter_map(|&sha| Some((sha.to_owned(), held.get(sha)?.clone()))).collect()
}

/// The git read of [`commit_subjects`], which keeps what it could say whole.
fn read_subjects<'a>(common: &Path, shas: &[&'a str]) -> Vec<(&'a str, String)> {
    // With no commit named, git would answer for HEAD.
    if shas.is_empty() { return Vec::new(); }
    let mut git = std::process::Command::new("git");
    git.args(fleetd_infra::child::QUIET_GIT).arg("--git-dir").arg(common)
        .args(["log", "--no-show-signature", "--format=%H%x09%P%x09%s", "--date-order", "--ignore-missing", "-n", "3000"]).args(shas)
        .env("GIT_TERMINAL_PROMPT", "0");
    let out = match fleetd_infra::child::capped(&mut git, None, std::time::Duration::from_secs(5), 1 << 20) {
        Ok(done) if done.ok() => done.out_text(),
        _ => return Vec::new(),
    };
    let read: std::collections::HashMap<&str, (Vec<&str>, &str)> = out.lines().filter_map(|l| {
        let mut parts = l.splitn(3, '\t');
        Some((parts.next()?, (parts.next()?.split(' ').collect(), parts.next()?)))
    }).collect();
    let names_none = |said: &str| { let own = said.strip_prefix("land ").unwrap_or(said); own.starts_with("Merge ") || said.starts_with("land lane/") };
    shas.iter().filter_map(|&sha| {
        let (parents, said) = read.get(sha)?;
        let mut said = *said;
        // Not kept when the walk ran past what git listed: a later read may see further.
        let mut whole = true;
        if names_none(said) {
            // Down the brought side's own line, past its merges of main, to its newest change.
            let mut at = parents.get(1);
            whole = false;
            while let Some((up, its)) = at.and_then(|c| read.get(c)) {
                if up.len() < 2 { said = its; whole = true; break; }
                at = up.first();
            }
            whole |= parents.len() < 2;
        }
        if whole { subject_cache().insert(Resolved, common, sha, Some(said.to_owned())); }
        Some((sha, said.to_owned()))
    }).collect()
}

#[cfg(test)]
mod land_ledger_tests {
    use super::*;
    use crate::backing::ReadLimits;

    /// "Merge remote-tracking branch ..." names no change: the line says the newest one the merge brought in.
    #[test]
    fn a_bare_merge_is_said_by_the_newest_change_it_brought_in() {
        let root = std::env::temp_dir().join(format!("fleet-merge-subject-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let git = |args: &[&str]| {
            let mut cmd = std::process::Command::new("git");
            cmd.arg("-C").arg(&root).args(["-c", "user.name=Test", "-c", "user.email=test@example.invalid", "-c", "commit.gpgsign=false"]).args(args);
            for k in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_COMMON_DIR"] { cmd.env_remove(k); }
            let out = cmd.output().unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        git(&["init", "-q"]);
        let commit = |said: &str| { git(&["commit", "-q", "--allow-empty", "-m", said]); git(&["rev-parse", "HEAD"]) };
        let base = commit("the first");
        commit("fix(a): an older change");
        let side = commit("fix(b): the newest change");
        let merge = |said: &str| git(&["commit-tree", "HEAD^{tree}", "-p", &base, "-p", &side, "-m", said]);
        let (bare, named) = (merge("land Merge remote-tracking branch 'origin/main' into lane/x"), merge("land feat(c): a merge that names itself"));
        let said = commit_subjects(&root.join(".git"), &[&bare, &named]);
        let of = |sha: &str| said.iter().find(|(s, _)| s == sha).map(|(_, said)| said.as_str());
        assert_eq!((of(&bare), of(&named)), (Some("fix(b): the newest change"), Some("land feat(c): a merge that names itself")), "{said:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn trunk_lands_and_newest_land_by_repo_hit_cache_across_warm_builds() {
        let root = std::env::temp_dir().join(format!("g5-console-trunklands-inc-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let estate = root.join("estate");
        let global = root.join("global");
        let trunk_dir = global.join(".state/trunk-lands");
        fs::create_dir_all(&estate).unwrap();
        fs::create_dir_all(&trunk_dir).unwrap();

        let pad = "s".repeat(380);
        let make_doc = |repo: &str, count: usize, base_at: i64, seed: usize| {
            let lands: Vec<Value> = (0..count)
                .map(|i| {
                    json!({
                        "sha": format!("{:08x}{:032x}", seed, i + 1),
                        "at": base_at + i as i64,
                        "subject": format!("land {i} {pad}"),
                    })
                })
                .collect();
            json!({"v": 1, "root": format!("/tmp/{repo}"), "lands": lands}).to_string()
        };
        let files = [
            (trunk_dir.join("demo-a.json"), "demo-a", 1usize),
            (trunk_dir.join("demo-b.json"), "demo-b", 2usize),
            (trunk_dir.join("demo-c.json"), "demo-c", 3usize),
        ];
        let mut total_len = 0u64;
        for (path, repo, seed) in &files {
            fs::write(path, make_doc(repo, 700, 1_760_000_000, *seed)).unwrap();
            total_len += fs::metadata(path).unwrap().len();
        }
        assert!(total_len > 900_000, "fixture too small: {total_len}");
        // Advance the test clock past the 2 s racy-clean window so both mtime and ctime settle.
        let settled = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(3));

        let store = BackingStore::new(estate, ReadLimits::from_settings(&crate::settings::ConsoleSettings::default()))
            .with_global_root(global);
        let cold_newest = newest_land_by_repo(&store).expect("cold newest");
        let cold_entries = land_entries(&store, None).expect("cold entries");
        assert_eq!(cold_newest.get("demo-a").copied(), Some(1_760_000_699));
        assert_eq!(cold_entries.entries.len(), 2100);

        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for _ in 0..5 {
            assert_eq!(newest_land_by_repo(&store).expect("warm newest"), cold_newest);
            let lr = land_entries(&store, None).expect("warm entries");
            assert_eq!(lr.entries.len(), 2100);
        }
        let warm_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert!(
            warm_rchar < 64 * 1024,
            "10 warm trunk-lands / newest_land_by_repo calls over {total_len}-byte dir read {warm_rchar} B (must be < 64 KiB)"
        );

        // Mutating one trunk-lands file must immediately invalidate both caches.
        drop(settled);
        fs::write(&files[0].0, make_doc("demo-a", 701, 1_760_000_000, 1)).unwrap();
        let updated_newest = newest_land_by_repo(&store).expect("updated newest");
        let updated_entries = land_entries(&store, None).expect("updated entries");
        assert_eq!(updated_newest.get("demo-a").copied(), Some(1_760_000_700));
        assert_eq!(updated_entries.entries.len(), 2101);

        let _ = fs::remove_dir_all(&root);
    }
}
