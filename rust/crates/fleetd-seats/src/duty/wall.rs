use fleetd_infra::filecache::FileStamp;
use super::*;

pub(super) const RECORD_CACHE_CAP: usize = 1024;
type CachedRecord = (FileStamp, u64, Arc<Map<String, Value>>);

/// Bounded, stat-keyed cache of settled `<records>/<seat>.json` documents held by [`SeatsDuty`],
/// pruned to the live seat register on every `wall_turns` pass.
#[derive(Default)]
pub(super) struct SeatRecordCache {
    entries: BTreeMap<PathBuf, CachedRecord>,
}

impl SeatRecordCache {
    pub(super) fn retain_names(&mut self, register: &Register, names: &BTreeSet<String>) {
        let keep: BTreeSet<PathBuf> = names.iter().map(|s| register.own_path(s)).collect();
        self.entries.retain(|path, _| keep.contains(path));
    }

    pub(super) fn invalidate(&mut self, path: &Path) {
        self.entries.remove(path);
    }

    pub(super) fn fill_reading(&self, reading: fleetd_infra::heap::Reading) -> fleetd_infra::heap::Reading {
        let bytes: u64 = self.entries.iter()
            .map(|(p, (_, file_len, _))| p.as_os_str().len() as u64 + *file_len + 128)
            .sum();
        reading.entries(self.entries.len()).bytes(bytes).estimate()
    }
}

/// Tick-local memoized wrapper over [`DutyRecipeSettings`], avoiding repeated `settings.json` stat +
/// `lapsed_keys` scans across dozens of seats within a single clock pass.
struct CachedRecipeSettings<'a> {
    inner: DutyRecipeSettings<'a>,
    memo: std::cell::RefCell<BTreeMap<String, crate::recipe::Lookup>>,
}

impl<'a> CachedRecipeSettings<'a> {
    fn new(global: &'a Path) -> Self {
        Self { inner: DutyRecipeSettings { global }, memo: std::cell::RefCell::new(BTreeMap::new()) }
    }
}

impl crate::recipe::Settings for CachedRecipeSettings<'_> {
    fn setting(&self, key: &str) -> crate::recipe::Lookup {
        if let Some(hit) = self.memo.borrow().get(key) {
            return hit.clone();
        }
        let got = self.inner.setting(key);
        self.memo.borrow_mut().insert(key.to_owned(), got.clone());
        got
    }
}

/// Validate `lifecycle::episode` over only the three keys it inspects (`wall_park`, `harness`, `seat`),
/// avoiding cloning the full seat record map on every tick.
fn episode_for_record(record: &Map<String, Value>) -> Result<Option<crate::lifecycle::Episode>, String> {
    let Some(held) = record.get(crate::lifecycle::PARK_FIELD) else {
        return Ok(None);
    };
    let mut mini = Map::with_capacity(3);
    mini.insert(crate::lifecycle::PARK_FIELD.to_owned(), held.clone());
    if let Some(h) = record.get("harness") {
        mini.insert("harness".to_owned(), h.clone());
    }
    if let Some(s) = record.get("seat") {
        mini.insert("seat".to_owned(), s.clone());
    }
    crate::lifecycle::episode(&Value::Object(mini))
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct QuietObserveKey {
    screen_len: usize,
    screen_sha256: String,
    pattern: Option<String>,
    turn_end: Option<&'static str>,
    zone: Option<String>,
    tail_lines: Option<i64>,
}

fn quiet_observe_cache() -> &'static std::sync::Mutex<BTreeMap<(PathBuf, String), QuietObserveKey>> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<BTreeMap<(PathBuf, String), QuietObserveKey>>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(Default::default)
}

/// The config home `record` starts on and the account that home's login names (`.claude.json`), for the wall door's
/// entry: the wall is that account's, and a home moved off it (autoswitch's switch) ends the rest ([`crate::walldoor::Wall`]).
/// None for a non-native-Claude seat (claude-proxy and vendor-cli spend another login), a remote seat (its home lives on
/// another host), a record with no home, a home whose login names no email account, an excluded home
/// (`switchrule.excluded_homes`), or unreadable settings.
fn wall_login(record: &Map<String, Value>, settings: &dyn crate::recipe::Settings) -> Option<(String, String)> {
    if crate::census::remote_node(&Value::Object(record.clone())).is_some() {
        return None;
    }
    let harness = record.get("harness").and_then(Value::as_str).unwrap_or(crate::recipe::CLAUDE_NATIVE);
    if !matches!(harness, "claude" | crate::recipe::CLAUDE_NATIVE) {
        return None;
    }
    let home = record.get("config_home").and_then(Value::as_str).map(str::trim).filter(|h| !h.is_empty())?;
    let account = crate::rehome::account_of(std::path::Path::new(home))?;
    if !account.contains('@') {
        return None;
    }
    let excluded = match settings.setting("switchrule.excluded_homes") {
        crate::recipe::Lookup::Value(v @ Value::Array(_)) => crate::rehome::words(Some(&v)),
        crate::recipe::Lookup::Absent => Vec::new(),
        crate::recipe::Lookup::Value(_) | crate::recipe::Lookup::Unreadable(_) => return None,
    };
    if excluded.iter().any(|e| e.eq_ignore_ascii_case(&account)) {
        return None;
    }
    Some((home.to_owned(), account))
}

fn quiet_observe_key(
    record: &Map<String, Value>,
    settings: &dyn crate::recipe::Settings,
    screen: &str,
) -> Option<QuietObserveKey> {
    let pattern = crate::recipe::wall_regex(record, settings).ok()?;
    let zone = crate::recipe::wall_zone(record, settings).ok()?;
    let tail_lines = match settings.setting("seats.wall_tail_lines") {
        crate::recipe::Lookup::Value(v) => v.as_i64(),
        crate::recipe::Lookup::Absent => None,
        crate::recipe::Lookup::Unreadable(_) => return None,
    };
    Some(QuietObserveKey {
        screen_len: screen.len(),
        screen_sha256: fleetd_infra::crypto::sha256_hex(screen.as_bytes()),
        pattern,
        turn_end: crate::recipe::turn_end(record),
        zone,
        tail_lines,
    })
}

fn prune_quiet_observe_cache(state_root: &Path, live_names: &BTreeSet<String>) {
    if let Ok(mut cache) = quiet_observe_cache().lock() {
        cache.retain(|(root, seat), _| root.as_path() != state_root || live_names.contains(seat));
    }
}

fn quiet_observe_hit(state_root: &Path, seat: &str, key: &QuietObserveKey) -> bool {
    quiet_observe_cache()
        .lock()
        .ok()
        .is_some_and(|cache| cache.get(&(state_root.to_path_buf(), seat.to_owned())) == Some(key))
}

fn quiet_observe_store(state_root: &Path, seat: &str, key: QuietObserveKey) {
    if let Ok(mut cache) = quiet_observe_cache().lock() {
        let map_key = (state_root.to_path_buf(), seat.to_owned());
        while cache.len() >= RECORD_CACHE_CAP && !cache.contains_key(&map_key) {
            let Some(first) = cache.keys().next().cloned() else { break };
            cache.remove(&first);
        }
        cache.insert(map_key, key);
    }
}

fn quiet_observe_evict(state_root: &Path, seat: &str) {
    if let Ok(mut cache) = quiet_observe_cache().lock() {
        cache.remove(&(state_root.to_path_buf(), seat.to_owned()));
    }
}

struct DoorPolicy {
    enabled: bool,
    min_s: f64,
    grace_s: f64,
}

impl DoorPolicy {
    fn read(settings: &dyn crate::recipe::Settings) -> Self {
        use crate::recipe::Lookup;
        let number = |key, default| match settings.setting(key) {
            Lookup::Value(Value::Number(n)) => n.as_f64().unwrap_or(default),
            _ => default,
        };
        Self {
            enabled: matches!(settings.setting(crate::walldoor::ENABLED_KEY), Lookup::Absent | Lookup::Value(Value::Bool(true))),
            min_s: number(crate::walldoor::MIN_KEY, 1800.0),
            grace_s: number("bones.seathealth.dated_wait_grace_s", crate::health::ApiSettings::default().dated_wait_grace_s),
        }
    }
}

struct QuotaReset {
    at: f64,
    spent: bool,
}

/// The explicit quota/rate wall phrases that make a hand's rest a WALL rest the wall door may resume at its date
/// ([`SeatsDuty::lapsed_walls`], [`SeatsDuty::wall_rest_for`]), matched in its reason, lowercased; a rest whose `kind` is
/// `wall` is one whatever its words. Bare `"limit"` is NOT matched so ordinary owner pauses (`"limit concurrency"`,
/// `"memory limit"`) stand; `"wall"` / `"walled"` require word boundaries and no preceding negation (`"firewall"`,
/// `"not a wall"`, `"no wall"` stand); `"429"` requires word boundaries.
const WALL_REST_WORDS: [&str; 11] = [
    "rate limit",
    "usage limit",
    "weekly limit",
    "daily limit",
    "credit limit",
    "spending limit",
    "free usage limit",
    "limit reached",
    "quota",
    "free message",
    "used up",
];

fn has_ascii_word(haystack: &str, needle: &str) -> bool {
    let bytes = haystack.as_bytes();
    let mut from = 0;
    while let Some(rel) = haystack[from..].find(needle) {
        let start = from + rel;
        let end = start + needle.len();
        let before_ok = start == 0 || !bytes[start - 1].is_ascii_alphanumeric();
        let after_ok = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if before_ok && after_ok {
            return true;
        }
        from = start + 1;
    }
    false
}

fn has_unnegated_wall(haystack: &str) -> bool {
    let bytes = haystack.as_bytes();
    let mut from = 0;
    while let Some(rel) = haystack[from..].find("wall") {
        let start = from + rel;
        let end = start + 4;
        let after = if haystack[end..].starts_with("ed") { end + 2 } else { end };
        let before_ok = start == 0 || !bytes[start - 1].is_ascii_alphanumeric();
        let after_ok = after == bytes.len() || !bytes[after].is_ascii_alphanumeric();
        if before_ok && after_ok {
            let prefix = &haystack[..start];
            let clause = prefix.rsplit([';', '.', ',', ':', '\n', '—']).next().unwrap_or(prefix);
            let tokens: Vec<&str> = clause
                .split(|c: char| !c.is_ascii_alphanumeric())
                .filter(|w| !w.is_empty())
                .collect();
            let negated = matches!(tokens.as_slice(), [.., "no" | "not" | "without" | "non"] | [.., "not" | "without", "a" | "an" | "the"]);
            if !negated {
                return true;
            }
        }
        from = start + 1;
    }
    false
}

fn wall_reason_word(because: &str) -> Option<&'static str> {
    let words = because.to_lowercase();
    if let Some(phrase) = WALL_REST_WORDS.iter().find(|w| words.contains(**w)) {
        return Some(*phrase);
    }
    if has_ascii_word(&words, "429") {
        return Some("429");
    }
    if has_unnegated_wall(&words) {
        return Some("wall");
    }
    None
}

/// The seat tiers (the token board's tier table, [`crate::tiers`]) whose walled seats come back by themselves when a hand
/// rests them open-ended ([`SeatsDuty::wall_rest_for`]). When `tier-table.json` is present on disk, seats whose tier is
/// unknown or not listed fail closed (their owner pause stands); an empty list is the rollback (every open-ended rest is
/// an owner's pause again).
pub(crate) const WALL_BACK_TIERS_KEY: &str = "seats.wall_back_tiers";
const WALL_BACK_TIERS_DEFAULT: [&str; 2] = ["scheduled", "always-on"];
/// Seconds an open-ended rest whose reason names a wall but no date rests before the wall door reads its seat again.
pub(crate) const WALL_UNDATED_KEY: &str = "seats.wall_rest_undated_s";
const WALL_UNDATED_DEFAULT: f64 = 21_600.0;

impl SeatsDuty {
    pub(crate) fn wall_rest_for(&self, seat: &str, because: &str, now: f64) -> Option<(f64, String)> {
        use crate::wake::{read, rest, Reader};
        let tiers: Vec<String> = match read_setting(&self.global_dir, WALL_BACK_TIERS_KEY) {
            Some(Value::Array(words)) => words.iter().filter_map(Value::as_str).map(str::trim).filter(|w| !w.is_empty()).map(str::to_owned).collect(),
            _ => WALL_BACK_TIERS_DEFAULT.iter().map(|w| (*w).to_owned()).collect(),
        };
        let named = wall_reason_word(because);
        if tiers.is_empty() || !now.is_finite() || (named.is_none() && because != rest::UNSAID) {
            return None;
        }
        let tier_path = self.global_dir.join("token-board").join("tier-table.json");
        let tier_table_present = !matches!(std::fs::symlink_metadata(&tier_path), Err(e) if e.kind() == std::io::ErrorKind::NotFound);
        if tier_table_present {
            let record = self.register().get_map(seat).ok().flatten().unwrap_or_default();
            let table = crate::tiers::load_tier_table(&self.global_dir);
            if !crate::tiers::seat_tier(&table, seat, &record)
                .is_some_and(|tier| tiers.iter().any(|t| t.eq_ignore_ascii_case(tier)))
            {
                return None;
            }
        }
        if let Some(end) = crate::walldoor::Door::new(&self.global_dir).wall_end_of(seat).filter(|end| end.is_finite() && *end > now) {
            return Some((end, format!("the wall door holds it walled until {}", rest::epoch_ts(end))));
        }
        if let Reader::Read(standing) = read::rest_record(&self.global_dir, seat) {
            if let Some(end) = standing.until.filter(|end| *end > now && standing.ended.is_none() && wall_rest(&standing)) {
                return Some((end, format!("its wall rest by {} runs until {}", standing.by, rest::epoch_ts(end))));
            }
        }
        let named = named?;
        let undated = match read_setting(&self.global_dir, WALL_UNDATED_KEY) {
            Some(Value::Number(n)) => n.as_f64().filter(|s| s.is_finite() && *s > 0.0).unwrap_or(WALL_UNDATED_DEFAULT),
            _ => WALL_UNDATED_DEFAULT,
        };
        let at = now + undated;
        Some((at, format!("its reason names a wall (\"{named}\") and no date, so it is read again at {} ({WALL_UNDATED_KEY})", rest::epoch_ts(at))))
    }
}

fn wall_rest(rested: &crate::wake::rest::RestRecord) -> bool {
    rested.kind.as_deref() == Some("wall") || wall_reason_word(&rested.because).is_some()
}

/// The wall memory keeps only the seats the register still names. A seat the register no longer names has no turn
/// the pass could take; its owed turn, kept in the wall door's record since step 2b, is dropped by the pass itself.
pub(super) fn forget_gone_seats(walls: &mut crate::health::WallWatcher, names: &BTreeSet<String>) {
    walls.notified.retain(|seat, _| names.contains(seat));
}

impl<'a> ParkSeams<'a> {
    pub(crate) fn new(duty: &'a SeatsDuty, register: &'a Register, fleet_held: Option<&'a dyn Fn() -> Option<bool>>, waker: Option<DutyWaker<'a>>, pager: Option<&'a crate::wallturn::Pager<'a>>, now: f64) -> Self {
        ParkSeams { duty, register, fleet_held, waker, pager, now }
    }

    /// The freezer's spec for one seat: the wall-hold front's own shape over this duty's home (`<home>/_global`).
    fn freeze_spec(&self, seat: &str) -> Result<crate::wallfront::FrontSpec, String> {
        let global = &self.duty.global_dir;
        let home = global.parent().filter(|_| global.file_name().is_some_and(|n| n == "_global")).ok_or_else(|| format!("the fleet global {} is not <home>/_global, so no freeze record can be placed", global.display()))?;
        let settings = read_settings_map(global).map(|m| m.into_iter().collect()).unwrap_or_default();
        Ok(crate::wallfront::FrontSpec { seat: seat.to_owned(), upstream_port: 0, port: 0, route: PathBuf::new(), fleet_home: home.to_path_buf(), state_root: self.duty.state_root.clone(), chat_dir: self.duty.chat_dir.clone().unwrap_or_default(), settings })
    }

    fn freezer(&self) -> crate::wallfront::NativeFreezer { crate::wallfront::NativeFreezer { proc_root: self.duty.proc_root.clone() } }

    fn birth(&self, pid: i64) -> Option<u64> {
        let pid = i32::try_from(pid).ok()?;
        crate::wake::rebind::proc_birth_identity(&self.duty.proc_root, pid)?.strip_prefix("proc:")?.parse().ok()
    }
}

struct WorkerRoster;

impl fleetd_infra::duty::Roster for WorkerRoster {
    fn known(&self, _: &str) -> Option<bool> { None }
}

impl crate::wallpark::Seams for ParkSeams<'_> {
    fn register(&self) -> &Register { self.register }
    fn chat_dir(&self) -> Option<&Path> { self.duty.chat_dir.as_deref() }
    fn setting(&self, key: &str) -> crate::recipe::Lookup {
        use crate::recipe::Settings;
        DutyRecipeSettings { global: &self.duty.global_dir }.setting(key)
    }

    fn lease_free(&self, seat: &str, _record: &Map<String, Value>) -> Option<bool> {
        let root = &self.duty.global_dir;
        let settings = read_settings_cached(root).ok()?;
        let path = fleetd_infra::claimsbook::path_in(root, &settings).ok()?;
        let book = match fleetd_infra::fs::read_regular(&path) {
            Ok(bytes) => { let Value::Object(book) = fleetd_infra::json::decode_strict(&bytes).ok()? else { return None }; book }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Map::new(),
            Err(_) => return None,
        };
        for (_, grant) in book.iter().filter(|(k, _)| k.as_str() != "_fence") {
            let row = grant.as_object()?;
            if row.get("exp_wall").is_some_and(|w| w.as_f64().is_none_or(|f| !f.is_finite())) { return None; }
            if row.get("holder").and_then(Value::as_str) == Some(seat) && fleetd_infra::claimsbook::live(grant, self.now) { return Some(false); }
        }
        if let Some((_, dir)) = self.register.try_index().ok()?.get(seat) {
            match fleetd_infra::fs::read_regular(&Path::new(dir).join("desired-down.json")) {
                Ok(bytes) => return match fleetd_infra::json::decode_strict(&bytes) { Ok(Value::Object(_)) => Some(false), _ => None },
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => return None,
            }
        }
        Some(true)
    }

    fn fleet_held(&self) -> Option<bool> {
        match self.fleet_held {
            Some(read) => read(),
            None => crate::admission::fleet_held(self.duty.global()),
        }
    }

    fn rest_holds(&self, seat: &str, now: f64) -> Result<bool, String> {
        match crate::wake::read::rest_record(&self.duty.global_dir, seat) {
            crate::wake::Reader::Unknown(why) => Err(why.to_string()),
            crate::wake::Reader::Read(rest) => Ok(!crate::wake::rest::over(&rest, now)),
            crate::wake::Reader::Absent => Ok(false),
        }
    }

    fn facts(&self, seat: &str, _now: f64) -> crate::wallpark::Facts {
        let Ok((_, f)) = self.duty.verdict_with(seat, &self.duty.walk_census(), &self.duty.proc_root) else { return crate::wallpark::Facts::default() };
        let word = |fact: &crate::Fact| fact.as_word().map(str::to_owned);
        let flag = |fact: &crate::Fact| match fact { crate::Fact::Bool(b) => Some(*b), _ => None };
        crate::wallpark::Facts { program: word(&f.program), line: word(&f.line), turn: word(&f.turn), retired: flag(&f.retired), paused: flag(&f.paused), frozen: flag(&f.frozen), saved: flag(&f.saved), settings: word(&f.settings) }
    }

    fn census(&self, seat: &str) -> Result<Vec<crate::wallpark::Row>, String> {
        let census = self.duty.walk_census();
        if !census.complete() {
            return Err("the process census did not read complete".into());
        }
        let pids = census.by_seat.get(seat).cloned().unwrap_or_default();
        if pids.is_empty() { census.absence(seat)?; }
        Ok(census.rows.iter().filter(|r| pids.contains(&r.pid)).map(|r| crate::wallpark::Row {
            pid: i64::from(r.pid), session: r.session.clone(), home: r.home.clone(), comm: r.comm.clone(), child: r.child, headless: r.headless, pane: r.pane.clone(), leader: r.leader.map(i64::from),
        }).collect())
    }

    fn starttime(&self, pid: i64) -> Option<u64> { self.birth(pid) }

    fn panes(&self, _host: Option<&str>) -> Result<Vec<crate::wallpark::Pane>, String> {
        Ok(self.duty.read_panes()?.into_iter().map(|p| crate::wallpark::Pane { handle: p.handle, alive: p.alive, leader: p.leader.map(i64::from) }).collect())
    }

    fn pane_wall(&self, _seat: &str, record: &Map<String, Value>, now: f64) -> Option<crate::wallpark::Reset> {
        let tail = self.duty.pane_tail(record, 200, now, true).0?;
        let zone = crate::recipe::wall_zone(record, &DutyRecipeSettings { global: &self.duty.global_dir }).ok().flatten();
        crate::health::wall_of(&tail, now, zone.as_deref()).map(|at| crate::wallpark::Reset { at, zone })
    }

    fn freeze(&self, seat: &str, until: f64, because: &str, now: f64, _record: &Map<String, Value>, _process: crate::wallpark::Birth) -> Result<(), String> {
        use crate::wallfront::Freezer;
        match self.freezer().freeze(&self.freeze_spec(seat)?, until, because, now)? {
            Some(_) => Ok(()),
            None => Err(format!("no agents slice holds {seat}'s tree on this box")),
        }
    }

    fn freeze_retained(&self, seat: &str) -> Result<bool, String> {
        use crate::wallfront::Freezer;
        let spec = self.freeze_spec(seat)?;
        self.freezer().read(&spec.global_dir(), &spec.freeze_record_dir(), seat).map(|rec| rec.is_some())
    }

    fn thaw(&self, seat: &str) -> (Option<bool>, Option<String>) {
        use crate::wallfront::Freezer;
        match self.freeze_spec(seat).and_then(|spec| self.freezer().thaw(&spec, self.now)) {
            Ok(done) => (Some(done), None),
            Err(why) => (Some(false), Some(why)),
        }
    }

    fn stop_pane(&self, seat: &str, record: &Map<String, Value>) -> Result<(), String> {
        let rec = crate::SeatRecord::from_bytes(&serde_json::to_vec(record).map_err(|e| e.to_string())?).map_err(|e| format!("{seat}'s record does not read: {e}"))?;
        let census = self.duty.walk_census();
        let pids = census.by_seat.get(seat).cloned().unwrap_or_default();
        let mine: Vec<&crate::census::Row> = census.rows.iter().filter(|r| pids.contains(&r.pid)).collect();
        let view = crate::gather::process_view(&census, seat, &mine);
        let handle = record.get("handle").and_then(Value::as_str).filter(|h| !h.is_empty());
        let pane = match handle { Some(h) => self.duty.read_panes().map_err(|e| format!("{seat}'s pane inventory is UNKNOWN: {e}"))?.into_iter().find(|p| p.alive && p.handle == h), None => None };
        let live = pane.is_some();
        let plan = crate::lifecycle::stop_plan(&rec, &view, live)?;
        if let Some(why) = pane.and_then(|p| census.held_by_stranger(seat, &p.handle, p.leader.map(i64::from))) {
            return Err(format!("{seat} was not stopped: {why}"));
        }
        if !plan.had {
            return Ok(());
        }
        if let (true, Some(handle)) = (live, handle) {
            let host = resolve_host(self.duty, record.get("pane_host").and_then(Value::as_str), "park")?;
            let pane = host.list(None).map_err(|e| format!("{seat}'s pane inventory is UNKNOWN: {e}"))?.into_iter().find(|p| p.handle == handle && p.live());
            let Some(pane) = pane else { return Err(format!("{seat} was not stopped: its pane {handle} went while it was asked")) };
            crate::relaunchstop::proven_pane(host.as_ref(), seat, record, &census, &self.duty.proc_root, &pane).map_err(|why| format!("{seat} was not stopped: {why}"))?;
            let was = super::relaunch::door_ending(self.duty, seat, record, "the wall park");
            if let Err(e) = host.close_proven(&pane) {
                super::relaunch::door_kept(self.duty, seat, was);
                return Err(format!("{seat}'s pane {handle} did not stop: {e}"));
            }
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(crate::lifecycle::EXIT_WAIT_S);
        loop {
            let left: Vec<i64> = plan.pids.iter().copied().filter(|pid| self.birth(*pid).is_some()).collect();
            if left.is_empty() {
                super::relaunch::door_stopped(self.duty, seat, record, None);
                self.duty.invalidate_census_cache();
                return Ok(());
            }
            if std::time::Instant::now() >= deadline {
                return Err(format!("{seat}'s window did not end: pid {} still runs", left.iter().map(i64::to_string).collect::<Vec<_>>().join(", ")));
            }
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
    }

    /// The wake's relaunch is `fleet seat relaunch SEAT` as the wall worker: a gone seat starts on its own session (a
    /// vendor CLI on its recorded recipe), under every refusal that verb makes.
    fn relaunch(&self, seat: &str) -> Result<(), String> {
        let caller = json!({"name": crate::wallturn::SENDER, "capabilities": ["seats.manage"]});
        let request = Map::from_iter([("words".to_owned(), json!(["seat", "relaunch", seat]))]);
        let call = Call { op: WORDS_OP, request: &request, caller: Some(&caller), roster: &WorkerRoster, deadline: std::time::Instant::now() + std::time::Duration::from_secs(120) };
        let answer = relaunch_seat(self.duty, &call, &[seat.to_owned()], RelaunchAnswer::AtEnd);
        self.duty.invalidate_census_cache();
        if answer.rc == 0 { Ok(()) } else { Err(answer.lines.into_iter().chain(answer.notes).collect::<Vec<_>>().join(" ")) }
    }

    fn look(&self, seat: &str, line: &str, key: &str, stated: f64) -> (String, String) {
        let knobs = crate::wallturn::Knobs::read(&DutyRecipeSettings { global: &self.duty.global_dir });
        let id = self.register.get_map(seat).ok().flatten()
            .and_then(|r| crate::lifecycle::episode(&Value::Object(r)).ok().flatten()).map(|e| e.id);
        let fleet_held = || crate::wallpark::Seams::fleet_held(self);
        let waking = id.as_deref().map(|id| WatchWake { seat, id, now: self.now, fleet_held: Some(&fleet_held) });
        let bound = self.waker.map(|w| DutyWaker { waking: waking.as_ref(), ..w });
        crate::wallturn::type_continue(bound.as_ref().map(|w| w as &dyn crate::wallturn::Waker), seat, line, key, stated, knobs.tolerance_s)
    }

    fn page(&self, record: &Map<String, Value>, seat: &str, stated: f64, misses: i64, status: &str, detail: &str, key: &str) -> Option<String> {
        crate::wallturn::page_missed_turn(self.pager, record, seat, stated, misses, status, detail, key)
    }

    fn progress(&self, seat: &str, record: &Map<String, Value>, since: f64) -> Option<(f64, String)> {
        self.duty.seat_progress(seat, record, since)
    }
}

const PANE_WALL_LINES: usize = 200;

impl DutyWaker<'_> {
    fn ledger_path(&self, seat: &str) -> Option<PathBuf> {
        self.duty.chat_dir.as_deref().map(|chat| crate::wake::panewake::ledger_path(chat, seat))
    }
}

impl crate::wallturn::Waker for DutyWaker<'_> {
    fn restore_told(&self, seat: &str, told: &str) {
        if let Ok(mut walls) = self.duty.walls.lock() {
            walls.notified.entry(seat.to_owned()).or_insert_with(|| told.to_owned());
        }
    }

    fn ask(&self, seat: &str, line: &str, key: &str, rest_at: f64) -> Result<Option<(String, String)>, String> {
        DutyWaker { asking: Some(rest_at), ..*self }.resume(seat, line, key)
    }

    fn typed_rows(&self, seat: &str) -> BTreeMap<String, Value> {
        self.ledger_path(seat).map(|p| crate::wake::panewake::Ledger::lenient(crate::wake::read::read_regular(&p)).rows).unwrap_or_default()
    }

    // writes: fleet's own
    fn resume(&self, seat: &str, line: &str, key: &str) -> Result<Option<(String, String)>, String> {
        let Some(record) = self.register.get_map(seat).map_err(|e| e.to_string())? else { return Ok(None) };
        let Some(handle) = record.get("handle").and_then(Value::as_str).filter(|h| !h.is_empty()) else { return Ok(None) };
        let path = self.ledger_path(seat);
        let mut ledger = path.as_ref().map(|p| crate::wake::panewake::Ledger::lenient(crate::wake::read::read_regular(p))).unwrap_or_default();
        let census = self.duty.walk_census();
        let not_running = std::cell::Cell::new(false);
        // The end of the seat's newest turn, from its CLI's own store ([`crate::opencodestore`]); None sends the turn to the
        // sensors below: another program, a turn still running, or a store that does not read.
        let own_end = |record: &Map<String, Value>| crate::opencodestore::seat_ended(&self.duty.global_dir, seat, record);
        let running = |facts: &crate::state::Facts| {
            if facts.program == crate::Fact::word(crate::state::RUNNING) { return None; }
            if facts.program == crate::Fact::word(crate::state::NOT_RUNNING) { not_running.set(true); }
            Some(facts.details.get("program").cloned().filter(|w| !w.is_empty()).unwrap_or_else(|| "no live CLI process of this seat".to_owned()))
        };
        let turn = |record: &Map<String, Value>| {
            if let Some(end) = own_end(record) {
                let (_, facts) = self.duty.verdict_with(seat, &census, &self.duty.proc_root)?;
                if let Some(why) = running(&facts) { return Ok(("not-running".to_owned(), why)); }
                return Ok(match end.error {
                    Some(why) => (crate::state::TURN_ERRORED.to_owned(), format!("its own store says its last turn failed: {why}")),
                    None => (crate::state::TURN_BETWEEN.to_owned(), "its own store says its last turn ended".to_owned()),
                });
            }
            // A vendor CLI with no hook session has no hook/transcript sensor: its turn sensor IS its screen (the idle marker
            // the fact pass reads), so its wall wake reads that, never "unknown". A Devin seat reads its screen whatever its
            // record names: the session there is its lock's (crate::devinstore::locked_session), and a hook record gone quiet
            // behind a wall reads unknown, the same silence.
            let unhooked_vendor = record.get("harness").and_then(Value::as_str) == Some(crate::recipe::VENDOR_CLI)
                && (record.get("session").and_then(Value::as_str).is_none_or(|s| s.trim().is_empty())
                    || crate::recipe::program_row(record).is_some_and(|f| f.name == "devin"));
            if self.waking.is_some() && !unhooked_vendor {
                // verdict_with's lightweight facts do not read turn counters. Use the seat's
                // hook/transcript sensor, not the fact that its pane or process exists.
                use crate::gather::{keys, session_hook_turn};
                let current = UtcTimestamp::now().ok_or("current wall clock did not read")?.as_unix_f64();
                let settings = read_settings_map(&self.duty.global_dir)?;
                let number = |key: &str| match settings.get(key) {
                    Some(v) => v.as_f64().filter(|v| v.is_finite() && *v >= 0.0).ok_or_else(|| format!("setting {key} did not read")),
                    None => match key {
                        keys::TRANSCRIPT_TAIL_BYTES => Ok(262_144.0),
                        keys::IDLE_OWING_S => Ok(600.0),
                        keys::HOOK_RECENT_S => Ok(300.0),
                        crate::working::WORKING_WRITE_S => Ok(crate::working::WORKING_WRITE_DEFAULT_S),
                        _ => Err(format!("setting {key} is missing")),
                    },
                };
                let (word, why) = match record.get("session").and_then(Value::as_str) {
                    Some(session) => session_hook_turn(&self.duty.global_dir, session, current, record,
                        number(keys::IDLE_OWING_S)?, number(keys::HOOK_RECENT_S)?, number(keys::TRANSCRIPT_TAIL_BYTES)? as u64,
                        number(crate::working::WORKING_WRITE_S)?),
                    None => (None, "the seat record names no session".to_owned()),
                };
                let turn = match word {
                    Some("IDLE") => crate::state::TURN_BETWEEN,
                    Some("ERRORED") => crate::state::TURN_ERRORED,
                    Some("BUSY") => crate::state::TURN_MID,
                    Some(w) if w == crate::working::WORKING => crate::state::TURN_MID,
                    _ => "unknown",
                };
                return Ok((turn.to_owned(), why));
            }
            let (_, facts) = self.duty.verdict_with(seat, &census, &self.duty.proc_root)?;
            if let Some(why) = running(&facts) { return Ok(("not-running".to_owned(), why)); }
            Ok((facts.turn.as_word().unwrap_or("unknown").to_owned(), facts.details.get("turn").cloned().unwrap_or_default()))
        };
        let clock = std::cell::Cell::new(self.now);
        let holds = DutyHolds { duty: self.duty, register: self.register, waking: self.waking, asking: self.asking };
        let before = ledger.rows.clone();
        let refused = own_end(&record).and_then(|end| end.prompt);
        let (line, helpers_told): (String, Box<dyn FnOnce() + Send>) = if self.asking.is_some() {
            (line.to_owned(), Box::new(|| ()))
        } else {
            self.duty.with_helpers(seat, &record, line)
        };
        let out = crate::wake::panewake::continue_pane_over(
            seat, &record, &|| self.register.get_map(seat).ok().flatten(), self.host_name, handle,
            &|r| {
                if crate::census::remote_node(&Value::Object(r.clone())).is_some() { return None; }
                let bound_host = r.get("pane_host").and_then(Value::as_str);
                if bound_host.is_some_and(|h| h != self.host_name) { return None; }
                if self.waking.is_some() && bound_host != Some(self.host_name) { return None; }
                r.get("handle").and_then(Value::as_str).filter(|h| !h.is_empty()).map(|h| (self.host_name.to_owned(), h.to_owned()))
            },
            &turn, Some(&holds), self.host, self.settings, &mut ledger, &line, key,
            &mut || clock.get(), &mut |dt| { clock.set(clock.get() + dt); std::thread::sleep(fleetd_infra::time::safe_duration_secs(dt)); },
            refused.as_deref(),
        );
        if matches!(out.status, "sent" | "noticed" | "stuck") || ledger.rows != before {
            if let (Some(p), Ok(bytes)) = (path, ledger.to_bytes()) {
                let _ = p.parent().map(std::fs::create_dir_all);
                let _ = fleetd_infra::fs::replace_atomic(&p, &bytes, fleetd_infra::fs::ReplaceOptions { mode: 0o600 });
            }
        }
        if out.status == "sent" { helpers_told(); }
        if out.status == "busy" && not_running.get() {
            return Ok(None);
        }
        Ok(Some((out.status.to_owned(), out.why)))
    }
}

impl SeatsDuty {
    /// Share the mounted door's task notices and ticket census. Only its tick resumes seats.
    pub fn bind_pane_door(&self, door: crate::walldoor::Door, landfast: PathBuf) -> Result<(), String> {
        self.pane_door.set((door, landfast)).map_err(|_| "wall door already bound".to_owned())
    }

    /// The wall `seat`'s own CLI store states ([`crate::opencodestore::wall`]); None: read its screen.
    pub(super) fn own_wall(&self, seat: &str, record: &Map<String, Value>, settings: &dyn crate::recipe::Settings, now: f64) -> Option<crate::health::WallReset> {
        crate::opencodestore::wall(&self.global_dir, seat, record, crate::recipe::wall_regex(record, settings).ok()?.as_deref(), now)
    }

    pub fn pane_wall(&self, seat: &str, now: f64) -> Result<Option<String>, String> {
        let record = self.register().get_map(seat).map_err(|e| format!("the register did not read: {e}"))?.ok_or("no seat record")?;
        let (tail, why) = self.pane_tail(&record, PANE_WALL_LINES, now, true);
        let tail = tail.ok_or_else(|| why.unwrap_or_else(|| "its pane did not read".to_owned()))?;
        match crate::health::pane_line_state(&record, &DutyRecipeSettings { global: &self.global_dir }, &tail, now) {
            (crate::state::LINE_REFUSING, banner) => Ok(Some(banner)),
            (crate::state::LINE_CLEAR, _) => Ok(None),
            (_, why) => Err(why),
        }
    }

    pub(crate) fn meter_reset(&self, seat: &str, record: &Map<String, Value>, window: &str, now: f64) -> Option<f64> {
        self.quota_reset(seat, record, window, now, &DutyRecipeSettings { global: &self.global_dir }).map(|r| r.at)
    }

    fn quota_reset(&self, seat: &str, record: &Map<String, Value>, window: &str, now: f64, settings: &dyn crate::recipe::Settings) -> Option<QuotaReset> {
        use crate::recipe::Lookup;
        let label = match window { "daily" => "1d", "weekly" => "7d", _ => return None };
        if crate::recipe::program_row(record)?.name != "devin" || crate::census::remote_node(&Value::Object(record.clone())).is_some() { return None; }
        let seats_root = self.global_dir.join("seats");
        let data_home = record.get("agent_cmd").and_then(Value::as_str)
            .and_then(|cmd| crate::recipe::launch_env(cmd).into_iter().rev().find(|(name, _)| name == "XDG_DATA_HOME").map(|(_, v)| PathBuf::from(v)))
            .unwrap_or_else(|| seats_root.join(seat).join("devin-cli"));
        if !data_home.is_absolute() { return None; }
        let home = std::fs::canonicalize(data_home).ok()?;
        let relative = home.strip_prefix(std::fs::canonicalize(seats_root).ok()?).ok()?;
        let entry = relative.components().next()?.as_os_str().to_str()?;
        if relative != Path::new(entry).join("devin-cli") { return None; }
        let owner = self.register().get_map(entry).ok()?;
        let family = owner.as_ref().and_then(|r| r.get("family")).and_then(Value::as_str).filter(|f| !f.is_empty()).unwrap_or(entry);
        let snapshot = match settings.setting("planner.money_record") {
            Lookup::Value(Value::String(rel)) if !rel.trim().is_empty() => rel,
            Lookup::Absent => ".state/money-readers.json".to_owned(),
            _ => return None,
        };
        let snap: Value = serde_json::from_slice(&fleetd_infra::fs::read_regular(&self.global_dir.join(snapshot)).ok()?).ok()?;
        let names = |list: &Value, name: &str| list.as_array().is_some_and(|a| a.iter().any(|v| v.as_str() == Some(name)));
        let mut candidates = snap.get("readings")?.as_array()?.iter().filter(|r| {
            r["reader"] == "devin-user-status" && names(&r["families"], family)
                && r.get("seats").is_none_or(|seats| names(seats, entry))
        });
        let row = candidates.next()?;
        if candidates.next().is_some() || row["status"] != "ok" { return None; }
        let mut windows = row["windows"].as_array()?.iter().filter(|w| w["label"] == label);
        let w = windows.next()?;
        let at = w["reset_at"].as_f64()?;
        if windows.next().is_some() || !at.is_finite() || at <= now { return None; }
        // Planner meters::bounds("money"): two missed probes. Older snapshots with
        // no measurement time can still date a watch park, never a REST.
        let period = match settings.setting("moneyread.interval_s") {
            Lookup::Value(n) => n.as_f64()?,
            Lookup::Absent => 1800.0,
            _ => return None,
        };
        if row["account"].as_str()?.trim().is_empty() || w["source"] != "measured" || w["used_percent"].as_f64()? != 100.0 {
            return None;
        }
        // Only the legacy family-only format can date a watch park without a
        // timestamp. A partial modern row must not consume the banner at all.
        if row.get("measured_at").is_none() && row.get("seats").is_none() {
            return Some(QuotaReset { at, spent: false });
        }
        let ts = row["measured_at"].as_f64()?;
        (names(&row["seats"], entry) && period > 0.0 && (2.0 * period).is_finite()
            && ts > 0.0 && (0.0..=2.0 * period).contains(&(now - ts))).then_some(QuotaReset { at, spent: true })
    }

    pub(crate) fn wall_turn_typed_rows(&self, seat: &str) -> BTreeMap<String, Value> {
        self.chat_dir.as_deref()
            .map(|chat| crate::wake::panewake::Ledger::lenient(crate::wake::read::read_regular(&crate::wake::panewake::ledger_path(chat, seat))).rows)
            .unwrap_or_default()
    }

    pub(crate) fn resume_wall_turn(&self, seat: &str, line: &str, key: &str, now: f64) -> Result<Option<(String, String)>, String> {
        let rsettings = DutyRecipeSettings { global: &self.global_dir };
        let Some((name, host)) = crate::host::detect(&DutyHostSettings { global: &self.global_dir, state_root: &self.state_root }).map_err(|e| e.to_string())? else {
            return Ok(Some(("unbound".into(), "no pane host is bound here".into())));
        };
        let register = self.register();
        let waker = DutyWaker { duty: self, register: &register, host_name: &name, host: host.as_ref(), settings: &rsettings, now, waking: None, asking: None };
        crate::wallturn::Waker::resume(&waker, seat, line, key)
    }

    /// Read a single seat's record through the bounded stat-stamped record cache (zero full-register walk).
    pub fn seat_record(&self, seat: &str) -> Result<Option<Map<String, Value>>, crate::Error> {
        self.cached_seat_record(&self.register(), seat)
            .map(|opt| opt.map(|arc| (*arc).clone()))
    }

    pub(crate) fn cached_seat_record(&self, register: &Register, seat: &str) -> Result<Option<Arc<Map<String, Value>>>, crate::Error> {
        let now = fleetd_infra::time::unix_now_ns().map_or(0.0, |ns| ns as f64 * 1e-9);
        self.cached_seat_record_at(register, seat, now)
    }

    pub(super) fn cached_seat_record_at(&self, register: &Register, seat: &str, now: f64) -> Result<Option<Arc<Map<String, Value>>>, crate::Error> {
        let own_path = register.own_path(seat);
        let before = fleetd_infra::filecache::settled_file_at(&own_path, now);
        if let Some((stamp, true)) = before {
            if let Ok(cache) = self.seat_records.lock() {
                if let Some((cached_stamp, _, doc)) = cache.entries.get(&own_path) {
                    if *cached_stamp == stamp {
                        return Ok(Some(Arc::clone(doc)));
                    }
                }
            }
        }
        match register.get_map(seat) {
            Ok(Some(map)) => {
                let doc = Arc::new(map);
                if let Ok(mut cache) = self.seat_records.lock() {
                    if let Some((stamp, true)) = before {
                        if fleetd_infra::filecache::settled_file_at(&own_path, now).is_some_and(|(after, settled)| settled && after == stamp) {
                            while cache.entries.len() >= RECORD_CACHE_CAP && !cache.entries.contains_key(&own_path) {
                                if let Some(first) = cache.entries.keys().next().cloned() {
                                    cache.entries.remove(&first);
                                } else {
                                    break;
                                }
                            }
                            cache.entries.insert(own_path, (stamp, stamp.len, Arc::clone(&doc)));
                        } else {
                            cache.entries.remove(&own_path);
                        }
                    } else {
                        cache.entries.remove(&own_path);
                    }
                }
                Ok(Some(doc))
            }
            Ok(None) => {
                if let Ok(mut cache) = self.seat_records.lock() {
                    cache.entries.remove(&own_path);
                }
                Ok(None)
            }
            Err(err) => {
                if let Ok(mut cache) = self.seat_records.lock() {
                    cache.entries.remove(&own_path);
                }
                Err(err)
            }
        }
    }

    pub fn wall_turns(&self, now: f64, pager: Option<&crate::wallturn::Pager<'_>>, fleet_held: Option<&dyn Fn() -> Option<bool>>) -> Vec<String> {
        use crate::wallturn::{Knobs, Owing, Waker};
        // Never create a REST without a mounted tick to end it.
        let mounted = self.pane_door.get();
        if self.walls.is_poisoned() { return vec!["wall turns: the wall memory is poisoned".into()]; }
        let rsettings = CachedRecipeSettings::new(&self.global_dir);
        let knobs = Knobs::read(&rsettings);
        let register = self.register();
        let names = match register.names() {
            Ok(names) => names,
            Err(err) => return vec![format!("wall turns: the seat register did not read: {err}")],
        };
        match self.walls.lock() {
            Ok(mut walls) => forget_gone_seats(&mut walls, &names),
            Err(_) => return vec!["wall turns: the wall memory is poisoned".into()],
        }
        let mut lines = Vec::new();
        // THE OWED TURNS ARE KEPT, NOT REMEMBERED (wall tooth fault d): each stated wall's owed turn is read from the wall
        // door's record (`owed_turn` on the seat's entry, [`crate::walldoor::Door::owed`]) at every pass and written back
        // at each change, so a fleetd restart between the owe and the reset still types it. A record that does not read
        // owes nothing new this pass and drops nothing it holds.
        let door_record = crate::walldoor::Door::new(&self.global_dir);
        let mut owing = match door_record.owed() {
            Some(owed) => Some(Owing { owed }),
            None => {
                lines.push("wall turns: wall-door.json does not read, so no owed wall turn was read or kept this pass".to_owned());
                None
            }
        };
        let keep = |seat: &str, owed: Option<&crate::wallturn::Owed>, lines: &mut Vec<String>| {
            if let Err(why) = door_record.keep_owed(seat, owed) {
                lines.push(format!("{seat}: its owed wall turn was not kept: {why}"));
            }
        };
        if let Some(owing) = owing.as_mut() {
            let gone: Vec<String> = owing.owed.keys().filter(|seat| !names.contains(*seat)).cloned().collect();
            for seat in gone {
                owing.owed.remove(&seat);
                keep(&seat, None, &mut lines);
            }
        }
        if let Ok(mut cache) = self.seat_records.lock() {
            cache.retain_names(&register, &names);
        }
        prune_quiet_observe_cache(&self.state_root, &names);
        let fs_now = fleetd_infra::time::unix_now_ns().map_or(0.0, |ns| ns as f64 * 1e-9);
        // Detect the pane host and list alive panes lazily ONLY when a seat actually needs them (due owed turn,
        // active `wall_park`, or an active `vendor-cli` seat with a handle): avoids unconditional Orca IPC,
        // daemon.log reads, and /proc reads every 5s when zero active vendor-cli seats exist.
        let mut host_slot: Option<Option<crate::host::DetectedHost>> = None;
        let mut alive_slot: Option<BTreeSet<String>> = None;
        let mut max_age_slot: Option<f64> = None;
        for seat in names {
            let Ok(Some(record)) = self.cached_seat_record_at(&register, &seat, fs_now) else { continue };
            let due_owed = owing.as_ref().and_then(|o| o.owed.get(&seat)).filter(|o| o.due(now)).cloned();
            if let Some(entry) = due_owed {
                let host = host_slot.get_or_insert_with(|| {
                    crate::host::detect(&DutyHostSettings { global: &self.global_dir, state_root: &self.state_root }).ok().flatten()
                });
                let duty_waker = host.as_ref().map(|(name, host)| DutyWaker { duty: self, register: &register, host_name: name, host: host.as_ref(), settings: &rsettings.inner, now, waking: None, asking: None });
                let waker = duty_waker.as_ref().map(|w| w as &dyn Waker);
                let mut one = Owing { owed: BTreeMap::from([(seat.clone(), entry)]) };
                if let Some((status, detail, lead)) = one.continue_owed(&seat, &record, now, &knobs, waker, pager) {
                    lines.push(format!("{seat}: wall-continue {status} - {detail}{}", lead.map(|l| format!(" (paged {l})")).unwrap_or_default()));
                }
                let updated = one.owed.remove(&seat).filter(|o| !o.done);
                keep(&seat, updated.as_ref(), &mut lines);
                if let Some(owing) = owing.as_mut() {
                    match updated {
                        Some(updated) => { owing.owed.insert(seat.clone(), updated); }
                        None => { owing.owed.remove(&seat); }
                    }
                }
            }
            let record = if record.contains_key(crate::lifecycle::PARK_FIELD) {
                let record = self.heal_renamed_park(&register, &seat, record, &mut lines);
                match episode_for_record(&record) {
                    Err(why) => {
                        lines.push(format!("{seat}: {why}"));
                        record
                    }
                    Ok(None) => record,
                    Ok(Some(held)) if !matches!(held.phase.as_str(), "parked" | "wake_due") => record,
                    Ok(Some(held)) => {
                        let reset_at = record
                            .get(crate::lifecycle::PARK_FIELD)
                            .and_then(|p| p.get("reset_at"))
                            .and_then(Value::as_f64);
                        let host = host_slot.get_or_insert_with(|| {
                            crate::host::detect(&DutyHostSettings { global: &self.global_dir, state_root: &self.state_root }).ok().flatten()
                        });
                        let duty_waker = host.as_ref().map(|(name, host)| DutyWaker { duty: self, register: &register, host_name: name, host: host.as_ref(), settings: &rsettings.inner, now, waking: None, asking: None });
                        let seams = ParkSeams::new(self, &register, fleet_held, duty_waker, pager, now);
                        let action = if reset_at.is_some_and(|at| now >= at) {
                            self.wall_park_due_held(&seams, &seat, &held, now)
                        } else if reset_at.is_some_and(|at| now < at) {
                            self.wall_park_ran_past_held(&seams, &seat, &held, now)
                        } else {
                            None
                        };
                        match action {
                            Some(line) => {
                                lines.push(line);
                                if let Ok(mut cache) = self.seat_records.lock() {
                                    cache.invalidate(&register.own_path(&seat));
                                }
                                let Ok(Some(fresh)) = register.get_map(&seat) else { continue };
                                Arc::new(fresh)
                            }
                            None => record,
                        }
                    }
                }
            } else {
                record
            };
            let vendor = record.get("harness").and_then(Value::as_str) == Some(crate::recipe::VENDOR_CLI);
            let gone = ["error", "retired", "archived"].iter().any(|k| record.get(*k).is_some_and(|v| !v.is_null() && v != &json!(false)));
            let handle = record.get("handle").and_then(Value::as_str).filter(|h| !h.is_empty());
            let (Some(handle), true, false) = (handle, vendor, gone) else { continue };
            let host = host_slot.get_or_insert_with(|| {
                crate::host::detect(&DutyHostSettings { global: &self.global_dir, state_root: &self.state_root }).ok().flatten()
            });
            let max_age = *max_age_slot.get_or_insert_with(|| self.pane_list_max_age_s());
            // The live host's list is the pane cache's own (one list serves the Tick's reads too); a test's bound panes stand in.
            let alive = alive_slot.get_or_insert_with(|| match (&self.panes_fn, host.as_ref()) {
                (None, Some((name, host))) => self.pane_tails.lock().ok()
                    .and_then(|mut t| t.list(name, host.as_ref(), now, max_age).ok())
                    .unwrap_or_default().into_iter().filter(|p| p.alive).map(|p| p.handle).collect(),
                _ => self.read_panes().unwrap_or_default().into_iter().filter(|p| p.alive).map(|p| p.handle).collect(),
            });
            let (true, Some((hname, host))) = (alive.contains(handle), host.as_ref()) else { continue };
            // A vendor pane is read again only when it wrote since its last read: a pane at its wall is quiet. A test's
            // bound pane list stands in for the host's (as `alive` above), so its pane is read straight from the host.
            let screen = match (&self.panes_fn, self.pane_tails.lock()) {
                (Some(_), _) => host.tail(handle, 200).map_err(|e| e.to_string()),
                (None, Ok(mut t)) => t.tail(hname, host.as_ref(), handle, 200, now, max_age, false),
                (None, Err(_)) => continue,
            };
            let Ok(screen) = screen else { continue };
            // current_wall consults this only for a timeless quota banner. Keep its
            // provenance through observation, before creating either kind of wake.
            let measured = std::cell::Cell::new(None);
            let meter = |window: &str| {
                let reset = self.quota_reset(&seat, &record, window, now, &rsettings)?;
                measured.set(Some(reset.spent));
                Some(reset.at)
            };
            let before = owing.as_ref().and_then(|o| o.owed.get(&seat).cloned());
            let own = self.own_wall(&seat, &record, &rsettings, now);
            let (at, banner, resume) = {
                let Ok(mut w) = self.walls.lock() else { return vec!["wall turns: the wall memory is poisoned".into()] };
                let watcher = &mut *w;
                let mut unowed = Owing::default();
                let owing = owing.as_mut().unwrap_or(&mut unowed);
                if own.is_none() && !watcher.notified.contains_key(&seat) {
                    if let Some(k) = quiet_observe_key(&record, &rsettings, &screen) {
                        if quiet_observe_hit(&self.state_root, &seat, &k) { continue; }
                        if crate::health::current_wall(&record, &rsettings, &screen, now, None).banner.is_none() {
                            quiet_observe_store(&self.state_root, &seat, k);
                            continue;
                        }
                    }
                }
                quiet_observe_evict(&self.state_root, &seat);
                // The CLI's own store keeps the second.
                let seen = match own {
                    Some(wall) => watcher.observe_read(&seat, wall, &screen, now),
                    None => watcher.observe(&seat, &record, &rsettings, &screen, now, Some(&meter)),
                };
                let Some(reset) = seen else { continue };
                let (Some(at), Some(banner)) = (reset.at, reset.banner) else { continue };
                // A restarted watcher can see a now-stale snapshot of a wall the
                // persistent door already owns. Never add a second wake for it.
                if let Some((door, _)) = mounted.filter(|_| measured.get().is_some()) {
                    match door.walled_until(&seat, now) {
                        Ok(true) => {
                            if owing.owed.remove(&seat).is_some() { keep(&seat, None, &mut lines); }
                            continue;
                        }
                        Err(why) => {
                            watcher.notified.remove(&seat);
                            lines.push(format!("{seat}: {why}"));
                            continue;
                        }
                        Ok(false) => {}
                    }
                }
                let resume = if measured.get() == Some(true) && crate::health::named_window(&banner).is_some()
                    && episode_for_record(&record).is_ok_and(|e| e.is_none_or(|p| crate::lifecycle::PARK_TERMINAL.contains(&p.phase.as_str()))) {
                    let policy = DoorPolicy::read(&rsettings);
                    crate::walldoor::eligible(policy.enabled, policy.min_s, at + policy.grace_s, now).filter(|t| *t >= at).zip(mounted)
                } else { None };
                if resume.is_some() {
                    owing.owed.remove(&seat);
                } else {
                    let digest = &fleetd_infra::crypto::sha256_hex(banner.as_bytes())[..16];
                    owing.owe(&seat, &format!("wall|{}|{digest}", at as i64), at, knobs.tolerance_s, now, &knobs);
                }
                (at, banner, resume.zip(watcher.notified.get(&seat).cloned()))
            };
            let after = owing.as_ref().and_then(|o| o.owed.get(&seat).cloned());
            if after != before {
                keep(&seat, after.as_ref(), &mut lines);
            }
            if let Some(((until, (door, landfast)), observed)) = resume {
                let tickets = crate::walldoor::tickets_of(landfast.clone());
                let tell = |_: &str, text: &str, key: &str| {
                    if let Some(pager) = pager {
                        if let Some(lead) = (pager.lead)(&record) { let _ = (pager.deliver)(&lead, text, key); }
                    }
                };
                let seams = crate::walldoor::Seams { lanes: &|_| (vec![], Some("no lane ledger is bound here".into())), tickets: &tickets,
                    stop: None, resume: None, waker: None, quiet: None, tell: &tell, hands: None };
                let wall = crate::walldoor::Wall { until, reading: &banner, since: now, meter: &|| Ok(until), login: None };
                let said = door.enter_pane(&seams, &seat, &wall, now, Some(&observed));
                // Do not consume the notification on a failed entry. An explicitly
                // released episode is recorded too and must not be entered again.
                if !door.held().is_some_and(|h| h.get(&seat).and_then(|r| r["until"].as_f64()) == Some(until)) {
                    if let Ok(mut w) = self.walls.lock() {
                        if w.notified.get(&seat) == Some(&observed) { w.notified.remove(&seat); }
                    }
                }
                lines.push(format!("{seat}: {said}"));
            } else {
                lines.push(format!("{seat}: a stated wall owes its turn at {}", crate::health::clock_hm(at)));
                if let Ok(mut cache) = self.seat_records.lock() {
                    cache.invalidate(&register.own_path(&seat));
                }
                let Ok(Some(fresh)) = register.get_map(&seat) else { continue };
                let duty_waker = host_slot.as_ref().and_then(|h| h.as_ref()).map(|(name, host)| DutyWaker { duty: self, register: &register, host_name: name, host: host.as_ref(), settings: &rsettings.inner, now, waking: None, asking: None });
                let seams = ParkSeams::new(self, &register, fleet_held, duty_waker, pager, now);
                lines.extend(self.wall_park_observe(&seams, &seat, &fresh, at, now));
            }
        }
        lines
    }

    /// A rename made before the rename re-bound the wall episode left an ENDED one bound to the seat's former name, which
    /// custody reads UNKNOWN ([`crate::lifecycle::heal_renamed_episode`]). This pass re-binds it, under the seat's custody
    /// fence over the record as it stands then, when the rename lineage and roster ([`record::former_names`]) own that name
    /// as this seat's. The lineage is read only for a record already in that shape. -> the record the rest of the pass reads.
    fn heal_renamed_park(&self, register: &Register, seat: &str, record: Arc<Map<String, Value>>, lines: &mut Vec<String>) -> Arc<Map<String, Value>> {
        let mut former: Option<Vec<String>> = None;
        let mut is_former = |name: &str| {
            former.get_or_insert_with(|| record::former_names(&self.global_dir, seat, &self.roster_view())).iter().any(|n| n.eq_ignore_ascii_case(name))
        };
        if crate::lifecycle::heal_renamed_episode(&record, &mut is_former).is_none() { return record; }
        type Healed = (String, Map<String, Value>);
        let healed = (|| -> Result<Option<Healed>, crate::Error> {
            let _fence = self.chat_dir.as_deref().map(|chat| record::enter_custody(chat, seat)).transpose()?;
            let Some(mut fresh) = register.get_map(seat)? else { return Ok(None) };
            let Some((was, held)) = crate::lifecycle::heal_renamed_episode(&fresh, &mut is_former) else { return Ok(None) };
            fresh.insert(crate::lifecycle::PARK_FIELD.into(), Value::Object(held));
            record::put_map(register, seat, &mut fresh)?;
            Ok(Some((was, fresh)))
        })();
        if let Ok(mut cache) = self.seat_records.lock() {
            cache.invalidate(&register.own_path(seat));
        }
        match healed {
            Ok(Some((was, fresh))) => {
                lines.push(format!("{seat}: its ended wall episode, bound to its former name {was}, re-bound to {seat}"));
                Arc::new(fresh)
            }
            Ok(None) => record,
            Err(err) => {
                lines.push(format!("{seat}: its ended wall episode, bound to a former name, did not re-bind: {err}"));
                record
            }
        }
    }

    /// Optional cgroup freeze/thaw seam for [`crate::walldoor::Door::with_freezer`], wrapping `NativeFreezer`.
    pub fn door_freezer(&self) -> crate::walldoor::FreezerSeam {
        let (global, state_root, chat_dir) = (
            self.global_dir.clone(),
            self.state_root.clone(),
            self.chat_dir.clone().unwrap_or_default(),
        );
        let spec_for = move |seat: &str| -> Result<crate::wallfront::FrontSpec, String> {
            let home = global.parent().filter(|_| global.file_name().is_some_and(|n| n == "_global"))
                .ok_or_else(|| format!("the fleet global {} is not <home>/_global, so no freeze record can be placed", global.display()))?;
            let settings = read_settings_map(&global).map(|m| m.into_iter().collect()).unwrap_or_default();
            Ok(crate::wallfront::FrontSpec {
                seat: seat.to_owned(), upstream_port: 0, port: 0, route: PathBuf::new(),
                fleet_home: home.to_path_buf(), state_root: state_root.clone(), chat_dir: chat_dir.clone(), settings,
            })
        };
        let (s1, s2, s3) = (spec_for.clone(), spec_for.clone(), spec_for);
        let proc_root = self.proc_root.clone();
        let freezer = move || crate::wallfront::NativeFreezer { proc_root: proc_root.clone() };
        let (f1, f2, f3) = (freezer.clone(), freezer.clone(), freezer);
        crate::walldoor::FreezerSeam {
            freeze: Arc::new(move |seat, until, because, now| {
                use crate::wallfront::Freezer;
                f1().freeze(&s1(seat)?, until, because, now).map(|got| got.is_some())
            }),
            retained: Arc::new(move |seat| {
                use crate::wallfront::Freezer;
                let spec = s2(seat)?;
                f2().read(&spec.global_dir(), &spec.freeze_record_dir(), seat).map(|rec| rec.is_some())
            }),
            thaw: Arc::new(move |seat, now| {
                use crate::wallfront::Freezer;
                f3().thaw(&s3(seat)?, now)
            }),
        }
    }

    fn carry_over_wall_parks(&self, door: &crate::walldoor::Door, register: &Register, now: f64) -> Vec<String> {
        use crate::lifecycle::{PARK_FIELD, PARK_TERMINAL};
        let Ok(names) = register.names() else { return Vec::new() };
        let fs_now = fleetd_infra::time::unix_now_ns().map_or(0.0, |ns| ns as f64 * 1e-9);
        let mut lines = Vec::new();
        for seat in names {
            let Ok(Some(record)) = self.cached_seat_record_at(register, &seat, fs_now) else { continue };
            let Some(wp) = record.get(PARK_FIELD).and_then(Value::as_object) else { continue };
            let phase = wp.get("phase").and_then(Value::as_str).unwrap_or("unknown");
            if PARK_TERMINAL.contains(&phase) { continue; }
            let id = wp.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("unknown");
            let hold = wp.get("hold").and_then(Value::as_str).unwrap_or("watch");
            let reset_at = wp.get("reset_at").and_then(Value::as_f64).filter(|v| v.is_finite()).unwrap_or(now);
            let observed_at = wp.get("observed_at").and_then(Value::as_f64).or_else(|| wp.get("parked_at").and_then(Value::as_f64)).filter(|v| v.is_finite()).unwrap_or(now);
            let outcome = match door.carry_over_wall_park(&seat, id, phase, hold, reset_at, observed_at, now) {
                Ok(out) => out,
                Err(why) => {
                    lines.push(format!("{seat}: wall_park {id} (phase {phase}) carryover refused: {why}"));
                    continue;
                }
            };
            let lifted = match outcome {
                crate::walldoor::CarryOver::Adopted => "carried over into wall-door",
                crate::walldoor::CarryOver::KeptStandingRest => "carried over into wall-door (standing rest kept)",
                crate::walldoor::CarryOver::AlreadyHeld => "carried over into existing wall-door entry",
            };
            let closed = (|| -> Result<(), crate::Error> {
                let _fence = self.chat_dir.as_deref().map(|chat| record::enter_custody(chat, &seat)).transpose()?;
                let Some(mut fresh) = register.get_map(&seat)? else { return Ok(()) };
                let Some(obj) = fresh.get_mut(PARK_FIELD).and_then(Value::as_object_mut) else { return Ok(()) };
                if obj.get("phase").and_then(Value::as_str).is_some_and(|p| PARK_TERMINAL.contains(&p)) { return Ok(()); }
                obj.insert("phase".into(), json!("cancelled"));
                obj.insert("ended_at".into(), json!(now));
                obj.insert("ended_by".into(), json!(crate::walldoor::BY));
                obj.insert("lifted".into(), json!(lifted));
                record::put_map(register, &seat, &mut fresh)?;
                Ok(())
            })();
            if let Ok(mut cache) = self.seat_records.lock() {
                cache.invalidate(&register.own_path(&seat));
            }
            match closed {
                Ok(()) => lines.push(format!("{seat}: carried over wall_park {id} (phase {phase}) into wall-door: {lifted}")),
                Err(err) => lines.push(format!("{seat}: carried over wall_park {id} into wall-door, but legacy record did not close: {err}")),
            }
        }
        lines
    }

    pub fn wall_door_look_s(&self) -> f64 {
        use crate::recipe::{Lookup, Settings};
        match (DutyRecipeSettings { global: &self.global_dir }).setting(crate::walldoor::LOOK_KEY) {
            Lookup::Value(Value::Number(n)) => n.as_f64().filter(|s| s.is_finite() && *s > 0.0).unwrap_or(60.0),
            _ => 60.0,
        }
    }

    pub fn wall_door_turn(&self, door: &crate::walldoor::Door, seams: &crate::walldoor::Seams<'_>, ended: &dyn Fn(&Map<String, Value>) -> Option<Value>, meter: &crate::walldoor::MeterFn<'_>, now: f64) -> Vec<String> {
        use crate::health::{ledger_reading, turn_reading, ApiSettings, ApiState, LedgerInput, MainBinding};
        use crate::recipe::{Lookup, Settings};
        let rsettings = CachedRecipeSettings::new(&self.global_dir);
        let num = |key: &str, fallback: f64| match rsettings.setting(key) {
            Lookup::Value(Value::Number(n)) => n.as_f64().unwrap_or(fallback),
            _ => fallback,
        };
        let DoorPolicy { enabled, min_s, grace_s } = DoorPolicy::read(&rsettings);
        let mut api = ApiSettings::default();
        api.errored_min = num("bones.seathealth.errored_min", api.errored_min);
        api.transient_resume_after_s = num("seat.transient_error_resume_after_s", api.transient_resume_after_s);
        api.dated_wait_grace_s = grace_s;
        if let Lookup::Value(Value::Array(words)) = rsettings.setting("seats.vendor_reset_zone") {
            api.vendor_reset_zone = words.iter().filter_map(Value::as_str).map(str::to_owned).collect();
        }
        let register = self.register();
        let hands_on = matches!(rsettings.setting(crate::walldoor::HAND_KEY), Lookup::Absent | Lookup::Value(Value::Bool(true)));
        // Carry over any live legacy `wall_park` episodes (including stuck `phase="unknown"`) before tick/ran_past.
        let mut lines = self.carry_over_wall_parks(door, &register, now);
        // A wall rest its seat already ran past is closed first, so nothing below adopts or resumes it.
        lines.extend(self.walls_run_past(door, &register, now));
        // A hand's lapsed rest may be the first due entry. Bind the waker for the same set tick will see.
        if hands_on {
            lines.extend(self.standing_wall_rests(door, &register));
            lines.extend(self.lapsed_walls(door, &register, &rsettings, grace_s, num(crate::walldoor::LOOK_KEY, 60.0), now));
        }
        let seat_home = |seat: &str| {
            register.get_map(seat).ok().flatten()
                .and_then(|r| r.get("config_home").and_then(Value::as_str).map(|s| s.trim().to_owned()))
                .filter(|h| !h.is_empty())
        };
        let census = std::cell::OnceCell::new();
        let login = |seat: &str| {
            let record = register.get_map(seat).ok().flatten().ok_or("its record does not read")?;
            crate::served::running_login(&record, &self.main_starts(seat, census.get_or_init(|| self.walk_census())))
        };
        let served = |seat: &str, since: f64| register.get_map(seat).ok().flatten().and_then(|record| crate::served::answered_since(&record, since));
        let sight = crate::walldoor::Sight { home: &seat_home, login: &login, served: &served };
        let host = if seams.waker.is_none() && door.needs_waker(now, hands_on, Some(&sight)) {
            crate::host::detect(&DutyHostSettings { global: &self.global_dir, state_root: &self.state_root }).ok().flatten()
        } else {
            None
        };
        let waker = host.as_ref().map(|(name, host)| DutyWaker { duty: self, register: &register, host_name: name, host: host.as_ref(), settings: &rsettings.inner, now, waking: None, asking: None });
        let hand_look = |seat: &str, at: f64| self.hand_look(&register, seat, meter, &rsettings, grace_s, at);
        let own_resume = |seat: &str, line: &str| self.wall_resume_as_kernel(seat, line);
        let seams = crate::walldoor::Seams {
            waker: waker.as_ref().map(|w| w as &dyn crate::wallturn::Waker).or(seams.waker),
            resume: seams.resume.or(Some(&own_resume)),
            hands: if hands_on { seams.hands.or(Some(&hand_look)) } else { None },
            ..*seams
        };
        lines.extend(door.tick_for(&seams, now, Some(&sight)));
        if !enabled {
            return lines;
        }
        let names = match register.names() {
            Ok(names) => names,
            Err(err) => {
                lines.push(format!("wall door: the seat register did not read: {err}"));
                return lines;
            }
        };
        let fs_now = fleetd_infra::time::unix_now_ns().map_or(0.0, |ns| ns as f64 * 1e-9);
        for seat in names {
            let Ok(Some(record)) = self.cached_seat_record_at(&register, &seat, fs_now) else { continue };
            if ["retired", "archived"].iter().any(|k| record.get(*k).is_some_and(|v| !v.is_null() && v != &json!(false))) { continue; }
            let resting = match crate::wake::read::rest_record(&self.global_dir, &seat) {
                crate::wake::Reader::Read(r) if !crate::wake::rest::over(&r, now) => Some(crate::wake::rest::phrase_named(&r, &crate::wake::rest::owner_names(&self.global_dir))),
                crate::wake::Reader::Unknown(why) => Some(format!("its rest record does not read ({why})")),
                _ => None,
            };
            let Some(ending) = ended(&record) else { continue };
            // Answered since: that refusal's wall is not on this seat any more, whatever its page dates.
            if ending.get("at").and_then(Value::as_f64).is_some_and(|at| crate::served::answered_since(&record, at).is_some()) { continue; }
            let state = ApiState::new(1800.0);
            let provider = record.get("provider").and_then(Value::as_str).map(str::to_owned);
            let input = LedgerInput { state: &state, why: None, main: MainBinding::Unbound, settings: &api, provider_from_record: provider, posted_epoch: None };
            let got = ledger_reading(&seat, now, input);
            // A reach can provoke another refusal before the quiet period ends. Let turn_reading
            // date fresh rate limits too, without treating the undated retry delay as a wall.
            // Keep the normal health clocks for all other readings, including the next seat.
            let immediate;
            let settings = if ending.get("at").and_then(Value::as_f64).is_some_and(|at| {
                at <= now && now - at < api.errored_min * 60.0
                    && crate::health::ending_remedy(&ending).0 == "rate limit"
            }) {
                immediate = ApiSettings { errored_min: 0.0, transient_resume_after_s: 0.0, ..api.clone() };
                &immediate
            } else {
                &api
            };
            let reading = turn_reading(now, got, Some(&ending), resting.as_deref(), None, None, settings, None);
            if let Some(until) = crate::walldoor::opens(enabled, min_s, &reading, now).filter(|until| *until > now) {
                let by_meter = || {
                    let cli = self.host_login(&seat, &record)?;
                    let window = crate::health::named_window(ending.get("text").and_then(Value::as_str).unwrap_or(""))
                        .ok_or("its page names no one window")?;
                    meter(cli, window, now).map(|reset| reset + api.dated_wait_grace_s)
                };
                let login = wall_login(&record, &rsettings);
                let wall = crate::walldoor::Wall { until, reading: &reading.text, since: reading.since.unwrap_or(now), meter: &by_meter, login: login.as_ref().map(|(h, a)| (h.as_str(), a.as_str())) };
                let said = door.enter(&seams, &seat, &wall, now);
                lines.push(format!("{seat}: {said}"));
            } else if let Some(at) = ending.get("at").and_then(Value::as_f64).filter(|_| resting.is_none() && reading.remedy.as_deref() == Some("continue")) {
                // A page that states no date at all (Devin's "Your daily usage quota has been exhausted."): only its pool's
                // meter dates the wall. The ending is this wall's identity, so a later look with the meter seconds apart, or
                // a rest a hand ended early, enters nothing again.
                let text = ending.get("text").and_then(Value::as_str).unwrap_or("");
                let undated = crate::health::ending_remedy(&ending).0 == "rate limit"
                    && crate::health::dated_wait(text, at, None) == (None, None)
                    && crate::health::stated_end(text, at).is_none();
                let entered = door.held().and_then(|held| held.get(&seat).and_then(|e| e.get("since")).and_then(Value::as_f64)) == Some(at);
                if !undated || entered { continue; }
                let (Ok(cli), Some(window)) = (self.host_login(&seat, &record), crate::health::named_window(text)) else { continue };
                let Ok(reset) = meter(cli, window, now).map(|reset| reset + api.dated_wait_grace_s) else { continue };
                if !(reset.is_finite() && reset - now >= min_s) { continue; }
                let login = wall_login(&record, &rsettings);
                let wall = crate::walldoor::Wall { until: reset, reading: &reading.text, since: at, meter: &|| Ok(reset), login: login.as_ref().map(|(h, a)| (h.as_str(), a.as_str())) };
                let said = door.enter(&seams, &seat, &wall, now);
                lines.push(format!("{seat}: {said}"));
            }
        }
        lines
    }

    /// When each main process of `seat` started, empty once none is proven to run ([`crate::served::running_login`]).
    pub(super) fn main_starts(&self, seat: &str, census: &crate::census::Census) -> Result<Vec<f64>, String> {
        let starts = census.rows.iter().filter(|row| !row.child && !row.headless && row.seat.as_deref() == Some(seat))
            .map(|row| crate::census::started_at(&self.proc_root, row.starttime).ok_or_else(|| format!("when its process {} started does not read", row.pid)))
            .collect::<Result<Vec<_>, _>>()?;
        if starts.is_empty() && !(census.complete() && !census.names_unproven.contains_key(seat)) && !self.verdict_with(seat, census, &self.proc_root).is_ok_and(|(v, _)| crate::state::proven_stopped(v.state)) {
            return Err("whether a process of it runs does not read".into());
        }
        Ok(starts)
    }

    /// A hand's wall rest's seat at its date: the end (grace included) of the latest window its own pool reads spent, from the
    /// host's meter for the login its CLI draws ([`Self::host_login`]) and a Devin credential's money reader
    /// ([`Self::quota_reset`]), None when none reads spent or none reads; and whether its process is proven stopped.
    fn hand_look(&self, register: &Register, seat: &str, meter: &crate::walldoor::MeterFn<'_>, settings: &dyn crate::recipe::Settings, grace_s: f64, now: f64) -> crate::walldoor::HandLook {
        let record = register.get_map(seat).ok().flatten();
        let spent = record.as_ref().and_then(|record| {
            let cli = self.host_login(seat, record).ok();
            ["5h", "daily", "weekly", "monthly"].into_iter().flat_map(|window| {
                let host = cli.and_then(|cli| meter(cli, window, now).ok());
                let money = self.quota_reset(seat, record, window, now, settings).filter(|q| q.spent).map(|q| q.at);
                host.into_iter().chain(money)
            }).filter(|reset| reset.is_finite() && *reset > now).reduce(f64::max)
        });
        let stopped = self.verdict_with(seat, &self.walk_census(), &self.proc_root).is_ok_and(|(v, _)| crate::state::proven_stopped(v.state));
        crate::walldoor::HandLook { spent_until: spent.map(|reset| reset + grace_s), stopped }
    }

    fn walls_run_past(&self, door: &crate::walldoor::Door, register: &Register, now: f64) -> Vec<String> {
        use crate::recipe::{Lookup, Settings};
        use crate::wake::{read, rest, Reader};
        use crate::wallstate::{wall_state, Records, WallState};
        let Ok(names) = register.names() else { return Vec::new() };
        let held_entries = door.held().unwrap_or_default();
        let grace = match (DutyRecipeSettings { global: &self.global_dir }).setting(crate::wallpark::RAN_PAST_GRACE_KEY) {
            Lookup::Value(v) => v.as_f64().filter(|g| g.is_finite() && *g >= 0.0).unwrap_or(crate::wallpark::RAN_PAST_GRACE_DEFAULT_S),
            _ => crate::wallpark::RAN_PAST_GRACE_DEFAULT_S,
        };
        let mut lines = Vec::new();
        for seat in names {
            if let Some(ended) = register.get_map(&seat).ok().flatten().and_then(|record| crate::served::end_by_served_turn(&self.global_dir, &seat, &record, now)) {
                lines.push(match ended {
                    Ok(why) => format!("{seat}: wall door ended its wall rest: {why}"),
                    Err(why) => format!("{seat}: wall door did not end the wall rest it answered after: {why}"),
                });
                continue;
            }
            // Non-Claude seats (e.g. agy) with an open walldoor rest: lift via `seat_progress` past `since + grace`.
            if let Some(entry) = held_entries.get(&seat).and_then(Value::as_object)
                .filter(|e| e.get("resumed").is_none_or(Value::is_null) && e.get("released").is_none_or(Value::is_null))
            {
                if let Reader::Read(standing) = read::rest_record(&self.global_dir, &seat) {
                    if standing.ended.is_none() && entry.get("rest_at").and_then(Value::as_f64) == Some(standing.at) {
                        if let Ok(Some(record)) = register.get_map(&seat) {
                            if !crate::served::own_transcript(&record) {
                                let since = entry.get("since").and_then(Value::as_f64).unwrap_or(standing.at);
                                if let Some((at, what)) = self.seat_progress(&seat, &record, since + grace).filter(|(at, _)| *at > since + grace) {
                                    let evidence = format!("the seat ran past its wall: {what}, {}s after its rest", (at - since) as i64);
                                    lines.push(match door.close_run_past(&seat, &standing, &evidence, at, now) {
                                        Ok(why) => format!("{seat}: wall door ended its wall rest: {why}"),
                                        Err(why) => format!("{seat}: wall door did not end the wall rest it ran past: {why}"),
                                    });
                                    continue;
                                }
                            }
                        }
                    }
                }
            }
            // The rest record alone first: only a lapsed wall rest reads the seat's record and hooks.
            let Ok(WallState::Due { confirmed: false, rest: lapsed }) = wall_state(&Records::global(&self.global_dir), &seat, now) else { continue };
            let of_wall = (wall_rest(&lapsed) || (lapsed.role.as_deref() == Some(crate::walldoor::ROLE) && lapsed.by == crate::walldoor::BY))
                && !lapsed.rest.contains_key(crate::nodedrain::MAINTENANCE);
            let Some(until) = lapsed.until.filter(|_| of_wall) else { continue };
            let Ok(Some(record)) = register.get_map(&seat) else { continue };
            let records = Records { record: Some(&record), ..Records::global(&self.global_dir) };
            let Ok(WallState::Due { confirmed: false, rest: lapsed }) = wall_state(&records, &seat, now) else { continue };
            let Some(session) = record.get("session").and_then(Value::as_str).filter(|s| !s.trim().is_empty()) else { continue };
            let Some(ran) = crate::gather::last_edge(&self.global_dir, session, now).0.filter(|at| *at > until) else { continue };
            let evidence = format!("its own hooks saw it run at {} after its wall's end at {}", rest::epoch_ts(ran), rest::epoch_ts(until));
            lines.push(match door.close_run_past(&seat, &lapsed, &evidence, ran, now) {
                Ok(why) => format!("{seat}: wall door ended its wall rest: {why}"),
                Err(why) => format!("{seat}: wall door did not end the wall rest it ran past: {why}"),
            });
        }
        lines
    }

    fn standing_wall_rests(&self, door: &crate::walldoor::Door, register: &Register) -> Vec<String> {
        use crate::wake::{read, rest, Reader};
        let Ok(names) = register.names() else { return Vec::new() };
        let mut lines = Vec::new();
        for seat in names {
            let Reader::Read(standing) = read::rest_record(&self.global_dir, &seat) else { continue };
            if standing.ended.is_some() || standing.until.is_some() || !wall_rest(&standing) || crate::reservepark::ours(&standing)
                || standing.rest.contains_key(crate::nodedrain::MAINTENANCE)
            {
                continue;
            }
            let Some((until, why)) = self.wall_rest_for(&seat, &standing.because, standing.at) else { continue };
            lines.push(match rest::date_over(&self.global_dir, &seat, &standing, until) {
                Ok(dated) => match door.adopt(&seat, &dated) {
                    Ok(()) => format!("{seat}: wall door took its open-ended wall rest by {}: {why}", dated.by),
                    Err(err) => format!("{seat}: its open-ended wall rest ends {}, and the wall door could not take it: {err}", rest::epoch_ts(until)),
                },
                Err(rest::Unwritten::Replaced(_)) => continue,
                Err(rest::Unwritten::Failed(err)) => format!("{seat}: its open-ended wall rest was not dated: {err}"),
            });
        }
        lines
    }

    #[allow(clippy::too_many_arguments)]
    fn lapsed_walls(&self, door: &crate::walldoor::Door, register: &Register, settings: &dyn crate::recipe::Settings, grace_s: f64, look_s: f64, now: f64) -> Vec<String> {
        use crate::health::{current_wall, reset_of, Reset};
        use crate::wake::rest;
        use crate::wallstate::{wall_state, Records, WallState};
        let Ok(names) = register.names() else { return Vec::new() };
        let (mut lines, mut census) = (Vec::new(), None);
        for seat in names {
            // The rest record alone first: only a seat whose lapsed rest the door did not date reads its record and pane.
            let Ok(WallState::Due { confirmed: false, .. }) = wall_state(&Records::global(&self.global_dir), &seat, now) else { continue };
            let Ok(Some(record)) = register.get_map(&seat) else { continue };
            let records = Records { record: Some(&record), ..Records::global(&self.global_dir) };
            let Ok(WallState::Due { confirmed: false, rest: lapsed }) = wall_state(&records, &seat, now) else { continue };
            let read = if let Some(own) = self.own_wall(&seat, &record, settings, now) {
                Some(own)
            } else if record.get("handle").and_then(Value::as_str).is_some_and(|h| !h.is_empty()) {
                let Some(tail) = self.pane_tail(&record, self.pane_tail_lines(), now, false).0 else { continue };
                let meter = |window: &str| self.meter_reset(&seat, &record, window, now);
                Some(current_wall(&record, settings, &tail, now, Some(&meter)))
            } else {
                None
            };
            let until = match read.as_ref().map(reset_of) {
                // One account's date never holds a seat whose home the host switches: it is read again at the next look.
                Some(Reset::Dated(at)) if at > now => Some(if record.get("config_home").and_then(Value::as_str).is_some_and(|home| door.on_pool_home(Path::new(home.trim()))) { (at + grace_s).min(now + look_s) } else { at + grace_s }),
                Some(Reset::Undated { .. }) => Some(now + look_s),
                _ => None,
            };
            if until.is_none() && !wall_rest(&lapsed) {
                continue;
            }
            let census = census.get_or_insert_with(|| self.walk_census());
            if self.verdict_with(&seat, census, &self.proc_root).is_ok_and(|(v, _)| [crate::state::WORKING, crate::state::LISTENING].contains(&v.state)) {
                continue;
            }
            let Some(until) = until else {
                let seen = if read.is_some() { "its pane shows no wall" } else { "it sleeps with no pane to show one" };
                match door.adopt(&seat, &lapsed) {
                    Ok(()) => lines.push(format!("{seat}: wall door took its lapsed wall rest ({} by {}) to resume it: {seen}", lapsed.until.map(rest::epoch_ts).unwrap_or_default(), lapsed.by)),
                    Err(why) => lines.push(format!("{seat}: wall door could not take its lapsed wall rest to resume it: {why}")),
                }
                continue;
            };
            let banner = crate::pytext::clip(read.as_ref().and_then(|r| r.banner.as_deref()).unwrap_or(""), 200);
            let because = format!(
                "walled: its pane still shows its wall past the date {} gave its rest ({}), a date no page or meter read: {banner}; rested until {} and read again then",
                lapsed.by, lapsed.until.map(rest::epoch_ts).unwrap_or_default(), rest::epoch_ts(until)
            );
            match rest::mark_over(&self.global_dir, &seat, &lapsed, &because, crate::walldoor::BY, crate::walldoor::ROLE, Some(until), now) {
                Ok(_) => lines.push(format!("{seat}: wall door kept it rested until {}: its pane still shows its wall ({banner})", rest::epoch_ts(until))),
                Err(rest::Unwritten::Replaced(_)) => {}
                Err(rest::Unwritten::Failed(why)) => lines.push(format!("{seat}: wall door could not keep it rested over its still-walled pane: {why}")),
            }
        }
        lines
    }

    /// The CLI whose one login on this host `seat` spends, or why that is not proven. A pane host's reading of a CLI names no
    /// account: it is the login under this host's own home. A seat on another node, one with a credential home of its own,
    /// and one whose launch line moves the home or carries a key spend another login.
    fn host_login(&self, seat: &str, record: &Map<String, Value>) -> Result<&'static str, String> {
        if crate::census::remote_node(&Value::Object(record.clone())).is_some() { return Err("its login is on another node".into()); }
        let cli = crate::recipe::program_row(record).and_then(|family| family.cli).ok_or("its harness is no vendor CLI with a login on this host")?;
        let launched = catalog_record(self, seat, record, None).map_err(|why| format!("its launch line did not read ({why})"))?;
        if launched.get("cred_home").and_then(Value::as_str).is_some_and(|home| !home.is_empty()) { return Err("it runs on a login of its own (cred_home)".into()); }
        let moves = |name: &str| name == "HOME" || name.starts_with("XDG_") || ["_HOME", "_CONFIG_DIR", "_API_KEY", "_TOKEN"].iter().any(|end| name.ends_with(end));
        let line = launched.get("agent_cmd").and_then(Value::as_str).unwrap_or("");
        match line.split_whitespace().filter_map(|word| word.split_once('=')).filter_map(|(name, _)| name.rsplit(|c: char| !c.is_ascii_alphanumeric() && c != '_').next()).find(|name| moves(name)) {
            Some(name) => Err(format!("its launch line sets {name}, so it may run on a login of its own")),
            None => Ok(cli),
        }
    }

    #[cfg(test)]
    pub(super) fn wall_park_due(&self, seams: &ParkSeams<'_>, seat: &str, record: &Map<String, Value>, now: f64) -> Option<String> {
        use crate::lifecycle::PARK_FIELD;
        let held = match episode_for_record(record) {
            Ok(Some(held)) => held,
            Ok(None) => return None,
            Err(why) => return Some(format!("{seat}: {why}")),
        };
        let due = record.get(PARK_FIELD).and_then(|p| p.get("reset_at")).and_then(Value::as_f64).is_some_and(|at| now >= at);
        if !matches!(held.phase.as_str(), "parked" | "wake_due") || !due {
            return None;
        }
        self.wall_park_due_held(seams, seat, &held, now)
    }

    fn wall_park_due_held(&self, seams: &ParkSeams<'_>, seat: &str, held: &crate::lifecycle::Episode, now: f64) -> Option<String> {
        let clock = move || now;
        let life = crate::wallpark::Lifecycle::new(seams, &clock);
        let caller = crate::wallpark::Caller::worker();
        if let Some(line) = Self::close_superseded(&life, &caller, seat, &held.id) { return Some(line); }
        let woke = life.defer_wake(&caller, seat, &held.id).and_then(|_| life.wake(&caller, seat, &held.id, None));
        Some(match woke {
            Ok(next) => format!("{seat}: wall park {} -> {} ({}: {})", held.id, next.get("phase").and_then(Value::as_str).unwrap_or("?"), next.get("continued").and_then(Value::as_str).unwrap_or(next.get("hold").and_then(Value::as_str).unwrap_or("?")), next.get("continue_why").and_then(Value::as_str).unwrap_or("")),
            Err(why) => format!("{seat}: wall park {} refused: {why}", held.id),
        })
    }

    /// A park its seat was started again out of ([`crate::wallpark::Lifecycle::supersede`]) is closed, for its line; None when
    /// the park is the seat's own as it stands.
    fn close_superseded(life: &crate::wallpark::Lifecycle<'_>, caller: &crate::wallpark::Caller, seat: &str, id: &str) -> Option<String> {
        match life.supersede(caller, seat, id) {
            Ok(_) => Some(format!("{seat}: wall park {id} closed: {}", crate::wallpark::SUPERSEDED)),
            Err(crate::wallpark::Refused::Unchanged { .. }) => None,
            Err(why) => Some(format!("{seat}: wall park {id} of before its last start did not close: {why}")),
        }
    }

    fn wall_park_ran_past_held(&self, seams: &ParkSeams<'_>, seat: &str, held: &crate::lifecycle::Episode, now: f64) -> Option<String> {
        let clock = move || now;
        let life = crate::wallpark::Lifecycle::new(seams, &clock);
        match life.ran_past(&crate::wallpark::Caller::worker(), seat, &held.id) {
            Ok(next) => Some(format!("{seat}: wall park {} lifted: {}", held.id, next.get("lifted").and_then(Value::as_str).unwrap_or("?"))),
            Err(crate::wallpark::Refused::Unchanged { .. }) => None,
            Err(why) => Some(format!("{seat}: wall park {} ran-past release refused: {why}", held.id)),
        }
    }

    /// Post ONE `[FYI]` row to the seat's project room through the existing keyed room-notice door
    /// (`self.room_post`, bound to `landtell::bones_room` by `fleetd-front`), naming the seat and its reset.
    /// Keyed by `wall-park/<seat>/<episode-id>` so a retry or restart never double-posts.
    fn note_wall_parked(&self, seat: &str, record: &Map<String, Value>, held: &Map<String, Value>) -> Option<String> {
        if held.get("phase").and_then(Value::as_str) != Some("parked") { return None; }
        let room = record.get("project").and_then(Value::as_str).map(str::trim).filter(|p| !p.is_empty())?;
        let post = self.room_post.as_ref()?;
        let ep_id = held.get("id").and_then(Value::as_str).filter(|s| !s.is_empty())?;
        let reset_at = held.get("reset_at").and_then(Value::as_f64).filter(|v| v.is_finite())?;
        let hold = held.get("hold").and_then(Value::as_str).unwrap_or("watch");
        let reset = crate::health::clock_day_hm(reset_at);
        let text = format!(
            "[FYI] @{seat} parked on a wall ({hold}) until {reset}; fleet will wake it at the reset. Reroute its open work if it cannot wait."
        );
        let key = format!("wall-park/{seat}/{ep_id}");
        match post(room, &text, &key) {
            Ok(()) => None,
            Err(err) => Some(format!("the wall notice did not post ({err})")),
        }
    }

    fn wall_park_observe(&self, seams: &ParkSeams<'_>, seat: &str, record: &Map<String, Value>, at: f64, now: f64) -> Option<String> {
        use crate::lifecycle::{episode, park_binding, PARK_TERMINAL};
        let reset = crate::wallpark::Reset { at, zone: None };
        let clock = move || now;
        let life = crate::wallpark::Lifecycle::new(seams, &clock);
        let caller = crate::wallpark::Caller::worker();
        let (prior_live_id, got) = match episode(&Value::Object(record.clone())) {
            Err(_) => return None,
            Ok(Some(held)) if matches!(held.phase.as_str(), "parked" | "wake_due") => {
                if life.supersede(&caller, seat, &held.id).is_ok() {
                    let current = seams.register.get_map(seat).ok().flatten()?;
                    return self.wall_park_observe(seams, seat, &current, at, now);
                }
                let earlier = record.get(crate::lifecycle::PARK_FIELD).and_then(|p| p.get("reset_at")).and_then(Value::as_f64).is_some_and(|was| was < at);
                if !earlier { return None; }
                (Some(held.id.clone()), life.defer_reset(&caller, seat, &held.id, &reset, now))
            }
            Ok(Some(held)) if !PARK_TERMINAL.contains(&held.phase.as_str()) => return None,
            Ok(_) => {
                let offer = crate::wallpark::Candidate { expected: Some(park_binding(&Value::Object(record.clone()))), reset: Some(reset), observed_at: Some(now), expected_process: None };
                (None, life.park(&caller, seat, offer, false))
            }
        };
        Some(match got {
            Ok(held) => {
                let id = held.get("id").and_then(Value::as_str).unwrap_or("?");
                let phase = held.get("phase").and_then(Value::as_str).unwrap_or("?");
                let mut line = format!("{seat}: wall park {id} {phase} until {}", crate::health::clock_hm(at));
                if prior_live_id.as_deref() != Some(id) {
                    if let Some(err) = self.note_wall_parked(seat, record, &held) {
                        line.push_str(&format!("; {err}"));
                    }
                }
                line
            }
            Err(why) => format!("{seat}: wall park refused: {why}"),
        })
    }

    pub(super) fn wall_wake_policy(&self, seat: &str, record: &Map<String, Value>, now: f64, fleet_held: Option<&dyn Fn() -> Option<bool>>) -> Result<(), String> {
        let settings = read_settings_map(&self.global_dir)?;
        if settings.get("seats.wall_park_enabled") != Some(&json!(true)) {
            return Err("wall lifecycle policy is disabled".into());
        }
        let operator = settings.get("seats.integrator_seat").and_then(Value::as_str).unwrap_or("");
        if operator.is_empty() || seat == operator || seat == crate::wallturn::SENDER {
            return Err("integrator/self custody refuses automated seat lifecycle".into());
        }
        match fleet_held.map(|read| read()) {
            Some(Some(false)) => {}
            Some(Some(true)) => return Err(format!("fleet hold a REAL hold for seat {seat}: automated seat lifecycle stays closed")),
            _ => return Err(format!("fleet hold the reader FAILED or was INCONCLUSIVE for seat {seat}: automated seat lifecycle stays closed")),
        }
        if record.get("desired_down").is_some_and(|v| !v.is_null()) {
            return Err("desired-down holds this seat".into());
        }
        match crate::wake::read::rest_record(&self.global_dir, seat) {
            crate::wake::Reader::Unknown(why) => return Err(format!("owner rest the reader FAILED: {why}")),
            crate::wake::Reader::Read(rest) if !crate::wake::rest::over(&rest, now) => return Err("owner rest a REAL hold".into()),
            _ => {}
        }
        if record.get("retired").is_some_and(|v| v != &json!(false) && !v.is_null()) {
            return Err("retirement/pause held/UNKNOWN".into());
        }
        if let Some(why) = pane_freeze_hold(&self.global_dir, &settings, seat, record, now) {
            return Err(why);
        }
        Ok(())
    }

    pub(super) fn seat_park(&self, call: &Call<'_>, which: &str, rest: &[String]) -> CliAnswer {
        let target = rest.iter().find(|w| !w.starts_with("--")).map(String::as_str);
        let denied = require_manage(self, call, which, target).err().map(|ans| ans.lines.join(" "));
        let caller = crate::wallpark::Caller { name: call.caller_text("name").unwrap_or("caller").to_owned(), denied };
        let register = self.register();
        let before_id = (which == "park").then_some(target).flatten()
            .and_then(|s| register.get_map(s).ok().flatten())
            .and_then(|r| crate::lifecycle::episode(&Value::Object(r)).ok().flatten())
            .filter(|e| matches!(e.phase.as_str(), "parked" | "wake_due"))
            .map(|e| e.id);
        let seams = ParkSeams::new(self, &register, None, None, None, crate::record::now_epoch());
        let clock = crate::record::now_epoch;
        let args: Vec<String> = std::iter::once(which.to_owned()).chain(rest.iter().cloned()).collect();
        let (rc, mut lines) = crate::wallpark::Lifecycle::new(&seams, &clock).serve(&caller, &args);
        if rc == 0 && which == "park" {
            if let Some(seat) = target {
                if let Ok(Some(rec)) = register.get_map(seat) {
                    if let Some(held) = rec.get(crate::lifecycle::PARK_FIELD).and_then(Value::as_object) {
                        let now_id = held.get("id").and_then(Value::as_str);
                        if before_id.as_deref() != now_id {
                            if let Some(err) = self.note_wall_parked(seat, &rec, held) {
                                lines.push(err);
                            }
                        }
                    }
                }
            }
        }
        if rc == 0 { CliAnswer::out(0, lines) } else { CliAnswer::refuse(rc, lines.join("\n")) }
    }

    pub fn wall_lift(&self, seat: &str, episode: &str, why: &str) -> Result<String, String> {
        let register = self.register();
        let now = crate::record::now_epoch();
        let seams = ParkSeams::new(self, &register, None, None, None, now);
        let clock = crate::record::now_epoch;
        let held = crate::wallpark::Lifecycle::new(&seams, &clock).lift(&crate::wallpark::Caller::worker(), seat, episode, why).map_err(|e| e.to_string())?;
        Ok(format!("episode {} {}", held.get("id").and_then(Value::as_str).unwrap_or(episode), held.get("phase").and_then(Value::as_str).unwrap_or("?")))
    }
}

#[cfg(test)]
mod seat_record_cache_tests {
    use super::*;

    #[test]
    fn seat_records_cache_hits_when_settled_rereads_on_racy_or_modify_and_prunes_deleted() {
        let dir = std::env::temp_dir().join(format!("g5-duty-rec-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let global = dir.join("global");
        let state = dir.join("state");
        let seats_dir = state.join("seats");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::create_dir_all(&seats_dir).unwrap();

        let pad = "p".repeat(12_000);
        let write_seat = |name: &str, project: &str| {
            let doc = json!({"seat": name, "family": "claude", "project": project, "pad": pad});
            std::fs::write(seats_dir.join(format!("{name}.json")), doc.to_string()).unwrap();
        };
        write_seat("alpha", "proj-a");
        write_seat("beta", "proj-b");

        let duty = SeatsDuty::new(&global, &state, None);
        let reg = duty.register();
        let now = UtcTimestamp::now().unwrap().as_unix_f64();

        // Within the 2 s racy window, reads are NOT cached.
        let r0 = duty.cached_seat_record_at(&reg, "alpha", now + 0.5).unwrap().unwrap();
        assert_eq!(r0["project"], "proj-a");
        assert!(duty.seat_records.lock().unwrap().entries.is_empty(), "racy-window file must not be cached");

        // Once settled (now + 10 s), first read populates cache and second read reads 0 bytes from disk.
        let settled_now = now + 10.0;
        let _ = duty.cached_seat_record_at(&reg, "alpha", settled_now).unwrap().unwrap();
        let _ = duty.cached_seat_record_at(&reg, "beta", settled_now).unwrap().unwrap();
        assert_eq!(duty.seat_records.lock().unwrap().entries.len(), 2);

        let b0 = fleetd_infra::proc::thread_read_bytes().expect("this thread's rchar");
        for _ in 0..5 {
            let hit = duty.cached_seat_record_at(&reg, "alpha", settled_now).unwrap().unwrap();
            assert_eq!(hit["project"], "proj-a");
        }
        let delta = fleetd_infra::proc::thread_read_bytes().expect("this thread's rchar").saturating_sub(b0);
        assert!(delta < 4_000, "5 settled cache hits should avoid re-reading 12 KiB file (got {delta} B)");

        // Modifying the file changes len/mtime/ctime and immediately re-reads the new content.
        write_seat("alpha", "proj-updated-longer");
        let fresh = duty.cached_seat_record_at(&reg, "alpha", settled_now).unwrap().unwrap();
        assert_eq!(fresh["project"], "proj-updated-longer");

        // Deleting a seat file drops it from both `records()` output and `seat_records` cache.
        std::fs::remove_file(seats_dir.join("beta.json")).unwrap();
        let all = duty.records().unwrap();
        assert!(all.contains_key("alpha") && !all.contains_key("beta"));
        assert!(!duty.seat_records.lock().unwrap().entries.contains_key(&reg.own_path("beta")));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quiet_observe_cache_hits_on_unchanged_screen_and_invalidates_on_change_or_prune() {
        let dir = std::env::temp_dir().join(format!("g5-quiet-observe-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let global = dir.join("global");
        let state = dir.join("state");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::create_dir_all(&state).unwrap();

        let rsettings = CachedRecipeSettings::new(&global);
        let record = json!({
            "seat": "vendor-a",
            "harness": "vendor-cli",
            "cli": "vendor-a",
            "family": "alpha",
            "limit_regex": "(?i:weekly limit)",
        })
        .as_object()
        .unwrap()
        .clone();

        let quiet_screen = "all clear\nready for next task\n";
        let key1 = quiet_observe_key(&record, &rsettings, quiet_screen).expect("quiet key");
        assert!(!quiet_observe_hit(&state, "vendor-a", &key1));
        quiet_observe_store(&state, "vendor-a", key1.clone());
        assert!(quiet_observe_hit(&state, "vendor-a", &key1));

        // Any change in screen text produces a distinct key and misses immediately.
        let banner_screen = "You hit your weekly limit. Resets at 5:00 PM UTC.\n";
        let key2 = quiet_observe_key(&record, &rsettings, banner_screen).expect("banner key");
        assert_ne!(key1, key2);
        assert!(!quiet_observe_hit(&state, "vendor-a", &key2));

        // Pruning live names removes departed seats from the bounded cache.
        let live: BTreeSet<String> = ["other-seat".to_owned()].into_iter().collect();
        prune_quiet_observe_cache(&state, &live);
        assert!(!quiet_observe_hit(&state, "vendor-a", &key1));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn episode_for_record_validates_minimal_projection_and_rejects_corrupt_park() {
        let plain = json!({"seat": "alpha", "harness": "native"}).as_object().unwrap().clone();
        assert!(episode_for_record(&plain).unwrap().is_none());

        let corrupt = json!({
            "seat": "alpha",
            "harness": "native",
            "wall_park": {"phase": "bogus"},
        })
        .as_object()
        .unwrap()
        .clone();
        assert!(episode_for_record(&corrupt).is_err());
    }
}
