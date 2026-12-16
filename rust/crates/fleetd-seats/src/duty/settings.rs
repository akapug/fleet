use super::*;

const SETTINGS_CACHE_CAP: usize = 16;
const SETTINGS_RACY_S: f64 = 2.0;

type SettingsStamp = (u64, u64, u64, u32, i128, i128);
type SettingsCacheEntry = (PathBuf, SettingsStamp, std::sync::Arc<Map<String, Value>>);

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

fn settings_stat(path: &Path) -> Option<(SettingsStamp, bool)> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::symlink_metadata(path).ok()?;
    if !m.is_file() {
        return None;
    }
    let mtime_ns = i128::from(m.mtime()) * 1_000_000_000 + i128::from(m.mtime_nsec());
    let ctime_ns = i128::from(m.ctime()) * 1_000_000_000 + i128::from(m.ctime_nsec());
    let now = fleetd_infra::time::unix_now_ns().map_or(0.0, |ns| ns as f64 * 1e-9);
    let changed = (m.mtime() as f64 + m.mtime_nsec() as f64 * 1e-9)
        .max(m.ctime() as f64 + m.ctime_nsec() as f64 * 1e-9);
    let settled = now - changed >= SETTINGS_RACY_S;
    Some(((m.dev(), m.ino(), m.len(), m.mode(), mtime_ns, ctime_ns), settled))
}

/// The settings file as a reader resolves it now: an `--until` dose whose deadline passed reads as the value it
/// replaced, or absent (fleetd_infra::settings_until::until_view, the read `fleet settings get` applies). The stat-keyed
/// cache below holds the raw file, since a deadline passing moves no stamp (12-11: an 11-29 dose of
/// seats.integrator_seat, lapsed for `settings get`, still steered the wall wake's integrator check from the raw file).
pub(super) fn read_settings_cached(global: &Path) -> Result<std::sync::Arc<Map<String, Value>>, String> {
    let raw = read_settings_file(global)?;
    let now = fleetd_infra::time::UtcTimestamp::now().map_or(f64::NAN, fleetd_infra::time::UtcTimestamp::as_unix_f64);
    if fleetd_infra::settings_until::lapsed_keys(&raw, now).is_empty() {
        return Ok(raw);
    }
    Ok(std::sync::Arc::new(fleetd_infra::settings_until::until_view(&raw, now)))
}

/// The settings file exactly as written, `_settings_until` doses unresolved: for a writer that rewrites the file.
pub(super) fn read_settings_file(global: &Path) -> Result<std::sync::Arc<Map<String, Value>>, String> {
    let path = global.join("settings.json");
    let before = settings_stat(&path);
    if let Some((stamp, true)) = before {
        let mut held = settings_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = held.iter().position(|(p, s, _)| p == &path && *s == stamp) {
            let doc = std::sync::Arc::clone(&held[pos].2);
            if pos + 1 < held.len() {
                let hit = held.remove(pos);
                held.push(hit);
            }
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
        if let Some((after_stamp, true)) = settings_stat(&path) {
            if after_stamp == stamp {
                let mut held = settings_cache().lock().unwrap_or_else(|e| e.into_inner());
                held.retain(|(p, _, _)| p != &path);
                while held.len() >= SETTINGS_CACHE_CAP {
                    held.remove(0);
                }
                held.push((path, stamp, std::sync::Arc::clone(&map)));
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

/// One look at the panes of the pane host in effect ([`crate::host::detect_for`], [`crate::host::PaneCensus`]), for a duty that
/// removes rooms: `word` is the caller's own [`crate::host::METAHARNESS_ENV`].
pub fn pane_census(global: &Path, state_root: &Path, word: &str) -> Result<crate::host::PaneCensus, String> {
    let found = crate::host::detect_for(&DutyHostSettings { global, state_root }, word).map_err(|why| format!("metaharness identity did not read ({why}); pane inventory UNKNOWN"))?;
    crate::host::PaneCensus::read(found, word)
}

/// The seat facts' settings over one read of the settings file, resolved as [`DutyHostSettings`] resolves them: unbound
/// (no fold from the front), an unreadable file is every key's error, named.
pub(super) struct FileSettings<'a> { pub(super) map: &'a Result<std::sync::Arc<Map<String, Value>>, String>, pub(super) state_root: &'a Path }
impl crate::host::Settings for FileSettings<'_> {
    fn get(&self, key: &str) -> Result<Value, String> {
        match self.map {
            Ok(map) => fleet_setting(map, key, self.state_root),
            Err(why) => Err(why.clone()),
        }
    }
}

/// One setting as duty 2 reads it: the settings file's value, else the shipped catalog's default (fleetd-store's
/// `shipped_fleet.json`, the one table the settings store and the front's fold default from), so a key this duty reads has
/// the catalog's shipped default, never a second hand-kept one (12-08: such a table answered `seats.orca_user_data` with
/// "", and the runtime metadata and the daemon log resolved at the root; it also held gen3's place order and tmux prefix).
/// The seat state root is the duty's own; any other key is unset, named, never a literal.
pub(super) fn fleet_setting(file: &Map<String, Value>, key: &str, state_root: &Path) -> Result<Value, String> {
    if let Some(v) = file.get(key) {
        return Ok(v.clone());
    }
    if let Some(v) = shipped_defaults().get(key) {
        return Ok(v.clone());
    }
    match key {
        "seats.headless_state_root" | "seats.state_root" => Ok(json!(state_root.to_string_lossy())),
        _ => Err(format!("{key} unset")),
    }
}

/// The settings a seat's hook install reads (crate::seathooks::ensure_for_seat): the settings file's words, with the
/// hook line's paths (seathooks::HOOK_PATH_KEYS) read as [`fleet_setting`] reads them (the file, else the shipped
/// default), `{global}` and a leading `~` expanded, and a relative one taken under the fleet global dir, and its
/// restart wait (seathooks::RESTART_WAIT_KEY) read the same way. A key that does not read stays out, so the install
/// names it. The launch and the release's hook-home pass ([`converge_hook_homes`]) read it alike: none of these keys
/// falls to the state root, so the global dir is all it needs.
pub(crate) fn hook_settings(global_dir: &Path) -> Map<String, Value> {
    let mut map = read_settings_map(global_dir).unwrap_or_default();
    let global = global_dir.to_string_lossy().into_owned();
    for key in crate::seathooks::HOOK_PATH_KEYS {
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
    match fleet_setting(&map, crate::seathooks::RESTART_WAIT_KEY, global_dir).ok().filter(Value::is_u64) {
        Some(wait) => map.insert(crate::seathooks::RESTART_WAIT_KEY.to_owned(), wait),
        None => map.remove(crate::seathooks::RESTART_WAIT_KEY),
    };
    // agy's shared hooks file (its `agy=` word) and the config writer's backups, `~` the fleet home's user as gen3's
    // for_vendor read them (`os.path.dirname(home.fleet_home)`), never the front's own HOME.
    let user = global_dir.parent().and_then(Path::parent);
    let agy = fleet_setting(&map, crate::seathooks::AGY_FILE_KEY, global_dir).ok()
        .and_then(|v| v.as_array().and_then(|words| words.iter().filter_map(Value::as_str).find_map(|w| w.strip_prefix("agy=").map(str::to_owned))));
    let backups = fleet_setting(&map, crate::seathooks::BACKUPS_KEY, global_dir).ok().and_then(|v| v.as_str().map(str::to_owned));
    for (key, word) in [(crate::seathooks::AGY_FILE_KEY, agy), (crate::seathooks::BACKUPS_KEY, backups)] {
        match word.map(|w| w.trim().to_owned()).filter(|w| !w.is_empty()) {
            Some(w) => map.insert(key.to_owned(), json!(fleetd_infra::fs::configwrite::expand_path(&w, user).to_string_lossy())),
            None => map.remove(key),
        };
    }
    map
}

/// The live release commit a seat starts on, read from the estate's disk pointers: the seat's pin under
/// `<seats.artifact_root>/front-seats/<seat>` when present, else `<release.gen5_follow.estate_root>/live`
/// (shipped default `{global}/artifacts/fleet/gen5/live`). Returns `None` when settings are unreadable or
/// no valid 40-char lowercase hex release link resolves — never fabricated.
pub(super) fn launch_release_commit(global_dir: &Path, seat: &str) -> Option<String> {
    let (estate_root, artifact_root) = release_roots(global_dir)?;
    crate::record::seat_release_commit_at(&estate_root, artifact_root.as_deref(), seat)
}

/// The estate root (`release.gen5_follow.estate_root`) and the door's artifact root (`seats.artifact_root`) as the
/// settings file, else the shipped default, names them: `{global}` and a leading `~` expanded, a relative one under the
/// fleet global dir. None when the estate root does not read; the artifact root is optional.
pub(super) fn release_roots(global_dir: &Path) -> Option<(PathBuf, Option<PathBuf>)> {
    let file = read_settings_map(global_dir).ok()?;
    release_roots_in(&file, global_dir, running_release_estate().as_deref())
}

fn release_roots_in(file: &Map<String, Value>, global_dir: &Path, running: Option<&Path>) -> Option<(PathBuf, Option<PathBuf>)> {
    let global = global_dir.to_string_lossy();
    let resolve = |key: &str| -> Option<PathBuf> {
        let raw = fleet_setting(file, key, global_dir).ok()?.as_str()?.trim().replace("{global}", &global);
        if raw.is_empty() {
            return None;
        }
        let expanded = match raw.strip_prefix("~/") {
            Some(rest) => {
                let home = std::env::var("HOME").ok().filter(|h| !h.is_empty())?;
                format!("{}/{rest}", home.trim_end_matches('/'))
            }
            None if raw.starts_with('/') => raw,
            None => format!("{global}/{raw}"),
        };
        Some(PathBuf::from(expanded))
    };
    // An unset estate root follows the running release's own estate (the release tree's grandparent,
    // `<estate>/releases/<sha>` → `<estate>`), so a stranger's `runtime` install answers where the shipped default
    // names only the hub's `artifacts/fleet/gen5`; a set one wins, and outside an installed layout the shipped
    // default stands (dev checkouts, tests).
    let estate_root = match file.get(crate::seathooks::ESTATE_ROOT_KEY) {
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

/// Duty 2's seat-config pass at each green flip, run by the release flipped to, in its own process (`fleetd tick release
/// follow seat-config`, started by fleetd-release gen5follow `converge_homes`): the legs gen3's door ran after every release
/// apply (scripts/deploy.py `_switch_front_hooks` and `_render_seat_config`, seat_config.py `--apply --rewire`): the Claude
/// hook homes ([`converge_hook_homes`]), the OpenCode seats' plugins, agy's shared hooks file (crate::seathooks) and every
/// skills home's link to the hub (lifecycle `skills_sync`, the pass `fleet skills sync --apply` and
/// `fleet seat supervise --skills-sync --apply` run, set-aside homes skipped by name), and every Claude home's role recipes
/// from the selected culture (lifecycle `roles_sync`, crate::roles; `fleet seat supervise --render-roles --apply`), and every
/// registered seat's family guide from the same culture (lifecycle `guides_sync`, crate::guide; `fleet seat supervise
/// --render-guides --apply`), which gen3 rendered only at a start. The skills, roles and guides legs share one read of the
/// homes and one census. Each leg answers in the one line; a leg that refuses is named there and leaves the flip green, and
/// the next flip tries again.
///
/// `release_root` is the release tree whose shipped cultures (`culture/<name>`, `contrib/cultures/<name>`) are rendered: the
/// calling binary's own, so the code that fills a culture's slots is the code that shipped with it. Called in the
/// follower's process it was the release flipped away from that filled them (neon 9a9ec89eea named the tree, not the
/// code). None reads the running release.
pub fn converge_seat_config(global_dir: &Path, state_root: &Path, release_root: Option<&Path>) -> String {
    let homes = converge_hook_homes(global_dir).line();
    let hook_words = hook_settings(global_dir);
    let opencode = crate::seathooks::converge_opencode(&global_dir.join("seats"), &hook_words);
    let agy = crate::seathooks::converge_agy(&hook_words);
    let duty = super::SeatsDuty::new(global_dir, state_root, None);
    let (skills, roles, guides) = match super::lifecycle::seat_homes(&duty) {
        Ok(seat_homes) => {
            let skills = super::lifecycle::skills_sync_in(&duty, &seat_homes, "skills sync", true);
            let skills = if skills.rc == 0 { skills_tally(&skills.lines) } else { format!("refused ({})", skills.notes.join("; ")) };
            let roles = super::lifecycle::roles_sync_in(&duty, &seat_homes, release_root, "roles", true);
            let guides = super::lifecycle::guides_sync_in(&duty, &seat_homes, release_root, "guides", true);
            (skills, render_tally(&roles), render_tally(&guides))
        }
        Err(err) => (format!("refused ({err})"), format!("refused ({err})"), format!("refused ({err})")),
    };
    format!("hook homes: {homes}; opencode plugins: {opencode}; agy hooks: {agy}; skills: {skills}; roles: {roles}; guides: {guides}")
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
        else if line.starts_with("REFUSED ") || line.starts_with("roles: the overlay") { named.push(line.to_owned()); }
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

/// Duty 2's pass over the Claude config homes `door.hook_homes` names (crate::home::config_homes over the fleet home, the
/// global dir's parent, as elder and the index cap expand it), each converged on fleet's hook rows with the line a launch
/// renders ([`hook_settings`], crate::seathooks::converge_homes), at every green flip ([`converge_seat_config`]), the call
/// site gen3's door hook switch had, so every listed home converges on every release.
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

/// Duty 2's harness-keys pass at each green flip (after [`converge_seat_config`], in the same process of the release flipped
/// to, whose shipped catalog names the keys' defaults; gen3 scripts/seat_config.py's settings leg after every release apply): every Claude home
/// `seatconfig.claude_homes` names gets fleet's compaction, subagent cache lifetime and skill listing (crate::harnesskeys,
/// lifecycle `harness_sync`). The answer is counts, naming each home refused and each leg left as it is; a refusal leaves
/// the flip green and the next flip tries again.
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
        let catalog: Value = fleetd_infra::json::decode(SHIPPED_FLEET_CATALOG.as_bytes()).unwrap_or(Value::Null);
        let keys = catalog.get("keys").and_then(Value::as_object);
        keys.into_iter().flatten().filter_map(|(k, entry)| Some((k.clone(), entry.get("default")?.clone()))).collect()
    })
}
const SHIPPED_FLEET_CATALOG: &str = include_str!("../../../fleetd-store/src/settings/shipped_fleet.json");

/// The settings a start reads, as one map: the shipped catalog's defaults under the settings file's own words (the order
/// [`fleet_setting`] answers one key in). A key the host leaves at its shipped default reads that default, never absent:
/// 12-09's seat-conformance measured the raw file reading seats.native_family, compaction.carry_tail_pct /
/// carry_max_pct and seats.launch_unset as unset on every start, so 7 seats started with no family and 28 kept their
/// inherited secrets.
pub(crate) fn start_settings_map(global: &Path) -> Result<Map<String, Value>, String> {
    let file = read_settings_cached(global)?;
    let mut map = shipped_defaults().clone();
    map.extend(file.iter().map(|(k, v)| (k.clone(), v.clone())));
    Ok(map)
}

/// Fab's shipped catalog defaults by key (fleetd-store's `shipped_fab.json`, included as data like the fleet catalog).
fn shipped_fab_defaults() -> &'static Map<String, Value> {
    static DEFAULTS: std::sync::OnceLock<Map<String, Value>> = std::sync::OnceLock::new();
    DEFAULTS.get_or_init(|| {
        let catalog: Value = fleetd_infra::json::decode(SHIPPED_FAB_CATALOG.as_bytes()).unwrap_or(Value::Null);
        let keys = catalog.get("keys").and_then(Value::as_object);
        keys.into_iter().flatten().filter_map(|(k, entry)| Some((k.clone(), entry.get("default")?.clone()))).collect()
    })
}

const SHIPPED_FAB_CATALOG: &str = include_str!("../../../fleetd-store/src/settings/shipped_fab.json");

/// One fab setting as a start reads it (gen3 fabd/settingsread.py `fab_setting`, which seatlsp and storage_roots ask): fab's
/// own settings file (`<fab home>/_global/settings.json`, the home `fleetd_infra::fabhome::composed` names beside `fleet_home`), else fab's
/// shipped default; None when neither names the key.
pub(super) fn fab_setting(fleet_home: &Path, key: &str) -> Option<Value> {
    let path = fab_home(fleet_home).join("_global").join("settings.json");
    let own = crate::wake::read::read_regular(&path).ok().flatten()
        .and_then(|bytes| fleetd_infra::json::decode::<Value>(&bytes).ok())
        .and_then(|doc| doc.get(key).cloned());
    own.or_else(|| shipped_fab_defaults().get(key).cloned())
}

/// The classifier's facts for one seat, from the record and the census. A fact no instrument here reads stays
/// `Fact::Unknown` with its reason in `details`, which the verdict then names.
pub(super) fn read_setting(global_dir: &Path, key: &str) -> Option<Value> {
    read_settings_cached(global_dir).ok()?.get(key).cloned()
}

pub(super) fn setting_words(map: &Map<String, Value>, key: &str) -> Vec<String> {
    map.get(key).and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect()).unwrap_or_default()
}

pub(super) fn skills_hub_dir(global_dir: &Path) -> Option<PathBuf> {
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
    read_settings_map(global).ok()
        .and_then(|map| map.get("seats.pane_host").and_then(Value::as_str).map(str::to_owned))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "orca".to_owned())
}

/// A words setting through the host settings (the shipped catalog under the host override); one that does not read is empty.
pub(super) fn setting_words_of(hs: &DutyHostSettings<'_>, key: &str) -> Vec<String> {
    use crate::host::Settings;
    hs.get(key).ok().and_then(|v| v.as_array().map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())).unwrap_or_default()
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

/// Canonical non-proxy Claude config homes opted into `env.CLAUDE_CODE_EXPERIMENTAL_CODE_MODE` by
/// `seatconfig.code_mode_seats` (gen3 `fleetd/seatconfig.py` `code_mode_homes`). Returns `None` when
/// `seatconfig.code_mode_seats` is non-empty and `<state_root>/seats` is absent (fail-safe: never strip
/// code mode when the seat register cannot be read).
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
/// homes under `_global/seats/` untouched.
pub(super) fn converge_seat_code_mode(global_dir: &Path, state_root: &Path, seat: &str, rec: &Map<String, Value>) -> Result<(), String> {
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
    let listed = words_from_setting(&file, crate::seathooks::CODE_MODE_SEATS_KEY, global_dir);
    if listed.iter().any(|s| s == seat) {
        crate::seathooks::converge_code_mode_file(&anchored, true, true)?;
        return Ok(());
    }
    let Some(opted) = code_mode_homes_state(global_dir, state_root, &file) else {
        return Ok(());
    };
    if opted.contains(&real) {
        crate::seathooks::converge_code_mode_file(&anchored, true, true)?;
        return Ok(());
    }
    if claude_homes_set(global_dir, fleet_home, &file).contains(&real) {
        crate::seathooks::converge_code_mode_file(&anchored, false, false)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A stranger's install (docs/install.md's `runtime` estate) answers `release_roots` from the running release's
    /// estate when `release.gen5_follow.estate_root` is unset — the shipped default names only the hub's
    /// `artifacts/fleet/gen5` — while a set key still wins and no running release falls back to the default.
    #[test]
    fn release_roots_follows_the_running_release_only_when_the_setting_is_unset() {
        let global = Path::new("/synthetic/_global");
        let stranger = Path::new("/synthetic/.fleet/_global/artifacts/fleet/runtime");
        let file = Map::new();
        assert_eq!(release_roots_in(&file, global, Some(stranger)).map(|r| r.0), Some(stranger.to_path_buf()));
        let want = PathBuf::from("/synthetic/_global/artifacts/fleet/gen5");
        assert_eq!(release_roots_in(&file, global, None).map(|r| r.0), Some(want));
        let mut set = Map::new();
        set.insert(crate::seathooks::ESTATE_ROOT_KEY.to_owned(), json!("/custom/estate"));
        assert_eq!(release_roots_in(&set, global, Some(stranger)).map(|r| r.0), Some(PathBuf::from("/custom/estate")));
    }
}
