use fleetd_infra::filecache::FileStamp;
use super::*;
use fleetd_infra::role_traits;

const SETTINGS_CACHE_CAP: usize = 128;

type SettingsCacheEntry = (PathBuf, FileStamp, std::sync::Arc<Map<String, Value>>);

fn settings_cache() -> &'static std::sync::Mutex<Vec<SettingsCacheEntry>> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<Vec<SettingsCacheEntry>>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(Default::default)
}

fn empty_settings_map() -> std::sync::Arc<Map<String, Value>> {
    static EMPTY: std::sync::OnceLock<std::sync::Arc<Map<String, Value>>> =
        std::sync::OnceLock::new();
    std::sync::Arc::clone(EMPTY.get_or_init(|| std::sync::Arc::new(Map::new())))
}

/// The settings file as a reader resolves it now: an `--until` dose whose deadline passed reads as the value it
/// replaced, or absent (fleetd_infra::settings_until::until_view, the read `fleet settings get` applies). The
/// stat-keyed cache below holds the raw file, since a deadline passing moves no stamp. The three lists that keep an
/// account and a project apart hold the words of every project bound to an account of its own too
/// ([`crate::ownaccount::counted`]).
pub(crate) fn read_settings_cached(global: &Path) -> Result<std::sync::Arc<Map<String, Value>>, String> {
    let raw = read_settings_file(global)?;
    let now = fleetd_infra::time::UtcTimestamp::now().map_or(f64::NAN, fleetd_infra::time::UtcTimestamp::as_unix_f64);
    Ok(crate::ownaccount::counted(global, resolve_settings_at(raw, now)))
}

/// The `[valid_from, valid_until)` half-open interval around `now` during which no `_settings_until`
/// entry in `raw` changes its lapsed status: `valid_from` is the latest deadline `<= now` (or `-inf`)
/// and `valid_until` is the earliest deadline `> now` (or `+inf`).
fn until_window(raw: &Map<String, Value>, now: f64) -> (f64, f64) {
    let mut valid_from = f64::NEG_INFINITY;
    let mut valid_until = f64::INFINITY;
    if let Some(Value::Object(records)) = raw.get(fleetd_infra::settings_until::RECORDS) {
        for rec in records.values() {
            if let Some(until) = rec.get("until").and_then(fleetd_infra::settings_until::parse_until_value) {
                if until <= now {
                    valid_from = valid_from.max(until);
                } else {
                    valid_until = valid_until.min(until);
                }
            }
        }
    }
    (valid_from, valid_until)
}

fn merge_keyed_words(map: &mut Map<String, Value>) {
    let words = |v: &Value| v.as_array()?.iter().map(|w| w.as_str().map(str::to_owned)).collect::<Option<Vec<_>>>();
    let own_traits = map.get(role_traits::KEY).cloned();
    fleetd_infra::settings_keyed::merge_shipped(map, fleetd_infra::settings_read::shipped_fleet_json());
    // The lists seats.role_traits replaced, while the file still holds one: rows of their own between the shipped ones and
    // the host's, as the store's resolver lays them. A host `{add, drop}` is applied to those rows, not merged by word
    // (the store's resolve_words_override); a whole list is merged over them.
    let carried = role_traits::carried(&|k| map.get(k).cloned());
    if !carried.is_empty() {
        let shipped = shipped_defaults().get(role_traits::KEY).and_then(words).unwrap_or_default();
        let beneath = role_traits::merge_rows(&shipped, &carried);
        let rows = own_traits.as_ref().and_then(|v| fleetd_infra::settings_keyed::resolve_delta(&beneath, v))
            .unwrap_or_else(|| role_traits::merge_rows(&beneath, &own_traits.as_ref().and_then(words).unwrap_or_default()));
        map.insert(role_traits::KEY.to_owned(), rows.into());
    }
}

/// The rows of `seats.role_traits` as `fleet settings get` answers them, for a reader outside this duty (the chat duty's
/// review reroute): `Traits::new(&role_trait_rows(dir), seat, recorded role)`. A file that does not read answers the
/// shipped rows, as an unreadable override does everywhere.
pub fn role_trait_rows(settings_root: &Path) -> Vec<String> {
    let file = read_settings_cached(settings_root).unwrap_or_else(|_| empty_settings_map());
    own_setting(&file, role_traits::KEY).or_else(|| shipped_defaults().get(role_traits::KEY))
        .and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect()).unwrap_or_default()
}

/// Resolve `_settings_until` expiry and keyed-word merges for `raw` at `now`, caching the merged `Arc`
/// across the whole `[valid_from, valid_until)` window where no timed deadline is crossed. Without this
/// window cache, a single lapsed `_settings_until` entry caused every call to clone `settings.json` twice
/// and miss `Arc::ptr_eq`.
fn resolve_settings_at(raw: std::sync::Arc<Map<String, Value>>, now: f64) -> std::sync::Arc<Map<String, Value>> {
    struct ResolvedEntry {
        raw: std::sync::Arc<Map<String, Value>>,
        valid_from: f64,
        valid_until: f64,
        merged: std::sync::Arc<Map<String, Value>>,
    }
    static RESOLVED: std::sync::Mutex<Vec<ResolvedEntry>> = std::sync::Mutex::new(Vec::new());

    if now.is_finite() {
        let mut held = RESOLVED.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = held.iter().position(|e| {
            std::sync::Arc::ptr_eq(&e.raw, &raw) && e.valid_from <= now && now < e.valid_until
        }) {
            let out = std::sync::Arc::clone(&held[pos].merged);
            fleetd_infra::filecache::touch(&mut held, pos);
            return out;
        }
    }

    let mut map = if !fleetd_infra::settings_until::lapsed_keys(&raw, now).is_empty() {
        fleetd_infra::settings_until::until_view(&raw, now)
    } else {
        (*raw).clone()
    };
    merge_keyed_words(&mut map);
    let merged = std::sync::Arc::new(map);

    if now.is_finite() {
        let (valid_from, valid_until) = until_window(&raw, now);
        let mut held = RESOLVED.lock().unwrap_or_else(|e| e.into_inner());
        // A file version only this list still holds is one no read asks for again: kept to the cap, 128 of them and
        // their merged copies were 60 MiB of the front.
        held.retain(|e| {
            std::sync::Arc::strong_count(&e.raw) > 1
                && !(std::sync::Arc::ptr_eq(&e.raw, &raw) && e.valid_from == valid_from && e.valid_until == valid_until)
        });
        while held.len() >= SETTINGS_CACHE_CAP {
            held.remove(0);
        }
        held.push(ResolvedEntry { raw, valid_from, valid_until, merged: std::sync::Arc::clone(&merged) });
    }
    merged
}

/// The settings file exactly as written, `_settings_until` doses unresolved: for a writer that rewrites the file.
pub(super) fn read_settings_file(global: &Path) -> Result<std::sync::Arc<Map<String, Value>>, String> {
    let path = global.join("settings.json");
    let before = fleetd_infra::filecache::settled_file(&path);
    if let Some((stamp, true)) = before {
        let mut held = settings_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = held.iter().position(|(p, s, _)| p == &path && *s == stamp) {
            let doc = std::sync::Arc::clone(&held[pos].2);
            fleetd_infra::filecache::touch(&mut held, pos);
            return Ok(doc);
        }
    }
    let bytes = match fleetd_infra::fs::read_regular(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(empty_settings_map()),
        Err(e) => return Err(format!("{} unreadable ({e})", path.display())),
    };
    let map = match fleetd_infra::json::decode::<Value>(&bytes) {
        Ok(Value::Object(m)) => std::sync::Arc::new(m),
        Ok(_) => return Err("settings.json is not a JSON object".to_owned()),
        Err(e) => return Err(format!("settings.json did not decode: {e}")),
    };
    if let Some((stamp, true)) = before {
        if let Some((after_stamp, true)) = fleetd_infra::filecache::settled_file(&path) {
            if after_stamp == stamp {
                let mut held = settings_cache().lock().unwrap_or_else(|e| e.into_inner());
                fleetd_infra::filecache::hold_newest(&mut held, SETTINGS_CACHE_CAP, (path, stamp, std::sync::Arc::clone(&map)), |a, b| a.0 == b.0);
            }
        }
    }
    Ok(map)
}

pub(crate) fn read_settings_map(global: &Path) -> Result<Map<String, Value>, String> {
    read_settings_cached(global).map(|m| (*m).clone())
}

pub(crate) struct DutyHostSettings<'a> { pub(crate) global: &'a Path, pub(crate) state_root: &'a Path }
impl crate::host::Settings for DutyHostSettings<'_> {
    fn get(&self, key: &str) -> Result<Value, String> {
        fleet_setting(read_settings_cached(self.global)?.as_ref(), key, self.state_root)
    }

    fn typed_record(&self) -> Option<PathBuf> {
        Some(self.global.to_path_buf())
    }
}

/// [`DutyHostSettings`] carrying optional per-duty timing overrides for tests.
pub(crate) struct TimedHostSettings<'a> {
    pub(crate) inner: DutyHostSettings<'a>,
    pub(crate) pane_tail_ttl_s: Option<f64>,
    pub(crate) submit_settle_s: Option<f64>,
}
impl crate::host::Settings for TimedHostSettings<'_> {
    fn get(&self, key: &str) -> Result<Value, String> {
        self.inner.get(key)
    }

    fn get_authority(&self, key: &str) -> Result<Value, String> {
        self.inner.get_authority(key)
    }

    fn typed_record(&self) -> Option<PathBuf> {
        self.inner.typed_record()
    }

    fn pane_tail_ttl_s(&self) -> f64 {
        self.pane_tail_ttl_s.unwrap_or(crate::host::PANE_TAIL_TTL_DEFAULT_S)
    }

    fn submit_settle_s(&self) -> f64 {
        self.submit_settle_s.unwrap_or(crate::host::SUBMIT_SETTLE_S_DEFAULT)
    }
}

/// One look at the panes of the pane host in effect ([`crate::host::detect_for`], [`crate::host::PaneCensus`]) and at the homes
/// of the registered seats, for a duty that removes rooms: `word` is the caller's own [`crate::host::METAHARNESS_ENV`].
pub fn pane_census(global: &Path, state_root: &Path, word: &str) -> Result<crate::host::PaneCensus, String> {
    let found = crate::host::detect_for(&DutyHostSettings { global, state_root }, word).map_err(|why| format!("metaharness identity did not read ({why}); pane inventory UNKNOWN"))?;
    let census = crate::host::PaneCensus::read(found, word)?;
    let register = crate::record::Register::new(state_root.join("seats"), global.join("seats")).with_global_dir(global);
    let seats = register.members_map().map_err(|why| format!("the seat register did not read ({why}); seat homes UNKNOWN"))?;
    let kept = seats
        .into_iter()
        .filter(|(seat, _)| !passed_test_seat(global, seat))
        .filter_map(|(seat, rec)| Some((seat, rec.get("worktree")?.as_str()?.to_owned())));
    Ok(census.with_homes(kept))
}

fn passed_test_seat(global: &Path, seat: &str) -> bool {
    match crate::record::archive_live(global, seat) {
        Ok((Some(rec), None)) => rec
            .get("because")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|why| why.starts_with("test seat until passed")),
        _ => false,
    }
}

/// The seat facts' settings over one read of the settings file, resolved as [`DutyHostSettings`] resolves them: unbound
/// (no fold from the front), an unreadable file is every key's error, named.
pub(crate) struct FileSettings<'a> { pub(crate) map: &'a Result<std::sync::Arc<Map<String, Value>>, String>, pub(crate) state_root: &'a Path }
impl crate::host::Settings for FileSettings<'_> {
    fn get(&self, key: &str) -> Result<Value, String> {
        match self.map {
            Ok(map) => fleet_setting(map, key, self.state_root),
            Err(why) => Err(why.clone()),
        }
    }
}

pub(crate) fn own_setting<'a>(file: &'a Map<String, Value>, key: &str) -> Option<&'a Value> {
    if let Some(v) = file.get(key) {
        return Some(v);
    }
    shipped_was().get(key).and_then(|aliases| aliases.iter().find_map(|old| file.get(old)))
}

/// One setting as duty 2 reads it: the settings file's value, else the shipped catalog's default (fleetd-store's `shipped_fleet.json`, the one table the settings store and the front's fold default from), so a key this duty reads has the catalog's shipped default, never a second hand-kept one.
pub(crate) fn fleet_setting(file: &Map<String, Value>, key: &str, state_root: &Path) -> Result<Value, String> {
    let value = own_setting(file, key).or_else(|| shipped_defaults().get(key));
    crate::bootproof::note(key, value);
    if let Some(v) = value {
        if !(matches!(key, "seats.headless_state_root" | "seats.state_root")
            && v.as_str().is_some_and(|s| s.trim().is_empty()))
        {
            return Ok(v.clone());
        }
    }
    match key {
        "seats.headless_state_root" | "seats.state_root" => Ok(json!(state_root.to_string_lossy())),
        _ => Err(format!("{key} unset")),
    }
}

pub(crate) fn hook_settings(global_dir: &Path) -> Map<String, Value> {
    hook_settings_in(
        read_settings_map(global_dir).unwrap_or_default(),
        global_dir,
        running_release_estate().as_deref(),
    )
}

fn hook_settings_in(mut map: Map<String, Value>, global_dir: &Path, running: Option<&Path>) -> Map<String, Value> {
    let global = global_dir.to_string_lossy().into_owned();
    for key in crate::seathooks::HOOK_PATH_KEYS {
        if key == crate::seathooks::ESTATE_ROOT_KEY && own_setting(&map, key).is_none() {
            if let Some(estate) = running {
                map.insert(key.to_owned(), json!(estate.to_string_lossy()));
                continue;
            }
        }
        let Some(raw) = fleet_setting(&map, key, global_dir).ok().and_then(|v| v.as_str().map(str::to_owned)) else {
            map.remove(key);
            continue;
        };
        let raw = raw.trim().replace("{global}", &global);
        let path = match raw.strip_prefix("~/") {
            Some(rest) => format!("{}/{rest}", std::env::var("HOME").unwrap_or_default()),
            None if raw.is_empty() || raw.starts_with('/') => raw,
            None => format!("{global}/{raw}"),
        };
        map.insert(key.to_owned(), json!(path));
    }
    // The status line's switch and the folder its command writes to (seathooks::place_statusline).
    match fleet_setting(&map, crate::seathooks::STATUSLINE_KEY, global_dir).ok().filter(Value::is_boolean) {
        Some(on) => map.insert(crate::seathooks::STATUSLINE_KEY.to_owned(), on),
        None => map.remove(crate::seathooks::STATUSLINE_KEY),
    };
    match fleet_setting(&map, crate::seathooks::DEVIN_SHOW_OUTPUT_KEY, global_dir).ok().filter(Value::is_boolean) {
        Some(show) => map.insert(crate::seathooks::DEVIN_SHOW_OUTPUT_KEY.to_owned(), show),
        None => map.remove(crate::seathooks::DEVIN_SHOW_OUTPUT_KEY),
    };
    match fleet_setting(&map, crate::seathooks::SMALL_CLIENT_KEY, global_dir).ok().filter(Value::is_boolean) {
        Some(on) => map.insert(crate::seathooks::SMALL_CLIENT_KEY.to_owned(), on),
        None => map.remove(crate::seathooks::SMALL_CLIENT_KEY),
    };
    // Whether any agent is waited for by fleet's hook; which ones, `chat.wait` asks at each call.
    map.insert(crate::wake::waiters::HOOK_WAIT_KEY.to_owned(), json!(words_from_setting(&map, crate::wake::waiters::HOOK_WAIT_KEY, global_dir)));
    let statusline_dir = global_dir.join(fleetd_infra::STATUSLINE_DIR_REL);
    map.insert(crate::seathooks::STATUSLINE_DIR.to_owned(), json!(statusline_dir.to_string_lossy()));
    // Where the planner keeps them (planner.slots_dir; its default, `.state`, is no catalog row).
    let memos = fleet_setting(&map, "planner.slots_dir", global_dir).ok().and_then(|v| v.as_str().map(|w| w.trim().replace("{global}", &global)));
    let memos = global_dir.join(memos.as_deref().unwrap_or(".state"));
    map.insert(crate::seathooks::STATUSLINE_MEMOS.to_owned(), json!(memos.to_string_lossy()));
    // The named seats as their records' homes, `*` as the switch: the writer decides by the file it holds.
    let named = words_from_setting(&map, crate::seathooks::STATUSLINE_SEATS_KEY, global_dir);
    if named.iter().any(|seat| seat == "*") {
        map.insert(crate::seathooks::STATUSLINE_KEY.to_owned(), json!(true));
    }
    let register = crate::record::Register::new(global_dir.join("fleetd-front/seats"), global_dir.join("seats"));
    let homes: Vec<Value> = named.iter()
        .filter_map(|seat| register.get_map(seat).ok().flatten()?.get("config_home").and_then(Value::as_str).map(str::trim).filter(|h| !h.is_empty()).map(PathBuf::from))
        .map(|home| json!(std::fs::canonicalize(&home).unwrap_or(home).to_string_lossy()))
        .collect();
    map.insert(crate::seathooks::STATUSLINE_HOMES.to_owned(), Value::Array(homes));
    let user = global_dir.parent().and_then(Path::parent);
    let hooks_files: Vec<Value> = fleet_setting(&map, crate::seathooks::AGY_FILE_KEY, global_dir).ok()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default()
        .into_iter()
        .filter_map(|v| {
            let s = v.as_str()?;
            let (cli, raw) = s.split_once('=')?;
            let (cli, raw) = (cli.trim(), raw.trim());
            (!cli.is_empty() && !raw.is_empty()).then(|| {
                let expanded = fleetd_infra::fs::configwrite::expand_path(raw, user);
                json!(format!("{cli}={}", expanded.to_string_lossy()))
            })
        })
        .collect();
    if hooks_files.is_empty() {
        map.remove(crate::seathooks::AGY_FILE_KEY);
    } else {
        map.insert(crate::seathooks::AGY_FILE_KEY.to_owned(), Value::Array(hooks_files));
    }
    let backups = fleet_setting(&map, crate::seathooks::BACKUPS_KEY, global_dir).ok().and_then(|v| v.as_str().map(str::to_owned));
    match backups.map(|w| w.trim().to_owned()).filter(|w| !w.is_empty()) {
        Some(w) => map.insert(crate::seathooks::BACKUPS_KEY.to_owned(), json!(fleetd_infra::fs::configwrite::expand_path(&w, user).to_string_lossy())),
        None => map.remove(crate::seathooks::BACKUPS_KEY),
    };
    map
}

pub(crate) fn launch_release_commit(global_dir: &Path, seat: &str) -> Option<String> {
    let (estate_root, artifact_root) = release_roots(global_dir)?;
    crate::record::seat_release_commit_at(&estate_root, artifact_root.as_deref(), seat)
}

/// The live release commit of the estate the settings under `global_dir` name (its shipped default when they name none).
pub fn live_release_commit(global_dir: &Path) -> Option<String> {
    let (estate_root, _) = release_roots(global_dir)?;
    crate::record::estate_live_release_commit(&estate_root)
}

/// The estate root whose `live` link [`live_release_commit`] reads.
pub fn live_estate_root(global_dir: &Path) -> Option<PathBuf> {
    release_roots(global_dir).map(|(estate_root, _)| estate_root)
}

/// What the fabd binary is built from: its crate and those it links (a test reads its manifest), the shipped settings
/// compiled into it, and the workspace's pins.
const FABD_FROM: [&str; 5] = ["rust/crates/fleetd-fab", "rust/crates/fleetd-infra", "rust/crates/fleetd-store/src/settings", "rust/Cargo.toml", "rust/Cargo.lock"];

/// What is said of a live `commit` of `repo` that the fabd beside the front does not hold yet and that changed what fabd is
/// built from: fabd restarts at most once in fabd_node.restart_min_interval_s. None: it holds it, the change is none of
/// fabd's, or nothing says which release it runs (the newest restart in <fabd_node.root>/follow.jsonl).
/// native-only: the node's release follow, another file of that name
pub fn fabd_follows(global_dir: &Path, repo: &Path, commit: &str) -> Option<String> {
    let file = read_settings_map(global_dir).ok()?;
    let text = std::fs::read_to_string(path_setting(&file, "fabd_node.root", global_dir)?.join("follow.jsonl")).ok()?; // fail-open-allow: with no reading it is said as before
    let (at, runs) = text.lines().rev().find_map(|line| {
        let row: Value = serde_json::from_str(line).ok()?;
        Some((fleetd_infra::time::UtcTimestamp::parse_rfc3339(row["at"].as_str()?)?.unix_parts().0, row["now"].as_str()?.to_owned()))
    })?;
    let run = |args: &[&str]| std::process::Command::new("git").arg("-C").arg(repo).args(args).env_remove("GIT_DIR").output().ok();
    let code = |args: &[&str]| run(args).and_then(|o| o.status.code());
    if code(&["merge-base", "--is-ancestor", commit, &runs]) != Some(1) {
        return None;
    }
    // A landing (a merge on main's own line) is asked for what it brought itself: the wide question also holds what everybody
    // else landed since fabd started, and nearly every landing would wait for a restart that is none of its business.
    let landing = run(&["rev-list", "--first-parent", "--min-parents=2", &format!("{runs}..HEAD")])
        .is_some_and(|o| String::from_utf8_lossy(&o.stdout).lines().any(|sha| sha == commit));
    let range = if landing { format!("{commit}^1..{commit}") } else { format!("{runs}...{commit}") };
    if code(&[&["diff", "--quiet", &range, "--"], &FABD_FROM[..]].concat()) != Some(1) {
        return None;
    }
    let due = at + fleet_setting(&file, "fabd_node.restart_min_interval_s", global_dir).ok()?.as_i64()?;
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
    let zone = fleetd_infra::time::Zone::local();
    Some(if due > now { format!("fabd follows by {} {}", zone.clock_12h(due), zone.abbr_at(due)) } else { "fabd has not followed yet".into() })
}

/// A directory a setting names: `{global}` and a leading `~` expanded, a relative one under the fleet global dir.
fn path_setting(file: &Map<String, Value>, key: &str, global_dir: &Path) -> Option<PathBuf> {
    let raw = fleet_setting(file, key, global_dir).ok()?.as_str()?.trim().replace("{global}", &global_dir.to_string_lossy());
    if raw.is_empty() {
        return None;
    }
    Some(PathBuf::from(match raw.strip_prefix("~/") {
        Some(rest) => format!("{}/{rest}", std::env::var("HOME").ok().filter(|h| !h.is_empty())?.trim_end_matches('/')),
        None if raw.starts_with('/') => raw,
        None => format!("{}/{raw}", global_dir.to_string_lossy()),
    }))
}

/// The estate root (`release.follow.estate_root`) and the door's artifact root (`seats.artifact_root`) as the
/// settings file, else the shipped default, names them: `{global}` and a leading `~` expanded, a relative one under the
/// fleet global dir. None when the estate root does not read; the artifact root is optional.
pub(crate) fn release_roots(global_dir: &Path) -> Option<(PathBuf, Option<PathBuf>)> {
    let file = read_settings_map(global_dir).ok()?;
    release_roots_in(&file, global_dir, running_release_estate().as_deref())
}

fn release_roots_in(file: &Map<String, Value>, global_dir: &Path, running: Option<&Path>) -> Option<(PathBuf, Option<PathBuf>)> {
    let resolve = |key: &str| path_setting(file, key, global_dir);
    let estate_root = match own_setting(file, crate::seathooks::ESTATE_ROOT_KEY) {
        Some(_) => resolve(crate::seathooks::ESTATE_ROOT_KEY)?,
        None => running.map(Path::to_path_buf).or_else(|| resolve(crate::seathooks::ESTATE_ROOT_KEY))?,
    };
    Some((estate_root, resolve(crate::seathooks::ARTIFACT_ROOT_KEY)))
}

/// The estate the running release serves from: `<estate>` of `<estate>/releases/<sha>`, `live` naming the serving
/// release on the hub and a stranger's install alike. None outside an installed layout.
fn running_release_estate() -> Option<PathBuf> {
    let release = crate::identity::running_release_root()?;
    release.parent()?.parent().map(Path::to_path_buf)
}

pub fn converge_seat_config(global_dir: &Path, state_root: &Path, release_root: Option<&Path>) -> String {
    let homes = converge_hook_homes(global_dir).line();
    let hook_words = hook_settings(global_dir);
    let duty = super::SeatsDuty::new(global_dir, state_root, None);
    let opencode = crate::seathooks::converge_opencode(&global_dir.join("seats"), &hook_words);
    let devin = crate::seathooks::converge_devin(&global_dir.join("seats"), &hook_words);
    let codex = if super::lifecycle::has_enrolled_codex_seat(&duty) {
        crate::seathooks::converge_codex(&hook_words)
    } else {
        "no codex seat enrolled".to_owned()
    };
    let agy = crate::seathooks::converge_agy(&hook_words);
    let (skills, roles, guides) = match super::lifecycle::seat_homes(&duty) {
        Ok(seat_homes) => {
            let skills = super::lifecycle::skills_sync_in(&duty, &seat_homes, "skills sync", true);
            let skills = if skills.rc == 0 { skills_tally(&skills.lines) } else { format!("refused ({})", skills.notes.join("; ")) };
            // The guides first: a recipe leaves out the tool guide only where the home's rules file already holds it.
            let guides = super::lifecycle::guides_sync_in(&duty, &seat_homes, release_root, "guides", true);
            let roles = super::lifecycle::roles_sync_in(&duty, &seat_homes, release_root, "roles", true);
            (skills, render_tally(&roles), render_tally(&guides))
        }
        Err(err) => (format!("refused ({err})"), format!("refused ({err})"), format!("refused ({err})")),
    };
    format!("hook homes: {homes}; opencode plugins: {opencode}; devin configs: {devin}; codex hooks: {codex}; agy hooks: {agy}; skills: {skills}; roles: {roles}; guides: {guides}")
}

/// A roles or guides pass as counts, naming each home or file it refused (a flip's report carries no line per one already
/// rendered).
fn render_tally(answer: &CliAnswer) -> String {
    if !answer.notes.is_empty() && answer.lines.is_empty() {
        return format!("refused ({})", answer.notes.join("; "));
    }
    let (mut ok, mut written, mut aside) = (0, 0, 0);
    let mut named = Vec::new();
    for line in &answer.lines {
        let line = line.trim();
        if line.starts_with("OK ") { ok += 1; }
        else if line.starts_with("CHANGE ") { written += 1; }
        else if line.starts_with("SKIP ") { aside += 1; }
        else if line.starts_with("REFUSED ") || line.starts_with("UNSET ") || line.starts_with("roles: the overlay") { named.push(line.to_owned()); }
    }
    let mut out = format!("{ok} current, {written} written, {aside} set aside");
    if !named.is_empty() {
        out.push_str(&format!(" ({})", named.join("; ")));
    }
    out
}

/// A skills sync's lines as counts, naming each home it relinked or left in conflict (a flip's report carries no line per
/// home that was already linked).
fn skills_tally(lines: &[String]) -> String {
    let (mut ok, mut linked, mut aside) = (0, 0, 0);
    let mut named = Vec::new();
    for line in lines {
        let line = line.trim();
        if line.ends_with(": skills ok") { ok += 1; }
        else if line.ends_with(": skills link (absent)") { linked += 1; }
        else if line.starts_with("SKIP") { aside += 1; }
        else { named.push(line.to_owned()); }
    }
    let mut out = format!("{ok} linked already, {linked} linked now, {aside} set aside");
    if !named.is_empty() {
        out.push_str(&format!(" ({})", named.join("; ")));
    }
    out
}

/// While `seats.orca_own_hooks_removed` is on, Orca's own hooks leave every home `door.hook_homes` names, never the person's own `~/.claude`.
pub fn take_orca_hooks(global_dir: &Path) -> Option<String> {
    let file = read_settings_map(global_dir).ok()?;
    if file.get(crate::duty::start_env::ORCA_HOOKS_REMOVED_KEY).and_then(Value::as_bool) != Some(true) { return None; }
    let patterns: Vec<String> = fleet_setting(&file, crate::seathooks::HOOK_HOMES_KEY, global_dir).ok()
        .and_then(|v| v.as_array().map(|a| a.iter().filter_map(|w| w.as_str().map(str::to_owned)).collect()))?;
    let fleet_home = global_dir.parent().unwrap_or(global_dir);
    let persons = fleet_home.parent().and_then(|user| std::fs::canonicalize(user.join(".claude")).ok());
    let hooks = hook_settings(global_dir);
    let backups = crate::seathooks::backups_dir(&hooks).ok()?;
    let (mut taken, mut refused) = (0, Vec::new());
    for home in crate::home::config_homes(&patterns, fleet_home) {
        if persons.is_some() && std::fs::canonicalize(&home).ok() == persons { continue; }
        match crate::seathooks::remove_orca_hooks(&home, backups) {
            Ok(true) => taken += 1,
            Ok(false) => {}
            Err(why) => refused.push(format!("{}: {why}", home.display())),
        }
    }
    (taken > 0 || !refused.is_empty()).then(|| format!("taken out of {taken} homes; left: {}", refused.join("; ")))
}

pub fn converge_hook_homes(global_dir: &Path) -> crate::seathooks::HomesApplied {
    let file = read_settings_map(global_dir).unwrap_or_default();
    let patterns: Vec<String> = fleet_setting(&file, crate::seathooks::HOOK_HOMES_KEY, global_dir).ok()
        .and_then(|v| v.as_array().map(|a| a.iter().filter_map(|w| w.as_str().map(str::to_owned)).collect()))
        .unwrap_or_default();
    let homes = crate::home::config_homes(&patterns, global_dir.parent().unwrap_or(global_dir));
    if homes.is_empty() {
        return crate::seathooks::HomesApplied {
            refused: vec![format!("{} names no config home on this estate ({})", crate::seathooks::HOOK_HOMES_KEY, patterns.join(", "))],
            ..Default::default()
        };
    }
    let fleet_home = global_dir.parent().unwrap_or(global_dir);
    let hooks_map = hook_settings(global_dir);
    let Some(opted) = code_mode_homes_state(global_dir, &global_dir.join("fleetd-front"), &file) else {
        return crate::seathooks::converge_homes(&homes, &hooks_map);
    };
    let claude_homes = claude_homes_set(global_dir, fleet_home, &file);
    let proxy_root = std::fs::canonicalize(global_dir.join("seats")).unwrap_or_else(|_| global_dir.join("seats"));
    crate::seathooks::converge_homes_with_code_mode(&homes, &hooks_map, &claude_homes, &opted, &proxy_root)
}

/// Whether a home is one whose sessions ask no account question, by the rule the harness keys write
/// (crate::harnesskeys::AccountQuestion); None where that rule leaves the home's word as it is.
pub fn account_question_off(global_dir: &Path, state_root: &Path, cdir: &Path) -> Result<Option<bool>, String> {
    let duty = super::SeatsDuty::new(global_dir, state_root, None);
    let settings = start_settings_map(global_dir)?;
    use crate::harnesskeys::QuestionWord;
    Ok(super::lifecycle::harness_want(&duty, &settings).account_question.and_then(|q| match q.word(cdir) {
        QuestionWord::Off => Some(true),
        QuestionWord::Asked(_) => Some(false),
        QuestionWord::Unread(_) => None,
    }))
}

/// How far a Claude home has drifted off fleet's harness keys (crate::harnesskeys), read dry, for `fleet seat doctor`: the plan
/// a start would write. Ok(None): `seatconfig.claude_homes` does not name the home; Ok(Some(said)): what a render would
/// change, empty when the home already holds fleet's word.
pub fn harness_drift(global_dir: &Path, state_root: &Path, cdir: &Path) -> Result<Option<Vec<String>>, String> {
    super::lifecycle::harness_for_home(&super::SeatsDuty::new(global_dir, state_root, None), cdir, false)
}

pub fn converge_harness_keys(global_dir: &Path, state_root: &Path) -> String {
    let duty = super::SeatsDuty::new(global_dir, state_root, None);
    let answer = super::lifecycle::harness_sync(&duty, "harness keys", true);
    if !answer.notes.is_empty() && answer.lines.is_empty() {
        return format!("refused ({})", answer.notes.join("; "));
    }
    let (mut ok, mut written, mut aside) = (0, 0, 0);
    let mut named = Vec::new();
    for line in &answer.lines {
        let line = line.trim();
        if line.starts_with("OK ") { ok += 1; }
        else if line.starts_with("CHANGE ") { written += 1; }
        else if line.starts_with("SKIP ") { aside += 1; }
        else if line.starts_with("REFUSED ") || line.starts_with("NOTE ") { named.push(line.to_owned()); }
    }
    let mut out = format!("{ok} current, {written} written, {aside} set aside");
    if !named.is_empty() {
        out.push_str(&format!(" ({})", named.join("; ")));
    }
    out
}

/// The expert library's settings (crate::experts::Knobs), each read as [`fleet_setting`] reads it.
pub(crate) fn expert_knobs(global: &Path, state_root: &Path) -> Result<crate::experts::Knobs, String> {
    let file = read_settings_map(global)?;
    crate::experts::Knobs::read(&|key| fleet_setting(&file, key, state_root))
}

/// The shipped fleet catalog's defaults by key, read once per process. The catalog is fleetd-store's own file, included
/// as data: this crate stays off the store crate (`tests/duty2_naming_canon.rs` case14), and reads its values, never
/// a copy of them.
pub(crate) fn shipped_defaults() -> &'static Map<String, Value> {
    static DEFAULTS: std::sync::OnceLock<Map<String, Value>> = std::sync::OnceLock::new();
    DEFAULTS.get_or_init(|| {
        let catalog = fleetd_infra::json::compiled_in(shipped_fleet_catalog());
        let keys = catalog.get("keys").and_then(Value::as_object);
        keys.into_iter().flatten().filter_map(|(k, entry)| Some((k.clone(), entry.get("default")?.clone()))).collect()
    })
}

/// The shipped default of a number key: what a reader of the settings file alone falls back to.
pub(crate) fn shipped_num(key: &str) -> f64 { shipped_defaults().get(key).and_then(Value::as_f64).unwrap_or_default() }

fn shipped_fleet_catalog() -> &'static str {
    fleetd_infra::tree_text!(include_str!("../../../fleetd-store/src/settings/shipped_fleet.json"))
}

fn shipped_was() -> &'static std::collections::BTreeMap<String, Vec<String>> {
    static WAS: std::sync::OnceLock<std::collections::BTreeMap<String, Vec<String>>> = std::sync::OnceLock::new();
    WAS.get_or_init(|| {
        let catalog = fleetd_infra::json::compiled_in(shipped_fleet_catalog());
        let keys = catalog.get("keys").and_then(Value::as_object);
        keys.into_iter()
            .flatten()
            .filter_map(|(k, entry)| {
                let aliases: Vec<String> = match entry.get("was") {
                    Some(Value::String(s)) => vec![s.clone()],
                    Some(Value::Array(xs)) => xs.iter().filter_map(Value::as_str).map(str::to_owned).collect(),
                    _ => return None,
                };
                (!aliases.is_empty()).then(|| (k.clone(), aliases))
            })
            .collect()
    })
}

/// The settings a start reads, as one map: the shipped catalog's defaults under the settings file's own words (the
/// order [`fleet_setting`] answers one key in).
pub(crate) fn start_settings_map(global: &Path) -> Result<Map<String, Value>, String> {
    let file = read_settings_cached(global)?;
    let mut map = shipped_defaults().clone();
    map.extend(file.iter().map(|(k, v)| (k.clone(), v.clone())));
    for (canon, aliases) in shipped_was() {
        if !file.contains_key(canon) {
            if let Some(v) = aliases.iter().find_map(|old| file.get(old)) {
                map.insert(canon.clone(), v.clone());
            }
        }
    }
    Ok(map)
}

/// Keep Fab's bounds alongside its defaults; launch must validate the effective cap, not just parse it.
fn shipped_fab_keys() -> &'static Map<String, Value> {
    static NONE: std::sync::LazyLock<Map<String, Value>> = std::sync::LazyLock::new(Map::new);
    fleetd_infra::json::compiled_in(shipped_fab_catalog())["keys"].as_object().unwrap_or(&NONE)
}

/// Read-only effective Fab cap. Resolve expiry before validating the restored value. No settings or ledger writes.
pub(super) fn lsp_cap(fleet_home: &Path) -> Result<Option<(Value, String)>, String> {
    use fleetd_infra::settings_until::{lapsed_keys, view_key_with_until};
    let key = start_env::LSP_KEY;
    let Some(entry) = shipped_fab_keys().get(key) else { return Ok(None) };
    let path = fab_home(fleet_home).join("_global/settings.json");
    let doc = crate::wake::read::read_regular(&path).and_then(|bytes| bytes.map(|b|
        fleetd_infra::json::decode_strict(&b).map_err(|e| e.to_string())).transpose());
    let mut source = String::from("default");
    let mut ended = "";
    match doc {
        Ok(Some(Value::Object(doc))) => {
            let now = fleetd_infra::time::UtcTimestamp::now().ok_or("Fab resource settings clock is UNKNOWN")?.as_unix_f64();
            let (value, until) = view_key_with_until(&doc, key, now);
            if lapsed_keys(&doc, now).iter().any(|k| k == key) { ended = " (expired)"; }
            if let Some(value) = value {
                if value.as_u64().is_some_and(|n| entry["min"].as_u64().is_some_and(|lo| lo <= n)
                    && entry["max"].as_u64().is_some_and(|hi| n <= hi)) {
                    let until = until.map(|u| format!(" until {u}")).unwrap_or_default();
                    return Ok(Some((value, format!("fab override{until}{ended}"))));
                }
                source = "default; override refused: outside the catalog integer bounds".into();
            }
        }
        Err(why) => source = format!("default; {} would not read ({why})", path.display()),
        _ => {}
    }
    Ok(entry.get("default").map(|v| (v.clone(), format!("{source}{ended}"))))
}

fn shipped_fab_catalog() -> &'static str {
    fleetd_infra::tree_text!(include_str!("../../../fleetd-store/src/settings/shipped_fab.json"))
}

pub(super) fn fab_setting(fleet_home: &Path, key: &str) -> Option<Value> {
    let path = fab_home(fleet_home).join("_global").join("settings.json");
    let own = crate::wake::read::read_regular(&path).ok().flatten()
        .and_then(|bytes| fleetd_infra::json::decode::<Value>(&bytes).ok())
        .and_then(|doc| doc.get(key).cloned());
    own.or_else(|| shipped_fab_keys().get(key)?.get("default").cloned())
}

/// The classifier's facts for one seat, from the record and the census. A fact no instrument here reads stays
/// `Fact::Unknown` with its reason in `details`, which the verdict then names.
pub(crate) fn read_setting(global_dir: &Path, key: &str) -> Option<Value> {
    read_settings_cached(global_dir).ok()?.get(key).cloned()
}

/// [`fleet_setting`] for a caller outside the duty.
pub(crate) fn setting_or_shipped(global_dir: &Path, key: &str) -> Result<Value, String> {
    fleet_setting(read_settings_cached(global_dir)?.as_ref(), key, global_dir)
}

pub(super) fn setting_words(map: &Map<String, Value>, key: &str) -> Vec<String> {
    map.get(key).and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect()).unwrap_or_default()
}

/// A words setting through the host settings (the shipped catalog under the host override); one that does not read is empty.
pub(super) fn setting_words_of(hs: &DutyHostSettings<'_>, key: &str) -> Vec<String> {
    use crate::host::Settings;
    hs.get(key).ok().and_then(|v| v.as_array().map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())).unwrap_or_default()
}

pub(crate) fn skills_hub_dir(global_dir: &Path) -> Option<PathBuf> {
    std::env::var_os("FLEET_SKILLS_CANONICAL").map(PathBuf::from).filter(|p| p.is_dir())
        .or_else(|| { let p = global_dir.join("skills-hub"); p.is_dir().then_some(p) })
}

/// `seat.env` as every setting is read ([`fleet_setting`]): the host's words, else the shipped catalog's (the families'
/// measured windows and caps). A host that sets the key replaces the catalog's whole list.
pub(super) fn seat_env_words(file: &Map<String, Value>) -> Vec<String> {
    let words = file.get(crate::recipe::SEAT_ENV_KEY).or_else(|| shipped_defaults().get(crate::recipe::SEAT_ENV_KEY));
    words.and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect()).unwrap_or_default()
}

pub(super) fn positive_int_val(v: Option<&Value>) -> Option<i64> {
    match v? { Value::Number(n) => n.as_i64().filter(|&x| x > 0), Value::String(s) => s.trim().parse::<i64>().ok().filter(|&x| x > 0), _ => None }
}

pub(super) fn pane_host_setting(global: &Path) -> String {
    let raw = read_settings_map(global).ok()
        .and_then(|map| map.get("seats.pane_host").and_then(Value::as_str).map(str::to_owned))
        .filter(|s| !s.trim().is_empty());
    match raw.as_deref().map(str::trim) {
        None | Some(crate::host::AUTO_HOST) => {
            crate::host::auto_pick(&DutyHostSettings { global, state_root: global })
                .map(|(name, _)| name)
                .unwrap_or_else(|_| "headless".to_owned())
        }
        Some(explicit) => explicit.to_owned(),
    }
}

fn words_from_setting(file: &Map<String, Value>, key: &str, global_dir: &Path) -> Vec<String> {
    fleet_setting(file, key, global_dir).ok()
        .and_then(|v| v.as_array().map(|a| a.iter().filter_map(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned).collect()))
        .unwrap_or_default()
}

fn claude_homes_set(global_dir: &Path, fleet_home: &Path, file: &Map<String, Value>) -> std::collections::BTreeSet<PathBuf> {
    let patterns = words_from_setting(file, crate::seathooks::CLAUDE_HOMES_KEY, global_dir);
    crate::home::config_homes(&patterns, fleet_home).into_iter().collect()
}

fn code_mode_homes_state(global_dir: &Path, state_root: &Path, file: &Map<String, Value>) -> Option<std::collections::BTreeSet<PathBuf>> {
    let listed = words_from_setting(file, crate::seathooks::CODE_MODE_SEATS_KEY, global_dir);
    if listed.is_empty() {
        return Some(std::collections::BTreeSet::new());
    }
    let seats_dir = state_root.join("seats");
    if !seats_dir.is_dir() {
        return None;
    }
    let proxy_root = std::fs::canonicalize(global_dir.join("seats")).unwrap_or_else(|_| global_dir.join("seats"));
    let reg = crate::record::Register::new(seats_dir, global_dir.join("seats"));
    let mut opted = std::collections::BTreeSet::new();
    for seat in listed {
        let Ok(Some(rec)) = reg.get_map(&seat) else { continue };
        let Some(cdir) = rec.get("config_home").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) else { continue };
        let real = std::fs::canonicalize(cdir).unwrap_or_else(|_| PathBuf::from(cdir));
        if real.starts_with(&proxy_root) {
            continue;
        }
        opted.insert(real);
    }
    Some(opted)
}

/// Converge `env.CLAUDE_CODE_EXPERIMENTAL_CODE_MODE` on one non-proxy Claude seat's `config_home/settings.json`
/// at seat start: sets `"1"` when the seat or any seat sharing its canonical home is in `seatconfig.code_mode_seats`,
/// strips a stale word when the home is in `seatconfig.claude_homes` and no listed seat names it, and leaves proxy
/// homes under `_global/seats/` untouched. Without `apply`, checks every refusal without writing.
pub(super) fn converge_seat_code_mode(global_dir: &Path, state_root: &Path, seat: &str, rec: &Map<String, Value>, apply: bool) -> Result<(), String> {
    if rec.get("harness").and_then(Value::as_str) == Some(crate::recipe::CLAUDE_PROXY) {
        return Ok(());
    }
    let Some(cdir) = rec.get("config_home").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(());
    };
    let file = read_settings_map(global_dir).unwrap_or_default();
    let fleet_home = global_dir.parent().unwrap_or(global_dir);
    let user_home = fleet_home.parent().unwrap_or(fleet_home);
    let mut estate_patterns = words_from_setting(&file, crate::seathooks::HOOK_HOMES_KEY, global_dir);
    estate_patterns.extend(words_from_setting(&file, crate::seathooks::CLAUDE_HOMES_KEY, global_dir));
    let estate = crate::home::estate_homes(&estate_patterns, fleet_home);
    let anchored = crate::home::config_dir(Path::new(cdir), &estate, user_home).map_err(|e| e.to_string())?;
    let real = std::fs::canonicalize(&anchored).unwrap_or_else(|_| anchored.clone());
    let proxy_root = std::fs::canonicalize(global_dir.join("seats")).unwrap_or_else(|_| global_dir.join("seats"));
    if real.starts_with(&proxy_root) {
        return Ok(());
    }
    let words = hook_settings(global_dir);
    let backups = apply.then_some(crate::seathooks::backups_dir(&words)?);
    let listed = words_from_setting(&file, crate::seathooks::CODE_MODE_SEATS_KEY, global_dir);
    if listed.iter().any(|s| s == seat) {
        crate::seathooks::converge_code_mode_file(&anchored, true, true, backups)?;
        return Ok(());
    }
    let Some(opted) = code_mode_homes_state(global_dir, state_root, &file) else {
        return Ok(());
    };
    if opted.contains(&real) {
        crate::seathooks::converge_code_mode_file(&anchored, true, true, backups)?;
        return Ok(());
    }
    if claude_homes_set(global_dir, fleet_home, &file).contains(&real) {
        crate::seathooks::converge_code_mode_file(&anchored, false, false, backups)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn fabd_is_built_from_every_crate_its_manifest_links() {
        let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().expect("crates");
        let mut linked = vec!["fleetd-fab".to_owned()];
        let mut at = 0;
        while let Some(name) = linked.get(at).cloned() {
            let manifest = std::fs::read_to_string(crates.join(&name).join("Cargo.toml")).expect("manifest");
            let normal = manifest.split("[dev-dependencies]").next().unwrap_or_default();
            let more = normal.lines().filter_map(|l| Some(l.split_once("path = \"../")?.1.split('"').next()?.to_owned()));
            linked.extend(more.filter(|c| !linked.contains(c)).collect::<Vec<_>>());
            at += 1;
        }
        assert!(linked.len() > 1 && linked.iter().all(|c| FABD_FROM.contains(&format!("rust/crates/{c}").as_str())), "FABD_FROM lacks one of {linked:?}");
    }

    #[test]
    fn release_roots_follows_the_running_release_only_when_the_setting_is_unset() {
        let global = Path::new("/synthetic/_global");
        let stranger = Path::new("/synthetic/.fleet/_global/artifacts/fleet/runtime");
        let file = Map::new();
        assert_eq!(release_roots_in(&file, global, Some(stranger)).map(|r| r.0), Some(stranger.to_path_buf()));
        let want = PathBuf::from("/synthetic/_global/artifacts/fleet/runtime");
        assert_eq!(release_roots_in(&file, global, None).map(|r| r.0), Some(want));
        let mut set = Map::new();
        set.insert(crate::seathooks::ESTATE_ROOT_KEY.to_owned(), json!("/custom/estate"));
        assert_eq!(release_roots_in(&set, global, Some(stranger)).map(|r| r.0), Some(PathBuf::from("/custom/estate")));
    }

    /// `hook_settings_in` matches `release_roots_in`: an unset `release.follow.estate_root` follows the
    /// running release's estate when present, falls back to the shipped default outside an installed layout, and
    /// honors an explicit setting in `settings.json`.
    #[test]
    fn hook_settings_follows_the_running_release_only_when_the_setting_is_unset() {
        let global = Path::new("/synthetic/_global");
        let stranger = Path::new("/synthetic/.fleet/_global/artifacts/fleet/runtime");
        let got_stranger = hook_settings_in(Map::new(), global, Some(stranger));
        assert_eq!(
            got_stranger.get(crate::seathooks::ESTATE_ROOT_KEY).and_then(Value::as_str),
            Some("/synthetic/.fleet/_global/artifacts/fleet/runtime"),
        );
        let got_default = hook_settings_in(Map::new(), global, None);
        assert_eq!(
            got_default.get(crate::seathooks::ESTATE_ROOT_KEY).and_then(Value::as_str),
            Some("/synthetic/_global/artifacts/fleet/runtime"),
        );
        let mut set = Map::new();
        set.insert(crate::seathooks::ESTATE_ROOT_KEY.to_owned(), json!("/custom/estate"));
        let got_set = hook_settings_in(set, global, Some(stranger));
        assert_eq!(
            got_set.get(crate::seathooks::ESTATE_ROOT_KEY).and_then(Value::as_str),
            Some("/custom/estate"),
        );
    }

    #[test]
    fn hook_settings_follows_running_release_estate_end_to_end() {
        const CHILD_ENV: &str = "FLEET_TEST_HOOK_SETTINGS_CHILD";
        if let Some(root) = std::env::var_os(CHILD_ENV) {
            let root = PathBuf::from(root);
            let want_estate = root.join("runtime").to_string_lossy().into_owned();
            let unset = root.join("unset");
            let got_unset = hook_settings(&unset);
            assert_eq!(
                got_unset.get(crate::seathooks::ESTATE_ROOT_KEY).and_then(Value::as_str),
                Some(want_estate.as_str()),
                "unset estate_root must follow running_release_estate(), not shipped artifacts/fleet/runtime",
            );
            let set = root.join("set");
            let got_set = hook_settings(&set);
            assert_eq!(
                got_set.get(crate::seathooks::ESTATE_ROOT_KEY).and_then(Value::as_str),
                Some("/custom/estate"),
                "explicit release.follow.estate_root in settings.json must still win",
            );
            return;
        }
        let root = std::env::temp_dir().join(format!("current-hook-settings-stranger-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let release = root.join("runtime/releases/0123456789abcdef");
        std::fs::create_dir_all(release.join("bin")).expect("create release dir");
        std::fs::create_dir_all(root.join("unset")).expect("create unset global dir");
        std::fs::create_dir_all(root.join("set")).expect("create set global dir");
        std::fs::write(
            root.join("set/settings.json"),
            serde_json::to_vec(&json!({ crate::seathooks::ESTATE_ROOT_KEY: "/custom/estate" })).expect("encode settings"),
        )
        .expect("write settings.json");
        let out = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args([
                "--exact",
                "duty::settings::tests::hook_settings_follows_running_release_estate_end_to_end",
                "--test-threads=1",
                "--nocapture",
            ])
            .env(CHILD_ENV, &root)
            .env("FLEET_RELEASE_ROOT", &release)
            .stdin(std::process::Stdio::null())
            .output()
            .expect("spawn child test");
        let _ = std::fs::remove_dir_all(&root);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        if !out.status.success() {
            let detail: String = stderr.lines().chain(stdout.lines()).map(|l| format!("child| {l}\n")).collect();
            panic!("child hook_settings test failed ({}):\n{detail}", out.status);
        }
        assert!(stdout.contains("test result: ok. 1 passed"), "child selected no test");
    }

    /// RED-FIRST TOOTH: when `settings.json` carries a lapsed `_settings_until` entry, repeated
    /// `read_settings_cached` calls must reuse the same resolved `Arc` instead of cloning the full
    /// settings map twice and re-running `by_word` on every call.
    #[test]
    fn read_settings_cached_reuses_arc_across_lapsed_until_window() {
        let root = std::env::temp_dir().join(format!("settings-lapsed-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("create root");
        let doc = json!({
            "seats.expired_key": 14400,
            "_settings_until": {
                "seats.expired_key": {
                    "value": 14400,
                    "until": 1_000_000.0,
                    "prior": null,
                    "prior_present": false
                },
                "seats.future_key": {
                    "value": 99,
                    "until": 4_000_000_000.0,
                    "prior": 10,
                    "prior_present": true
                }
            },
            "seats.future_key": 99
        });
        std::fs::write(root.join("settings.json"), serde_json::to_vec(&doc).unwrap()).unwrap();
        let _clk = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(3));
        let first = read_settings_cached(&root).expect("first read");
        let second = read_settings_cached(&root).expect("second read");
        let raw = read_settings_file(&root).expect("raw read");
        let _ = std::fs::remove_dir_all(&root);
        assert!(first.get("seats.expired_key").is_none(), "lapsed override must revert");
        assert_eq!(first.get("seats.future_key"), Some(&json!(99)), "unlapsed override must hold");
        assert!(
            std::sync::Arc::ptr_eq(&first, &second),
            "read_settings_cached must reuse the cached resolved Arc while no _settings_until deadline is crossed"
        );
        // Crossing the second deadline must invalidate the window and restore the prior value.
        let before_second = resolve_settings_at(std::sync::Arc::clone(&raw), 3_999_999_999.0);
        let after_second = resolve_settings_at(std::sync::Arc::clone(&raw), 4_000_000_001.0);
        let after_second_again = resolve_settings_at(raw, 4_000_000_050.0);
        assert_eq!(before_second.get("seats.future_key"), Some(&json!(99)));
        assert_eq!(after_second.get("seats.future_key"), Some(&json!(10)));
        assert!(!std::sync::Arc::ptr_eq(&before_second, &after_second));
        assert!(std::sync::Arc::ptr_eq(&after_second, &after_second_again));
    }

    #[test]
    fn role_trait_rows_preserves_carried_traits_and_respects_mixed_case_overrides() {
        let root = std::env::temp_dir().join(format!("role-traits-duty-settings-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("create root");
        let doc = json!({
            "goals.refresh_roles": ["lead"],
            "goals.refresh_period_seats": ["*=6h"],
            "chat.review_reroute_skip": ["Seat-B", "Seat-C"],
            "runnext.pair_skip_seats": ["seat-b"],
            "seats.role_traits": [
                "*=brief:worker",
                "seat:seat-b=goal_period:1h",
                "seat:Seat-C=reviews:on"
            ]
        });
        std::fs::write(root.join("settings.json"), serde_json::to_vec(&doc).unwrap()).unwrap();
        let rows = role_trait_rows(&root);
        let _ = std::fs::remove_dir_all(&root);

        let b = role_traits::Traits::new(&rows, "seat-b", Some("lead"));
        assert!(b.on(role_traits::GOAL_LOOP), "carried *=goal_loop:on must survive *=brief:worker: {rows:?}");
        assert_eq!(b.get(role_traits::BRIEF).value, "worker", "override *=brief:worker must apply: {rows:?}");
        assert!(!b.on(role_traits::REVIEWS), "carried reviews:off must survive seat:seat-b=goal_period:1h: {rows:?}");
        assert!(!b.on(role_traits::OFFERS), "carried offers:off must survive seat:seat-b=goal_period:1h: {rows:?}");
        assert_eq!(b.get(role_traits::GOAL_PERIOD).value, "1h", "override goal_period:1h must apply: {rows:?}");

        let c = role_traits::Traits::new(&rows, "seat-c", Some("lead"));
        assert!(c.on(role_traits::REVIEWS), "mixed-case seat:Seat-C=reviews:on must beat carried seat:seat-c=reviews:off: {rows:?}");
        assert_eq!(c.get(role_traits::GOAL_PERIOD).value, "6h", "carried *=goal_period:6h must survive *=brief:worker: {rows:?}");

        // This list gives rights: the shipped row a delta drops stays out.
        let mut map = json!({"seats.role_grants": {"add": [], "drop": ["expert=seats.manage,settings.set"]}}).as_object().unwrap().clone();
        merge_keyed_words(&mut map);
        assert_eq!(map["seats.role_grants"], json!([]));
    }
}
