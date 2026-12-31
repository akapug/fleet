
use crate::host::orca::STATUS_PLUGIN;
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

pub const STRIPPED: [&str; 7] = ["CLAUDE_CODE_CHILD_SESSION", "CLAUDE_CODE_SESSION_ID", "CLAUDE_CODE_BRIDGE_SESSION_ID", "ANTHROPIC_BASE_URL", "ANTHROPIC_AUTH_TOKEN", "ANTHROPIC_API_KEY",
    "CLAUDE_CODE_OAUTH_TOKEN"];
pub const SCRUBBED: [&str; 5] = ["FLEET_FOLLOW_ACCOUNT", "FLEET_WORK_INTEGRATOR", "FAB_WORK_INTEGRATOR", "MELD_WORK_INTEGRATOR", crate::harnesskeys::ACCOUNT_DIALOG_OFF];
/// The ambient vendor keys, builders MCP keys, inherited profiles, room pins and leak surfaces a host unsets at every start.
pub const LAUNCH_UNSET_KEY: &str = "seats.launch_unset";
pub const ROLE_ENV: &str = "FLEET_SEAT_ROLE";
pub const PLUGIN_DIRS_ENV: &str = "CLAUDE_CODE_PLUGIN_DIRS";
pub const CARRY_PLUGIN_KEY: &str = "carry.plugin_dir";
/// The seats that load fleet's plugin for the Orca window their pane is in: seat names, `*` all, empty none.
pub const ORCA_STATUS_KEY: &str = "seats.orca_status_hooks";
/// Whether Orca's own hooks are taken out of seats' homes (crate::duty::take_orca_hooks).
pub const ORCA_HOOKS_REMOVED_KEY: &str = "seats.orca_own_hooks_removed";
/// The release estate root (fleetd-seats duty/settings `release_roots` reads the same key) and its shipped default, so the
/// carry plugin resolves from the release the install runs.
use fleetd_infra::release_estate::ESTATE_ROOT_KEY;
const ESTATE_ROOT_LEGACY_KEY: &str = "release.follow.estate_root";
const DEFAULT_ESTATE_ROOT: &str = "{global}/artifacts/fleet/runtime";
pub const SUBAGENT_MODEL_ENV: &str = "CLAUDE_CODE_SUBAGENT_MODEL";
/// A headless helper's marker carried from its start to its hook calls: the hooks duty promotes it to the payload's
/// `agent_id`/`agent_type` (the fields a Claude subagent's own hook payload carries), so every hook treats the helper
/// as a child agent of its seat, never as the seat's main process. It is a marker OF the helper's own start and nothing
/// else: a start that is not that helper sheds it ([`HELPER_AGENT_ENV`] is not in [`unset_names`], so nothing else can
/// put it back), the way [`ROLE_ENV`] sheds for anyone but a recorded lead (start.rs `start_env::role`).
pub const HELPER_AGENT_ENV: &str = "FLEET_HELPER_AGENT";
/// The extra request headers Claude Code sends, one `Name: value` a line.
pub const CUSTOM_HEADERS_ENV: &str = "ANTHROPIC_CUSTOM_HEADERS";
/// The header that names a headless helper's row to the seat's local gate, which marks no other session: without it
/// a `claude -p` looks like the seat's main chat there and goes before it.
pub const RUNNER_HEADER: &str = "x-fleet-runner";

/// Name ROW to the local gate a Claude helper's start goes through; a start with no such gate, so a vendor's, gets nothing.
/// Headers already set stay. The row's id keeps letters, digits, `/` and `-` alone, so it can add no header of its own.
pub fn mark_runner(env: &mut BTreeMap<String, String>, row: &str) {
    let row: String = row.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '-')).collect();
    if row.is_empty() || !env.get("ANTHROPIC_BASE_URL").is_some_and(|url| crate::proxytriple::on_loopback(url)) { return; }
    let headers = env.entry(CUSTOM_HEADERS_ENV.to_owned()).or_default();
    if !headers.is_empty() { headers.push('\n'); }
    headers.push_str(&format!("{RUNNER_HEADER}: {row}"));
}

pub const MODEL_LABEL: &str = "FLEET_MODEL_ID";
pub const LSP_KEY: &str = "seat.lsp_memory_max_mb";
pub const LSP_ENV: &str = "FLEET_LSP_MEMORY_MAX_MB";
pub const LSP_LEDGER_ENV: &str = "FLEET_LSP_LEDGER";
const LSP_LEDGER: &str = "seat-lsp.jsonl";

fn text(v: Option<&Value>) -> Option<&str> { v.and_then(Value::as_str).filter(|s| !s.is_empty()) }

fn words(settings: &Map<String, Value>, key: &str) -> Vec<String> {
    settings.get(key).and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect()).unwrap_or_default()
}

pub fn unset_names(settings: &Map<String, Value>, record: &Map<String, Value>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let adopted = record.get("launch_unset").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_owned);
    for name in STRIPPED.iter().chain(SCRUBBED.iter()).map(|s| (*s).to_owned()).chain(words(settings, LAUNCH_UNSET_KEY)).chain(adopted) {
        if crate::recipe::valid_env_name(&name) && !out.contains(&name) { out.push(name); }
    }
    out
}

/// The window words (crate::recipe::WINDOW_NAMES) the seat's config home `settings.json` `env` sets to a positive
/// integer, read once; a record with no config home, a missing or unreadable file, or a value that does not read
/// sets none. The harness lays this env over its launch words, so a name it holds is the seat's window and `fleet
/// seat window` reads it first.
pub fn home_windows(record: &Map<String, Value>) -> BTreeMap<&'static str, i64> {
    let Some(home) = text(record.get("config_home")) else { return BTreeMap::new() };
    let Ok(Some(bytes)) = crate::wake::read::read_regular(&Path::new(home).join("settings.json")) else { return BTreeMap::new() };
    let Ok(doc) = fleetd_infra::json::decode::<Value>(&bytes) else { return BTreeMap::new() };
    crate::recipe::WINDOW_NAMES.into_iter()
        .filter_map(|name| super::settings::positive_int_val(doc.get("env").and_then(|e| e.get(name))).map(|n| (name, n)))
        .collect()
}

pub fn shed_home_windows(record: &Map<String, Value>, adopted: &mut BTreeMap<String, String>) -> Vec<String> {
    if !crate::recipe::WINDOW_NAMES.iter().any(|n| adopted.contains_key(*n)) { return Vec::new(); }
    let home = home_windows(record);
    let mut shed = Vec::new();
    for name in crate::recipe::WINDOW_NAMES {
        if home.contains_key(name) && adopted.remove(name).is_some() { shed.push(name.to_owned()); }
    }
    shed
}

pub fn role(record: &Map<String, Value>) -> Option<&'static str> {
    record.get("role").and_then(Value::as_str).filter(|r| r.trim().eq_ignore_ascii_case("lead")).map(|_| "lead")
}

pub fn families(record: &Map<String, Value>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let adopted = record.get("launch_env").and_then(|e| e.get(crate::recipe::FAMILY_ENV)).and_then(Value::as_str);
    let old = text(record.get("directory")).and_then(|dir| crate::wake::read::read_regular(&Path::new(dir).join("spawn.json")).ok().flatten())
        .and_then(|bytes| fleetd_infra::json::decode::<Value>(&bytes).ok())
        .and_then(|doc| doc.get("family").and_then(Value::as_str).map(str::to_owned));
    for name in [adopted.map(str::to_owned), text(record.get("family")).map(str::to_owned), old].into_iter().flatten() {
        if !name.is_empty() && !out.contains(&name) { out.push(name); }
    }
    out
}

pub fn family_model(record: &Map<String, Value>, settings: &Map<String, Value>) -> Option<String> { family_model_in(record, &words(settings, OAUTH_KEY)) }

/// The OAuth proxy families' words [`family_model`] reads.
pub const OAUTH_KEY: &str = "proxy.config_oauth";

/// [`family_model`] over the `proxy.config_oauth` words already read.
pub fn family_model_in(record: &Map<String, Value>, oauth: &[String]) -> Option<String> {
    if record.get("harness").and_then(Value::as_str) != Some(crate::recipe::CLAUDE_PROXY) { return None; }
    let names = families(record);
    oauth.iter().find_map(|word| {
        let parts: Vec<&str> = word.split(':').collect();
        ((parts.len() == 3 || parts.len() == 4) && parts[..3].iter().all(|p| !p.is_empty()) && names.iter().any(|n| n == parts[0])).then(|| parts[2].to_owned())
    })
}

pub fn tier_pins(settings: &Map<String, Value>) -> BTreeMap<String, String> {
    words(settings, "seat.model_tier_models").iter().filter_map(|w| w.split_once('=')).filter_map(|(tier, id)| {
        let tier = tier.trim().to_ascii_uppercase();
        let id = id.trim();
        let reads = matches!(tier.as_str(), "OPUS" | "SONNET" | "HAIKU" | "FABLE") && !id.is_empty() && !id.contains(|c: char| c.is_whitespace() || c.is_control());
        reads.then(|| (format!("ANTHROPIC_DEFAULT_{tier}_MODEL"), id.to_owned()))
    }).collect()
}

fn expand(path: &str) -> String {
    match path.strip_prefix("~/") {
        Some(rest) => std::env::var("HOME").map_or_else(|_| path.to_owned(), |h| format!("{}/{rest}", h.trim_end_matches('/'))),
        None if path == "~" => std::env::var("HOME").unwrap_or_else(|_| path.to_owned()),
        None => path.to_owned(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginDirs {
    /// Set the list: in the env when the launching shell is known, else ahead of the pane shell's own list.
    Set(String),
    /// Unset it: the known shell's list held only folders this tree decides, and this seat loads none.
    Unset,
    /// Leave the pane shell's list as it is: the shell is unknown and this seat loads nothing.
    Leave,
}

pub fn carry_folder(global: &std::path::Path, settings: &Map<String, Value>) -> String {
    carry_folder_with_release(global, settings, crate::identity::running_release_root().as_deref())
}

/// [`carry_folder`] with the running release root handed in explicitly so callers and tests can
/// resolve a stranger install without mutating process-wide `FLEET_RELEASE_ROOT`.
pub fn carry_folder_with_release(
    global: &std::path::Path,
    settings: &Map<String, Value>,
    release: Option<&Path>,
) -> String {
    out_of_seal(global, carry_source_with_release(global, settings, release))
}

/// The folder [`carry_folder`] would load before [`out_of_seal`] moves it off a sealed release: what a start
/// materializes (crate::duty::plugin_copy::ensure) so the copy exists before the harness is pointed at it.
pub fn carry_source(global: &std::path::Path, settings: &Map<String, Value>) -> String {
    carry_source_with_release(global, settings, crate::identity::running_release_root().as_deref())
}

/// Whether `carry.plugin_dir` is `none`: a person who compacts another way has no seat load the plugin.
pub fn carry_off(settings: &Map<String, Value>) -> bool { text(settings.get(CARRY_PLUGIN_KEY)).is_some_and(|word| word.trim() == "none") }

/// `list` without a carry plugin a shell or a record still names, while [`carry_off`].
pub fn without_carry(settings: &Map<String, Value>, list: &str) -> String {
    let off = carry_off(settings);
    list.split(':').filter(|dir| !(off && is_plugin(dir, "fleet-carry"))).collect::<Vec<_>>().join(":")
}

fn carry_source_with_release(global: &std::path::Path, settings: &Map<String, Value>, release: Option<&Path>) -> String {
    if carry_off(settings) { return String::new(); }
    let named = plugin_folder(settings, CARRY_PLUGIN_KEY);
    if named.is_empty() { shipped_plugin(global, settings, release, "fleet-carry") } else { named }
}

/// The folder of the plugin `name` a release ships: the running release's estate, else the settings' (see
/// [`carry_folder`]); empty when neither holds it.
fn shipped_plugin(global: &Path, settings: &Map<String, Value>, release: Option<&Path>, name: &str) -> String {
    if let Some(installed) = running_release_plugin_at(release, name) { return installed; }
    let raw = text(settings.get(ESTATE_ROOT_KEY))
        .or_else(|| text(settings.get(ESTATE_ROOT_LEGACY_KEY)))
        .unwrap_or(DEFAULT_ESTATE_ROOT);
    let root = raw.replace("{global}", &global.to_string_lossy());
    let root = expand(&root);
    let root = if root.starts_with('/') { root } else { format!("{}/{}", global.to_string_lossy(), root) };
    let shipped = format!("{}/live/plugins/{name}", root.trim_end_matches('/'));
    if std::path::Path::new(&shipped).join(".claude-plugin/plugin.json").is_file() { shipped } else { String::new() }
}

/// [`shipped_plugin`]'s running-release leg: `<estate>/live/plugins/<name>`, the
/// estate the release tree's grandparent (`<estate>/releases/<sha>`), `live` naming the serving
/// release in both the hub's and a stranger's install layout — so a release flip's old front still
/// answers for the release now serving. None outside an installed layout, or when the folder holds
/// no `.claude-plugin/plugin.json`.
fn running_release_plugin_at(release: Option<&Path>, name: &str) -> Option<String> {
    let release = release?;
    let estate = release.parent()?.parent()?;
    let candidate = estate.join("live/plugins").join(name);
    candidate.join(".claude-plugin/plugin.json").is_file().then(|| candidate.to_string_lossy().into_owned())
}

fn plugin_folder(settings: &Map<String, Value>, key: &str) -> String {
    text(settings.get(key)).map(expand).unwrap_or_default()
}

/// The digest record a sealed release tree keeps at its root (fleetd-release door.rs
/// `DoorSettings::DEFAULT_MANIFEST_FILENAME`): a folder with one above it lives inside a sealed artifact.
pub const RELEASE_MANIFEST: &str = "artifact-manifest.json";
/// Where a start keeps the writable copies of the plugins sealed releases ship: under the fleet state dir
/// (crate::identity::state_dir_of), one tree per release sha mirroring the release's own layout.
pub const PLUGIN_COPY_DIR: &str = "release-plugins";

/// A plugin folder that lives inside a sealed release: the release root, the folder's path under it, and the sha its
/// manifest names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SealedPlugin { pub release: PathBuf, pub rel: String, pub sha: String }

/// Whether `folder` lives inside a sealed release: None when it does not resolve or no ancestor holds a
/// [`RELEASE_MANIFEST`]; Some(Err) when one does but names no hex release sha to key a copy by. Claude Code writes
/// `.claude-plugin/types/` into every plugin folder it loads, so such a folder is never handed to the harness: the
/// door's tamper check refuses any file the manifest does not list, and the release's own rollback then fails.
pub fn sealed_plugin(folder: &str) -> Option<Result<SealedPlugin, String>> {
    if folder.is_empty() { return None; }
    let real = std::fs::canonicalize(folder).ok()?;
    let release = real.ancestors().skip(1).find(|a| a.join(RELEASE_MANIFEST).is_file())?.to_path_buf();
    let rel = real.strip_prefix(&release).ok()?.to_string_lossy().into_owned();
    let sha = release_manifest(&release).and_then(|doc| {
        ["sha", "commit"].iter().find_map(|k| doc.get(*k).and_then(Value::as_str).filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_hexdigit())).map(str::to_owned))
            .ok_or_else(|| format!("{} names no hex release sha", release.join(RELEASE_MANIFEST).display()))
    });
    Some(sha.map(|sha| SealedPlugin { release, rel, sha }))
}

/// A release's [`RELEASE_MANIFEST`] as a JSON object.
pub fn release_manifest(release: &Path) -> Result<Map<String, Value>, String> {
    let path = release.join(RELEASE_MANIFEST);
    let bytes = fleetd_infra::fs::read_regular(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    serde_json::from_slice::<Map<String, Value>>(&bytes).map_err(|e| format!("{}: {e}", path.display()))
}

/// The writable copy of a sealed plugin: `<global>/.state/release-plugins/<sha>/<path under the release>`.
pub fn plugin_copy_dir(global: &Path, sealed: &SealedPlugin) -> PathBuf {
    crate::identity::state_dir_of(global).join(PLUGIN_COPY_DIR).join(&sealed.sha).join(&sealed.rel)
}

/// The folder a launch hands the harness for `folder`: itself when it lives outside every sealed release, else its
/// writable copy ([`plugin_copy_dir`]), else empty (a sealed tree with no sha to key a copy by loads nothing rather
/// than the sealed folder). Pure: the copy is made by crate::duty::plugin_copy::ensure before a start reads this.
pub fn out_of_seal(global: &Path, folder: String) -> String {
    match sealed_plugin(&folder) {
        None => folder,
        Some(Ok(sealed)) => plugin_copy_dir(global, &sealed).to_string_lossy().into_owned(),
        Some(Err(_)) => String::new(),
    }
}

/// The plugin folders this tree decides, each for the seats that load it: cv's compaction plugin for a seat
/// \`precompute.cv_seats\` names (the folder \`precompute.cv_plugin\`), and the fleet-carry plugin (\`carry.plugin_dir\`) for a
/// power-compaction seat (\`carries\`); a folder loads only when it holds \`.claude-plugin/plugin.json\`. \`inherited\` is the
/// launching shell's list when this tree reads that shell (an in-place \`fleet launch\`), else None: a pane's line only ever
/// ADDS its folders and never unsets a list it cannot see. Every other folder the shell handed down is kept (Orca's agent
/// view rides this variable).
/// `loads` is what this seat loads of them (crate::duty::plugin_copy::loads, or [`loadable`] of [`decided_sources`] for a
/// read that makes no copy).
pub fn plugin_dirs(global: &std::path::Path, settings: &Map<String, Value>, loads: &[String], inherited: Option<&str>) -> PluginDirs {
    let cv = out_of_seal(global, plugin_folder(settings, "precompute.cv_plugin"));
    let carry = carry_folder(global, settings);
    let ours: Vec<&str> = [cv.as_str(), carry.as_str()].into_iter().filter(|f| !f.is_empty()).collect();
    let Some(inherited) = inherited else { return if loads.is_empty() { PluginDirs::Leave } else { PluginDirs::Set(loads.join(":")) }; };
    let inherited = without_carry(settings, inherited);
    let mut dirs: Vec<&str> = inherited.split(':').filter(|d| !d.is_empty() && !ours.contains(d) && !is_plugin(d, STATUS_PLUGIN) && sealed_plugin(d).is_none()).collect();
    dirs.extend(loads.iter().map(String::as_str));
    if dirs.is_empty() { PluginDirs::Unset } else { PluginDirs::Set(dirs.join(":")) }
}

/// The folders of `folders` a launch can load: named, and holding `.claude-plugin/plugin.json`. The start passes the
/// folders crate::duty::plugin_copy::ensure made writable, so the list it computes and the one it merges with a saved
/// list are the same list, and a sealed folder whose copy was refused is in neither.
pub fn loadable(folders: impl IntoIterator<Item = String>) -> Vec<String> {
    folders.into_iter().filter(|folder| !folder.is_empty() && Path::new(folder).join(".claude-plugin/plugin.json").is_file()).collect()
}

/// The folders this seat loads as the settings and the release name them, before [`out_of_seal`] moves a sealed one to
/// its copy: what a start materializes (crate::duty::plugin_copy::loads) into the list [`plugin_dirs`] and
/// [`merge_saved_plugin_dirs`] take. `status` is the plugin the pane host answered for this seat
/// ([`crate::host::PaneHost::status_plugin`]).
pub fn decided_sources(seat: &str, global: &std::path::Path, settings: &Map<String, Value>, carries: bool, status: Option<&str>) -> Vec<String> {
    let cv = plugin_folder(settings, "precompute.cv_plugin");
    let carry = carry_source(global, settings);
    let named = !cv.is_empty() && words(settings, "precompute.cv_seats").iter().any(|s| s == seat);
    let status = status.map(|name| shipped_plugin(global, settings, crate::identity::running_release_root().as_deref(), name)).unwrap_or_default();
    [(cv, named), (carry, carries), (status, true)].into_iter().filter(|(folder, wanted)| *wanted && !folder.is_empty()).map(|(folder, _)| folder).collect()
}

/// Whether `folder` is a copy of the plugin `name`, whichever release or estate it stands in.
fn is_plugin(folder: &str, name: &str) -> bool { Path::new(folder).file_name().is_some_and(|f| f == name) }

/// Whether this seat's start asks its pane host for a status plugin: [`ORCA_STATUS_KEY`] names it, and Orca's own hooks
/// neither stand in its config home nor ride one of `lists` (the plugin lists this start knows). Orca puts them into the
/// homes it manages, and a home that has them gets nothing twice; one whose settings do not read may have them, an Err.
/// With [`ORCA_HOOKS_REMOVED_KEY`] on they are being taken out, so the home is not asked. The plugin posts to the console at
/// its shipped address (plugins/fleet-orca-status), so a console that is off or moved gets no plugin.
pub fn wants_status_plugin(seat: &str, record: &Map<String, Value>, settings: &Map<String, Value>, lists: &[Option<&str>]) -> Result<bool, String> {
    if !words(settings, ORCA_STATUS_KEY).iter().any(|s| s == seat || s == "*") { return Ok(false); }
    if lists.iter().flatten().any(|list| list.split(':').any(|d| is_plugin(d, "orca-status-hooks"))) { return Ok(false); }
    let moved = ["console.enabled", "console.port", "web.bind"].iter().any(|key| settings.get(*key).is_some_and(|v| Some(v) != crate::duty::shipped_defaults().get(*key)));
    if moved { return Ok(false); }
    if settings.get(ORCA_HOOKS_REMOVED_KEY).and_then(Value::as_bool) == Some(true) { return Ok(true); }
    let Some(home) = text(record.get("config_home")) else { return Ok(false) };
    let held = Path::new(home).join("settings.json");
    let unread = |e: std::io::Error| format!("{} did not read ({e}), so it may hold Orca's hooks: no status plugin is loaded", held.display());
    if !held.try_exists().map_err(unread)? { return Ok(true); }
    let bytes = held.canonicalize().and_then(|file| fleetd_infra::fs::read_regular(&file)).map_err(unread)?;
    Ok(!String::from_utf8_lossy(&bytes).contains(".orca/agent-hooks"))
}

/// A \`CLAUDE_CODE_PLUGIN_DIRS\` the seat record saved rides over the list the start computed (it is not a refused name,
/// recipe::SEAT_ENV_REFUSED), so a stale saved list used to REPLACE the folders this start decided: the seat carried
/// \`FLEET_CARRY_DIR\` and the function hooks while no plugin folder loaded. Keep both lists — \`ours\` first, then the saved
/// folders \`ours\` does not already name, each listed once. A saved folder inside a sealed release ([`sealed_plugin`]:
/// a list saved before launches loaded the copy) is dropped, never handed to the harness to write into, and so is a saved
/// copy of the status plugin: only this start's own answer loads it, so taking a seat off its setting is enough.
pub fn merge_saved_plugin_dirs(ours: &[String], saved: &str) -> String {
    let mut dirs: Vec<&str> = ours.iter().map(String::as_str).collect();
    for folder in saved.split(':') {
        if !folder.is_empty() && !dirs.contains(&folder) && !is_plugin(folder, STATUS_PLUGIN) && sealed_plugin(folder).is_none() { dirs.push(folder); }
    }
    dirs.join(":")
}

pub fn carry_selected(selection: &PluginDirs, global: &std::path::Path, settings: &Map<String, Value>) -> bool {
    let PluginDirs::Set(dirs) = selection else { return false; };
    carry_in_dirs(dirs, global, settings)
}

/// Exact membership in a colon-separated plugin list, not a path prefix. The carry folder resolves through
/// [`carry_folder`] (named setting, else the shipped fallback), so a seat loading the shipped plugin counts.
pub fn carry_in_dirs(dirs: &str, global: &std::path::Path, settings: &Map<String, Value>) -> bool {
    let carry = carry_folder(global, settings);
    !carry.is_empty() && dirs.split(':').any(|dir| dir == carry)
}

/// A seat name as a slice component (seatlsp.py \`_seat_word\`).
fn seat_word(seat: &str) -> String { seat.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' { c } else { '_' }).collect() }

#[path = "slicelimits.rs"]
mod slicelimits;

fn live_ceiling_mb(seat: &str, proc_root: &Path, cgroup_root: &Path) -> (Option<u64>, String) {
    let own = proc_root.join("self/cgroup");
    let raw = match slicelimits::resource_text(&own, slicelimits::FACT_MAX_BYTES) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (None, format!("no {} (this process's cgroup path)", own.display())),
        Err(e) => return (None, format!("this process's cgroup path {} would not read ({e})", own.display())),
    };
    let lines: Vec<&str> = raw.lines().filter_map(|l| l.strip_prefix("0::")).collect();
    let unified = match lines.as_slice() { [path] if path.starts_with('/') => *path, _ => return (None, "no unique absolute unified cgroup path".into()) };
    let parts: Vec<&str> = unified.split('/').filter(|p| !p.is_empty()).collect();
    // Check the raw words before Path::join can normalise away a dot component.
    if parts.iter().any(|p| matches!(*p, "." | "..")) {
        return (None, "unified cgroup path contains a dot or dotdot component".into());
    }
    let keep: Vec<&str> = if let Some(at) = parts.iter().position(|p| *p == "agents.slice") { parts[..=at].to_vec() } else {
        let Some(at) = parts.iter().position(|p| p.strip_prefix("user@").and_then(|r| r.strip_suffix(".service")).is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))) else {
            return (None, "no agents.slice on this process's cgroup path".into());
        };
        parts[..=at].iter().copied().chain(std::iter::once("agents.slice")).collect()
    };
    let path = keep.iter().fold(cgroup_root.to_path_buf(), |p, part| p.join(part)).join(format!("agents-{}.slice", seat_word(seat))).join("memory.max");
    match slicelimits::resource_text(&path, 4096).map(|s| s.trim().to_owned()) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (None, format!("no {}", path.display())),
        Err(e) => (None, format!("{} would not read ({e})", path.display())),
        Ok(v) if v == "max" => (None, format!("{} is max (the seat has no ceiling to refuse against)", path.display())),
        Ok(v) if !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()) => match v.parse::<u64>() {
            Ok(n) => (Some(n / (1024 * 1024)), format!("live {}", path.display())),
            Err(_) => (None, format!("{} would not read as representable bytes", path.display())),
        },
        Ok(_) => (None, format!("{} would not read", path.display())),
    }
}

fn ceiling_mb(seat: &str, proc_root: &Path, cgroup_root: &Path, sys_root: &Path) -> Result<(Option<u64>, String), String> {
    let (live, why) = live_ceiling_mb(seat, proc_root, cgroup_root);
    if live.is_some() { return Ok((live, why)); }
    match slicelimits::memory_line(sys_root, proc_root) {
        Ok((high, source)) => {
            let mb = (high / 4 / (1024 * 1024)).max(4096); // recorded-literal: seatlsp.py CEILING_SHARE=0.25, CEILING_FLOOR_MB=4096.
            Ok((Some(mb), format!("derived: a quarter of agents.slice's MemoryHigh {high} bytes, never under 4096M ({source}; {why})")))
        }
        Err(slicelimits::LineError::Unknown(dwhy)) => Ok((None, format!("the seat's ceiling is UNKNOWN ({why}; {dwhy}), so the cap is applied unjudged"))),
        Err(slicelimits::LineError::Refused(dwhy)) => Err(format!("seat {seat}: {dwhy}")),
    }
}

/// Use the same keyed synthetic host as workspace placement; never combine fixture proc with host sysfs.
pub(super) fn sys_root(_proc_root: &Path) -> PathBuf {
    #[cfg(test)]
    if caller_placement_entry_proof::host_override(_proc_root).is_some() {
        return _proc_root.with_file_name("sys");
    }
    PathBuf::from("/sys")
}

pub fn lsp_env(seat: &str, global_dir: &Path, cap: Option<(Value, String)>, proc_root: &Path, sys_root: &Path) -> Result<BTreeMap<String, String>, String> {
    let Some((value, source)) = cap else { return Ok(BTreeMap::new()) };
    let mb = value.as_u64().filter(|n| *n > 0 && !value.is_boolean())
        .ok_or_else(|| format!("seat {seat}: {LSP_KEY}={value} ({source}) is not a positive whole number of MiB"))?;
    if let (Some(ceiling), why) = ceiling_mb(seat, proc_root, &sys_root.join("fs/cgroup"), sys_root)? {
        if mb > ceiling {
            return Err(format!("seat {seat}: {LSP_KEY}={mb}M is above {seat}'s own ceiling {ceiling}M ({why}; cap from {source}): a cap the seat's line already binds would bind nothing, so it is refused rather than clamped"));
        }
    }
    Ok(BTreeMap::from([(LSP_ENV.to_owned(), mb.to_string()), (LSP_LEDGER_ENV.to_owned(), global_dir.join(".state").join(LSP_LEDGER).to_string_lossy().into_owned())]))
}


const WORKSPACE_TMPDIR_TEMPLATE: &str = "{workspace}/{uid}/scratch/fab/small/tmpdir";
const DESTINATIONS: [(&str, Option<&str>, &str, &[&str]); 5] = [
    ("npm_cache", None, "{workspace}/{uid}/cache/npm", &["npm_config_cache"]),
    ("pnpm_store", None, "{workspace}/{uid}/cache/pnpm", &["npm_config_store_dir", "pnpm_config_store_dir"]),
    ("fab_cache", None, "{workspace}/{uid}/cache/fab", &["FAB_CACHE_DIR", "MELD_CACHE_DIR"]),
    ("fab_scratch", Some("launch.workspace_fab_scratch"), "{workspace}/{uid}/scratch/fab", &["FAB_SCRATCH_DIR", "MELD_SCRATCH_DIR"]),
    ("tmpdir", None, WORKSPACE_TMPDIR_TEMPLATE, &["TMPDIR"]),
];
/// Setting-backed selection within the non-secret inputs the in-place workspace factory actually consumes.
pub const CALLER_ENV_KEY: &str = "launch.caller_env";
const FACTORY_INPUTS: &[&str] = &[
    "FLEET_WORK_TMP", "CLAUDE_CODE_TMPDIR", "FAB_WORK_ROOT", "MELD_WORK_ROOT",
    "FAB_WORK_MOUNT_UUID", "MELD_WORK_MOUNT_UUID", "FAB_WORK_ALIAS_ROOTS", "MELD_WORK_ALIAS_ROOTS",
    "FAB_SCRATCH_TMPDIR", "MELD_SCRATCH_TMPDIR", "FAB_SCRATCH_ARCHIVE", "MELD_SCRATCH_ARCHIVE",
];

// Single owner of placement's existing case/alias rules, also used at caller admission. In particular npm's prefix is
// case-insensitive and its suffix accepts hyphens; PNPM accepts only the existing lower literal or all-uppercase spelling.
fn destination_matches(aliases: &[&str], name: &str) -> bool {
    let low = name.to_lowercase();
    aliases.contains(&name) || (low.starts_with("npm_config_") && aliases.contains(&low.replace('-', "_").as_str()))
        || (name.starts_with("PNPM_CONFIG_") && name == name.to_uppercase() && aliases.contains(&low.as_str()))
}

fn factory_input(name: &str) -> Option<&'static str> {
    FACTORY_INPUTS.iter().copied().find(|canonical| *canonical == name)
        .or_else(|| DESTINATIONS.iter().flat_map(|(_, _, _, aliases)| aliases.iter().copied())
            .find(|canonical| destination_matches(&[canonical], name)))
}

pub fn reads_launch_caller_env(request: &Map<String, Value>) -> bool {
    let words = fleetd_infra::duty::words(request).unwrap_or_default();
    words.first().map(String::as_str) == Some("launch")
        || (words.first().map(String::as_str) == Some("seat") && words.get(1).map(String::as_str) == Some("launch"))
}

pub fn launch_caller_env(settings: &Map<String, Value>) -> fleetd_infra::duty::CallerEnv {
    // Unknown names (including secrets and FAB_* wildcards) are never admitted, even if a setting names them.
    let selected = words(settings, CALLER_ENV_KEY).iter().filter_map(|name| factory_input(name).map(str::to_owned)).collect();
    fleetd_infra::duty::CallerEnv::selected(&[PLUGIN_DIRS_ENV], selected,
        |canonical, actual| destination_matches(&[canonical], actual))
}

const TMP_NAMES: [&str; 2] = ["TMPDIR", "CLAUDE_CODE_TMPDIR"];
const OFF_WORDS: [&str; 3] = ["0", "off", "no"];
const ON_WORDS: [&str; 3] = ["1", "on", "yes"];

/// The host a placement measures: the mount table, udev's by-uuid folder and the launching user (seams for a test).
pub struct Host<'a> { pub mountinfo: &'a Path, pub by_uuid: &'a Path, pub uid: u32 }

/// The settings a placement reads: fleet's (\`launch.*\`, \`ram.work_tmp\`) and fab's (\`storage.*\`).
pub struct Reads<'a> { pub fleet: &'a Map<String, Value>, pub fab: &'a dyn Fn(&str) -> Option<Value> }

fn fleet_text(r: &Reads<'_>, key: &str) -> Option<String> {
    r.fleet.get(key).and_then(|v| match v { Value::String(s) => Some(s.clone()), Value::Null => None, other => Some(other.to_string()) })
}

/// Lexical normalisation (\`os.path.normpath\` for an absolute path).
fn normpath(path: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    for c in Path::new(path).components() {
        match c { Component::Normal(s) => out.push(s.to_str().unwrap_or("")), Component::ParentDir => { out.pop(); } _ => {} }
    }
    format!("/{}", out.join("/"))
}

/// \`os.path.realpath\`: the resolved path when it resolves, else the lexical one.
fn realpath(path: &str) -> String {
    std::fs::canonicalize(path).map_or_else(|_| normpath(path), |p| p.to_string_lossy().into_owned())
}

/// \`environ[FAB_<name>]\` else \`environ[MELD_<name>]\` (a present key wins even empty), storage_roots.py \`_env\`.
fn env2<'a>(env: &'a BTreeMap<String, String>, name: &str) -> Option<&'a str> {
    env.get(&format!("FAB_{name}")).or_else(|| env.get(&format!("MELD_{name}"))).map(String::as_str)
}

fn makedev(major: u64, minor: u64) -> u64 {
    ((major & 0xffff_f000) << 32) | ((major & 0xfff) << 8) | ((minor & 0xffff_ff00) << 12) | (minor & 0xff)
}

/// [(st_dev, mountpoint, source)] from mountinfo (storage_roots.py \`_mounts\`).
fn mounts(text: &str) -> Vec<(u64, String, String)> {
    text.lines().filter_map(|line| {
        let (pre, post) = line.split_once(" - ")?;
        let fields: Vec<&str> = pre.split_whitespace().collect();
        if fields.len() < 5 { return None; }
        let (major, minor) = fields[2].split_once(':')?;
        let dev = makedev(major.parse().ok()?, minor.parse().ok()?);
        let source = post.split_whitespace().nth(1)?;
        let point = fields[4].replace("\\040", " ").replace("\\011", "\t").replace("\\012", "\n").replace("\\134", "\\");
        Some((dev, point, source.to_owned()))
    }).collect()
}

/// The declared filesystem UUID of the mount covering \`real\` (its stat \`dev\`), or None when unmeasured
/// (storage_roots.py \`_fs_uuid\`, \`_mount_of\`, \`_source_uuid\`).
fn fs_uuid(real: &str, dev: u64, host: &Host<'_>) -> Option<String> {
    let table = match fleetd_infra::fs::read_no_follow(host.mountinfo, 4 << 20, false) {
        Ok((bytes, _)) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(_) => return None,
    };
    let mut best: Option<(u64, String, String)> = None;
    for (d, point, source) in mounts(&table) {
        if point != "/" && !(real == point || real.starts_with(&format!("{}/", point.trim_end_matches('/')))) { continue; }
        if best.as_ref().is_none_or(|b| point.len() >= b.1.len()) { best = Some((d, point, source)); }
    }
    let (d, _, source) = best?;
    if d != dev || !source.starts_with('/') { return None; }
    let target = realpath(&source);
    std::fs::read_dir(host.by_uuid).ok()?.flatten().find(|e| realpath(&e.path().to_string_lossy()) == target).map(|e| e.file_name().to_string_lossy().into_owned())
}

/// The declared alias roots, lexical spellings kept (storage_roots.py \`compatible_roots\`).
fn compatible_roots(env: &BTreeMap<String, String>, r: &Reads<'_>) -> Result<Vec<String>, String> {
    let mut declared: Vec<String> = env2(env, "WORK_ALIAS_ROOTS").map(|raw| raw.split(':').filter(|p| !p.is_empty()).map(str::to_owned).collect()).unwrap_or_default();
    if let Some(Value::Array(a)) = (r.fab)("storage.work_alias_roots") { declared.extend(a.iter().filter_map(Value::as_str).map(str::to_owned)); }
    let (mut out, mut seen_ino, mut seen_path) = (Vec::new(), Vec::new(), Vec::new());
    for path in declared {
        let expanded = expand(&path);
        if expanded.is_empty() || !expanded.starts_with('/') { return Err(format!("work alias root is not an absolute path: {path:?}")); }
        let real = realpath(&expanded);
        if real == "/" { return Err("work alias root must not be the filesystem root".into()); }
        if let Ok(m) = std::fs::metadata(&real) {
            if seen_ino.contains(&(m.dev(), m.ino())) { continue; }
            seen_ino.push((m.dev(), m.ino()));
        }
        if seen_path.contains(&real) { continue; }
        seen_path.push(real);
        out.push(expanded);
    }
    Ok(out)
}

/// The bound workspace \`path\`, or why not (storage_roots.py \`validate\`): absolute, not the root, on the declared work
/// filesystem (\`storage.work_mount_uuid\`, never learned from the disk it finds), inside the work root or a declared alias.
fn validate(path: &str, env: &BTreeMap<String, String>, r: &Reads<'_>, host: &Host<'_>) -> Result<String, String> {
    let path = expand(path);
    if path.is_empty() || !path.starts_with('/') { return Err(format!("work path is not an absolute path: {path:?}")); }
    let real = realpath(&path);
    if real == "/" { return Err("work path must not be the filesystem root".into()); }
    let root = expand(&env2(env, "WORK_ROOT").map(str::to_owned).or_else(|| (r.fab)("storage.work_root").and_then(|v| v.as_str().map(str::to_owned))).unwrap_or_default());
    if root.is_empty() || !root.starts_with('/') { return Err(format!("work root is not an absolute path: {root:?}")); }
    if realpath(&root) == "/" { return Err("work root must not be the filesystem root".into()); }
    let expected = env2(env, "WORK_MOUNT_UUID").map(str::to_owned).or_else(|| (r.fab)("storage.work_mount_uuid").and_then(|v| v.as_str().map(str::to_owned))).unwrap_or_default();
    if expected.is_empty() { return Err("work mount identity unconfigured: storage.work_mount_uuid is empty".into()); }
    let meta = std::fs::metadata(&real).map_err(|_| format!("work path is missing or unreadable: {path}"))?;
    let actual = fs_uuid(&real, meta.dev(), host).ok_or_else(|| format!("work path's filesystem identity is unmeasured: {path}"))?;
    if actual != expected { return Err(format!("work path is not on the declared filesystem: {path}")); }
    let allowed: Vec<String> = std::iter::once(root).chain(compatible_roots(env, r)?).map(|a| realpath(&expand(&a))).collect();
    if !allowed.iter().any(|base| real == *base || real.starts_with(&format!("{}/", base.trim_end_matches('/')))) {
        return Err(format!("work path is outside the declared roots: {path}"));
    }
    Ok(path)
}

/// workspace.py \`_directory\`: the storage owner binds the path, then it must be an existing writable directory; a root
/// must not redirect, and any other target must be the launching user's and inside a declared root.
fn directory(path: &str, roots: Option<&[String]>, env: &BTreeMap<String, String>, r: &Reads<'_>, host: &Host<'_>) -> Result<String, String> {
    let checked = validate(path, env, r, host)?;
    if !checked.starts_with('/') || realpath(&checked) != realpath(path) { return Err("workspace owner returned no bound absolute path".into()); }
    if path.is_empty() || !path.starts_with('/') { return Err(format!("workspace target must be an absolute directory: {path:?}")); }
    let real = realpath(path);
    let meta = std::fs::metadata(&real).ok().filter(std::fs::Metadata::is_dir).ok_or_else(|| format!("workspace target is missing or not a directory: {path}"))?;
    let writable = if meta.uid() == host.uid { meta.mode() & 0o300 == 0o300 } else { meta.mode() & 0o003 == 0o003 || meta.mode() & 0o030 == 0o030 };
    if meta.mode() & 0o222 == 0 || !writable { return Err(format!("workspace target is not writable/searchable: {path}")); }
    let Some(roots) = roots else {
        if real == "/" || real != normpath(path) { return Err(format!("workspace root must be non-root and must not redirect: {path}")); }
        return Ok(real);
    };
    if meta.uid() != host.uid { return Err(format!("workspace target is not owned by the launching user: {path}")); }
    if !roots.iter().any(|root| real == *root || real.starts_with(&format!("{}/", root.trim_end_matches('/')))) {
        return Err(format!("workspace target is outside the declared mounts: {path}"));
    }
    Ok(real)
}

fn template(t: &str, root: &str, uid: u32) -> String { t.replace("{workspace}", root).replace("{uid}", &uid.to_string()) }

fn writable_dir(path: &str, uid: u32) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_dir() && if m.uid() == uid { m.mode() & 0o300 == 0o300 } else { m.mode() & 0o003 == 0o003 || m.mode() & 0o030 == 0o030 })
}

fn work_tmp(base: &BTreeMap<String, String>, r: &Reads<'_>, uid: u32) -> BTreeMap<String, String> {
    let set = |k: &str| base.get(k).is_some_and(|v| !v.is_empty());
    if TMP_NAMES.iter().all(|k| set(k)) { return BTreeMap::new(); }
    let where_ = if let Some(w) = base.get("FLEET_WORK_TMP").filter(|v| !v.is_empty()) { w.clone() }
        else if r.fleet.get("launch.workspace_enabled") == Some(&Value::Bool(true)) {
            template(WORKSPACE_TMPDIR_TEMPLATE, &fleet_text(r, "launch.workspace_root").unwrap_or_default(), uid)
        } else { fleet_text(r, "ram.work_tmp").unwrap_or_default() };
    if where_.is_empty() || !writable_dir(&where_, uid) { return BTreeMap::new(); }
    TMP_NAMES.iter().copied().filter(|k| !set(k)).map(|k| (k.to_owned(), where_.clone())).collect()
}

/// {name: value} the workspace adds over \`base\` when \`launch.workspace_enabled\`, {} when off, Err when a selected path will
/// not validate (workspace.py \`placement\`): explicit values in \`base\` win their own names, every supplied path is checked
/// even a shadowed alias, and no directory is created.
fn placement(base: &BTreeMap<String, String>, r: &Reads<'_>, host: &Host<'_>) -> Result<BTreeMap<String, String>, String> {
    if r.fleet.get("launch.workspace_enabled") != Some(&Value::Bool(true)) { return Ok(BTreeMap::new()); }
    let uid = host.uid;
    let root = fleet_text(r, "launch.workspace_root").unwrap_or_default();
    if root.is_empty() || !root.starts_with('/') { return Err("workspace root must be an absolute directory".into()); }
    let mut env = base.clone();
    let work_root = base.get("MELD_WORK_ROOT").cloned().unwrap_or_else(|| root.clone());
    env.entry("FAB_WORK_ROOT".into()).or_insert(work_root);
    for key in ["FAB_WORK_ROOT", "MELD_WORK_ROOT"] {
        if base.get(key).is_some_and(|v| realpath(v) != realpath(&root)) { return Err(format!("workspace root conflicts with {key}")); }
    }
    let mut paths: Vec<String> = Vec::new();
    for (name, setting_key, default_tpl, aliases) in DESTINATIONS {
        let keys: Vec<&String> = base.keys().filter(|k| destination_matches(aliases, k)).collect();
        // Conflicting explicit aliases stay byte for byte; Fab's canonical alias wins, else the last one named.
        let pick = aliases.iter().find(|a| keys.iter().any(|k| k.as_str() == **a)).map(|a| base[*a].clone())
            .or_else(|| keys.last().map(|k| base[*k].clone()));
        let mut selected = pick.unwrap_or_else(|| {
            let tpl = setting_key.and_then(|k| fleet_text(r, k)).unwrap_or_else(|| default_tpl.to_owned());
            template(&tpl, &root, uid)
        });
        if name == "tmpdir" && keys.is_empty() {
            let pin = base.get("FAB_SCRATCH_TMPDIR").or_else(|| base.get("MELD_SCRATCH_TMPDIR")).cloned().unwrap_or_default();
            if OFF_WORDS.contains(&pin.to_lowercase().as_str()) && !pin.is_empty() { return Err("workspace launch needs explicit TMPDIR when Fab TMPDIR routing is off".into()); }
            if !pin.is_empty() && !ON_WORDS.contains(&pin.to_lowercase().as_str()) { selected = Path::new(&pin).join("tmpdir").to_string_lossy().into_owned(); }
            else if base.contains_key("FAB_SCRATCH_DIR") || base.contains_key("MELD_SCRATCH_DIR") {
                selected = Path::new(env.get("FAB_SCRATCH_DIR").map_or("", String::as_str)).join("small/tmpdir").to_string_lossy().into_owned();
            }
        }
        paths.extend(keys.iter().map(|k| base[*k].clone()));
        paths.push(selected.clone());
        for key in aliases.iter().copied() {
            if key.starts_with("MELD_") { continue; }
            if key.starts_with("npm_") || key.starts_with("pnpm_") {
                if !keys.iter().any(|k| k.to_lowercase().replace('-', "_") == key) { env.insert(key.to_owned(), selected.clone()); }
                continue;
            }
            env.entry(key.to_owned()).or_insert_with(|| selected.clone());
        }
        if name == "tmpdir" {
            // The claude shim guards its work-tmp export on CLAUDE_CODE_TMPDIR alone (fleet/127 leg-3).
            env.entry("CLAUDE_CODE_TMPDIR".into()).or_insert_with(|| selected.clone());
            if let Some(v) = base.get("CLAUDE_CODE_TMPDIR") { paths.push(v.clone()); }
        }
    }
    for key in ["FAB_SCRATCH_TMPDIR", "MELD_SCRATCH_TMPDIR"] {
        if let Some(pin) = base.get(key).filter(|p| !p.is_empty() && !OFF_WORDS.contains(&p.to_lowercase().as_str()) && !ON_WORDS.contains(&p.to_lowercase().as_str())) {
            paths.push(pin.clone());
            paths.push(Path::new(pin).join("tmpdir").to_string_lossy().into_owned());
        }
    }
    // storage_roots.py \`archive_default\`: an explicit archive wins literally, else storage.work_archive_template, formatted.
    let explicit = env2(&env, "SCRATCH_ARCHIVE").filter(|v| !v.is_empty()).map(str::to_owned);
    let archive = match explicit {
        Some(a) => a,
        None => {
            let t = (r.fab)("storage.work_archive_template").and_then(|v| v.as_str().map(str::to_owned)).filter(|t| !t.is_empty())
                .ok_or("work archive template unconfigured: storage.work_archive_template is empty")?;
            template(&t, &root, uid)
        }
    };
    paths.extend(["FAB_SCRATCH_ARCHIVE", "MELD_SCRATCH_ARCHIVE"].iter().filter_map(|k| env.get(*k).filter(|v| !v.is_empty()).cloned()));
    paths.push(archive.clone());
    env.insert("FAB_SCRATCH_ARCHIVE".into(), archive);
    let aliases = compatible_roots(&env, r)?;
    let mut roots: Vec<String> = Vec::new();
    for p in std::iter::once(root.clone()).chain(aliases) {
        if roots.contains(&p) { continue; }
        let bound = directory(&p, None, &env, r, host)?;
        roots.push(bound);
    }
    let mut seen: Vec<&String> = Vec::new();
    for p in &paths {
        if seen.contains(&p) { continue; }
        seen.push(p);
        directory(p, Some(&roots), &env, r, host)?;
    }
    Ok(env.into_iter().filter(|(k, v)| base.get(k) != Some(v)).collect())
}

pub fn workspace_env(base: &BTreeMap<String, String>, r: &Reads<'_>, host: &Host<'_>) -> Result<BTreeMap<String, String>, String> {
    let mut added = work_tmp(base, r, host.uid);
    let mut over = base.clone();
    over.extend(added.clone());
    added.extend(placement(&over, r, host).map_err(|e| if e.starts_with("workspace") { e } else { format!("workspace launch refused: {e}") })?);
    Ok(added)
}

#[cfg(test)]
#[path = "caller_placement_entry_proof.rs"]
mod caller_placement_entry_proof;

#[cfg(test)]
pub(super) fn fixture_fab_home(fleet_home: &Path) -> Option<PathBuf> {
    caller_placement_entry_proof::fab_home_override(fleet_home)
}

/// The default host: this process's mount table and udev's by-uuid folder.
pub fn real_host(proc_root: &Path) -> (PathBuf, PathBuf) {
    #[cfg(test)]
    if let Some(host) = caller_placement_entry_proof::host_override(proc_root) { return host; }
    (proc_root.join("self/mountinfo"), PathBuf::from("/dev/disk/by-uuid"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_homes_own_word_turns_the_account_question_off() {
        let off = crate::harnesskeys::ACCOUNT_DIALOG_OFF;
        let record = serde_json::json!({"launch_env": {off: "1", "MINE": "y"}}).as_object().unwrap().clone();
        assert!(unset_names(&Map::new(), &record).iter().any(|n| n == off));
        assert_eq!(crate::recipe::adopted_env(&record).into_keys().collect::<Vec<_>>(), ["MINE"]);
        assert!(crate::recipe::SEAT_ENV_REFUSED.contains(&off));
    }

    #[test]
    fn no_start_hands_on_a_sign_in_of_the_launching_shell() {
        let record = serde_json::json!({"launch_env": {"CLAUDE_CODE_OAUTH_TOKEN": "t", "MINE": "y"}}).as_object().unwrap().clone();
        assert!(unset_names(&Map::new(), &record).iter().any(|n| n == "CLAUDE_CODE_OAUTH_TOKEN"));
        assert_eq!(crate::recipe::adopted_env(&record).into_keys().collect::<Vec<_>>(), ["MINE"]);
        for name in STRIPPED { assert!(crate::recipe::SEAT_ENV_REFUSED.contains(&name), "{name}"); }
    }
    use serde_json::json;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("current-startenv-unit-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        // The placement refuses a root that redirects, so the test's own root is spelled resolved.
        std::fs::canonicalize(&d).unwrap()
    }

    /// A placement over a made-up work root on this test's own filesystem: mountinfo names that filesystem's device at
    /// \`/\` from a fake block source, and by-uuid names the source, so the identity proof runs without a host mount.
    #[test]
    fn placement_fills_every_destination_and_refuses_off_the_declared_filesystem() {
        let t = tmp("place");
        let root = t.join("work");
        let uid = fleetd_infra::peer::effective_uid();
        for d in ["cache/npm", "cache/pnpm", "cache/fab", "scratch/fab/small/tmpdir", "scratch-evicted"] { std::fs::create_dir_all(root.join(uid.to_string()).join(d)).unwrap(); }
        let dev = std::fs::metadata(&root).unwrap().dev();
        let (major, minor) = (((dev >> 32) & 0xffff_f000) | ((dev >> 8) & 0xfff), ((dev >> 12) & 0xffff_ff00) | (dev & 0xff));
        let source = t.join("sdz1");
        std::fs::write(&source, "").unwrap();
        let by_uuid = t.join("by-uuid");
        std::fs::create_dir_all(&by_uuid).unwrap();
        std::os::unix::fs::symlink(&source, by_uuid.join("U-1")).unwrap();
        let mountinfo = t.join("mountinfo");
        std::fs::write(&mountinfo, format!("1 0 {major}:{minor} / / rw - ext4 {} rw\n", source.display())).unwrap();
        let root_s = root.to_string_lossy().into_owned();
        let fleet = json!({"launch.workspace_enabled": true, "launch.workspace_root": root_s,
            "launch.workspace_fab_scratch": "{workspace}/{uid}/scratch/fab"});
        let fleet = fleet.as_object().unwrap().clone();
        let fab_ok = |k: &str| match k { "storage.work_mount_uuid" => Some(json!("U-1")), "storage.work_archive_template" => Some(json!("{workspace}/{uid}/scratch-evicted")), _ => None };
        let host = Host { mountinfo: &mountinfo, by_uuid: &by_uuid, uid };
        let added = workspace_env(&BTreeMap::new(), &Reads { fleet: &fleet, fab: &fab_ok }, &host).expect("placement on the declared filesystem");
        let under = |k: &str, leaf: &str| assert_eq!(added.get(k).map(String::as_str), Some(format!("{root_s}/{uid}/{leaf}").as_str()), "{k}: {added:?}");
        under("FAB_CACHE_DIR", "cache/fab");
        under("FAB_SCRATCH_DIR", "scratch/fab");
        under("FAB_SCRATCH_ARCHIVE", "scratch-evicted");
        under("TMPDIR", "scratch/fab/small/tmpdir");
        under("CLAUDE_CODE_TMPDIR", "scratch/fab/small/tmpdir");
        under("npm_config_cache", "cache/npm");
        under("npm_config_store_dir", "cache/pnpm");
        assert_eq!(added.get("FAB_WORK_ROOT"), Some(&root_s));
        // The tooth: another declared identity refuses, never starting beside an unproven disk.
        let fab_other = |k: &str| match k { "storage.work_mount_uuid" => Some(json!("U-2")), other => fab_ok(other) };
        let err = workspace_env(&BTreeMap::new(), &Reads { fleet: &fleet, fab: &fab_other }, &host).unwrap_err();
        assert!(err.contains("not on the declared filesystem"), "{err}");
        // An explicit caller value wins its own name and is still validated.
        let base = BTreeMap::from([("FAB_CACHE_DIR".to_owned(), "/".to_owned())]);
        assert!(workspace_env(&base, &Reads { fleet: &fleet, fab: &fab_ok }, &host).is_err(), "a caller's root-filesystem cache must refuse");
    }

    #[test]
    fn custom_workspace_destination_settings_steer_env_and_refuse_off_mount() {
        let t = tmp("place-custom");
        let root = t.join("work");
        let outside = t.join("outside-cache");
        let uid = fleetd_infra::peer::effective_uid();
        for d in ["cache/npm", "cache/pnpm", "cache/fab", "custom/fab-scratch", "scratch/fab/small/tmpdir", "archive"] {
            std::fs::create_dir_all(root.join(uid.to_string()).join(d)).unwrap();
        }
        std::fs::create_dir_all(&outside).unwrap();
        let dev = std::fs::metadata(&root).unwrap().dev();
        let (major, minor) = (((dev >> 32) & 0xffff_f000) | ((dev >> 8) & 0xfff), ((dev >> 12) & 0xffff_ff00) | (dev & 0xff));
        let source = t.join("sdz2");
        std::fs::write(&source, "").unwrap();
        let by_uuid = t.join("by-uuid");
        std::fs::create_dir_all(&by_uuid).unwrap();
        std::os::unix::fs::symlink(&source, by_uuid.join("U-CUSTOM")).unwrap();
        let mountinfo = t.join("mountinfo");
        std::fs::write(&mountinfo, format!("1 0 {major}:{minor} / / rw - ext4 {} rw\n", source.display())).unwrap();
        let root_s = root.to_string_lossy().into_owned();
        let fleet = json!({
            "launch.workspace_enabled": true,
            "launch.workspace_root": root_s,
            "launch.workspace_fab_scratch": "{workspace}/{uid}/custom/fab-scratch"
        }).as_object().unwrap().clone();
        let fab = |k: &str| match k {
            "storage.work_mount_uuid" => Some(json!("U-CUSTOM")),
            "storage.work_archive_template" => Some(json!("{workspace}/{uid}/archive")),
            _ => None,
        };
        let host = Host { mountinfo: &mountinfo, by_uuid: &by_uuid, uid };
        let added = workspace_env(&BTreeMap::new(), &Reads { fleet: &fleet, fab: &fab }, &host).expect("custom subpaths under workspace root");
        let want = |leaf: &str| format!("{root_s}/{uid}/{leaf}");
        assert_eq!(added.get("npm_config_cache"), Some(&want("cache/npm")));
        assert_eq!(added.get("npm_config_store_dir"), Some(&want("cache/pnpm")));
        assert_eq!(added.get("pnpm_config_store_dir"), Some(&want("cache/pnpm")));
        assert_eq!(added.get("FAB_CACHE_DIR"), Some(&want("cache/fab")));
        assert_eq!(added.get("FAB_SCRATCH_DIR"), Some(&want("custom/fab-scratch")));

        // An override pointing outside the declared workspace root is refused fail-closed.
        let mut escaped = fleet.clone();
        escaped.insert("launch.workspace_fab_scratch".into(), json!(outside.to_string_lossy()));
        let err = workspace_env(&BTreeMap::new(), &Reads { fleet: &escaped, fab: &fab }, &host).unwrap_err();
        assert!(err.contains("outside the declared"), "{err}");
    }

    #[test]
    fn the_carry_folder_resolves_from_the_release_when_the_setting_is_empty() {
        let t = tmp("carryresolve");
        let global = t.join("_global");
        let plugin = global.join("artifacts/fleet/runtime/live/plugins/fleet-carry");
        std::fs::create_dir_all(plugin.join(".claude-plugin")).unwrap();
        std::fs::write(plugin.join(".claude-plugin/plugin.json"), "{}").unwrap();
        let want = plugin.to_string_lossy().into_owned();
        // empty setting: the release's own plugin
        assert_eq!(carry_folder(&global, &Map::new()), want);
        // a named folder wins over the release's
        let named = Map::from_iter([(CARRY_PLUGIN_KEY.to_owned(), json!("/synthetic/named-carry"))]);
        assert_eq!(carry_folder(&global, &named), "/synthetic/named-carry");
        // no plugin on disk: nothing resolves (never a guessed path)
        let bare = tmp("carryresolve-bare").join("_global");
        assert_eq!(carry_folder(&bare, &Map::new()), "");
    }

    #[test]
    fn the_carry_folder_follows_the_running_release_on_a_stranger_install() {
        let t = tmp("carrystranger");
        let estate = t.join("runtime");
        let release = estate.join("releases/0123456789abcdef");
        std::fs::create_dir_all(release.join("bin")).unwrap();
        let plugin = release.join("plugins/fleet-carry");
        std::fs::create_dir_all(plugin.join(".claude-plugin")).unwrap();
        std::fs::write(plugin.join(".claude-plugin/plugin.json"), "{}").unwrap();
        std::os::unix::fs::symlink(&release, estate.join("live")).unwrap();
        let want = estate.join("live/plugins/fleet-carry").to_string_lossy().into_owned();
        assert_eq!(running_release_plugin_at(Some(&release), "fleet-carry").as_deref(), Some(want.as_str()));
        assert_eq!(running_release_plugin_at(None, "fleet-carry"), None, "no running release, no guess");
        // a tree whose estate ships no plugin resolves nothing either way
        let bare = t.join("bare/releases/0123456789abcdef");
        std::fs::create_dir_all(bare.join("bin")).unwrap();
        std::os::unix::fs::symlink(&bare, t.join("bare/live")).unwrap();
        assert_eq!(running_release_plugin_at(Some(&bare), "fleet-carry"), None);
        // no plugin.json under live: nothing resolves through the release either
        std::fs::remove_file(estate.join("live/plugins/fleet-carry/.claude-plugin/plugin.json")).unwrap();
        assert_eq!(running_release_plugin_at(Some(&release), "fleet-carry"), None);
    }

    #[test]
    fn plugin_dirs_adds_only_what_it_decides() {
        let t = tmp("plug");
        let carry = t.join("fleet-carry");
        std::fs::create_dir_all(carry.join(".claude-plugin")).unwrap();
        std::fs::write(carry.join(".claude-plugin/plugin.json"), "{}").unwrap();
        let c = carry.to_string_lossy().into_owned();
        let mut s = Map::new();
        s.insert(CARRY_PLUGIN_KEY.to_owned(), json!(c));
        let loads = |s: &Map<String, Value>, carries| loadable(decided_sources("s", &t, s, carries, None).into_iter().map(|f| out_of_seal(&t, f)));
        assert_eq!(plugin_dirs(&t, &s, &loads(&s, true), None), PluginDirs::Set(c.clone()));
        assert_eq!(plugin_dirs(&t, &s, &loads(&s, false), None), PluginDirs::Leave);
        assert_eq!(plugin_dirs(&t, &s, &loads(&s, false), Some(&format!("/orca/view:{c}"))), PluginDirs::Set("/orca/view".into()));
        assert_eq!(plugin_dirs(&t, &s, &loads(&s, false), Some(&c)), PluginDirs::Unset);
        assert_eq!(plugin_dirs(&t, &s, &loads(&s, true), Some("/orca/view")), PluginDirs::Set(format!("/orca/view:{c}")));
        assert!(carry_selected(&plugin_dirs(&t, &s, &loads(&s, true), None), &t, &s), "planned pane prepend activates carry");
        assert!(carry_selected(&plugin_dirs(&t, &s, &loads(&s, true), Some("/orca/view")), &t, &s));
        assert!(!carry_selected(&plugin_dirs(&t, &s, &loads(&s, false), None), &t, &s));
        assert!(!carry_selected(&plugin_dirs(&t, &s, &loads(&s, false), Some(&c)), &t, &s));
        assert!(!carry_selected(&PluginDirs::Set(format!("{c}-other")), &t, &s), "membership, not a path prefix");
        s.insert(CARRY_PLUGIN_KEY.to_owned(), json!(""));
        assert!(!carry_selected(&plugin_dirs(&t, &s, &loads(&s, true), Some("/orca/view")), &t, &s), "opt-in plus an unmanaged plugin is not carry");
    }

    #[test]
    fn a_saved_list_keeps_the_folders_the_start_decided() {
        let t = tmp("plug-saved");
        let carry = t.join("fleet-carry");
        std::fs::create_dir_all(carry.join(".claude-plugin")).unwrap();
        std::fs::write(carry.join(".claude-plugin/plugin.json"), "{}").unwrap();
        let c = carry.to_string_lossy().into_owned();
        let mut s = Map::new();
        s.insert(CARRY_PLUGIN_KEY.to_owned(), json!(c.clone()));
        let ours = loadable(decided_sources("s", &t, &s, true, None));
        assert_eq!(ours, vec![c.clone()], "the carry folder is what this start decided");
        assert!(loadable(decided_sources("s", &t, &s, false, None)).is_empty(), "a seat that does not carry decides no folder");
        // A saved list that never heard of the carry folder must not drop it, and must not double it either.
        assert_eq!(merge_saved_plugin_dirs(&ours, "/orca/view"), format!("{c}:/orca/view"), "ours leads, the saved list rides behind");
        assert_eq!(merge_saved_plugin_dirs(&ours, &format!("{c}:/orca/view")), format!("{c}:/orca/view"), "listed once, not twice");
        assert_eq!(merge_saved_plugin_dirs(&ours, ""), c, "an empty saved list still delivers the decided folder");
        assert_eq!(merge_saved_plugin_dirs(&[], ""), "", "nothing decided and nothing saved stays empty, so the name is shed");
        assert!(carry_in_dirs(&merge_saved_plugin_dirs(&ours, "/orca/view"), &t, &s), "the delivered list still activates carry");
    }

    #[test]
    fn lsp_cap_refuses_a_non_positive_value_and_names_the_ledger() {
        let g = Path::new("/home/u/.fleet/_global");
        let none = Path::new("/nonexistent-proc");
        assert!(lsp_env("s", g, None, none, none).unwrap().is_empty());
        assert!(lsp_env("s", g, Some((json!(0), "fixture".into())), none, none).unwrap_err().contains("not a positive whole number"));
        let env = lsp_env("s", g, Some((json!(2048), "fixture".into())), none, none).unwrap();
        assert_eq!(env.get(LSP_ENV).map(String::as_str), Some("2048"));
        assert_eq!(env.get(LSP_LEDGER_ENV).map(String::as_str), Some("/home/u/.fleet/_global/.state/seat-lsp.jsonl"));
        let (ceiling, why) = ceiling_mb("s", none, none, none).unwrap();
        assert_eq!(ceiling, None, "missing box facts never invent a ceiling");
        assert!(why.contains("UNKNOWN") && why.contains("applied unjudged") && why.contains("cgroup") && why.contains("devices/system/cpu/online"), "{why}");
    }

    #[test]
    fn lsp_live_reader_names_absence_read_and_decode_failures() {
        let t = tmp("lsp-read");
        let proc = t.join("proc");
        let cgroup = t.join("cgroup");
        std::fs::create_dir_all(proc.join("self")).unwrap();
        // A synthetic numeric user-manager instance exercises the fallback beside it, not a contact address.
        let manager = format!("user@{}.service", 123);
        let slice = cgroup.join(format!("user.slice/{manager}/agents.slice/agents-s.slice"));
        std::fs::create_dir_all(&slice).unwrap();
        std::fs::write(proc.join("self/cgroup"), format!("0::/user.slice/{manager}/app.slice\n")).unwrap();
        let max = slice.join("memory.max");
        let (cap, absent) = live_ceiling_mb("s", &proc, &cgroup);
        assert_eq!(cap, None);
        assert_eq!(absent, format!("no {}", max.display()));
        std::fs::create_dir(&max).unwrap();
        let (cap, unread) = live_ceiling_mb("s", &proc, &cgroup);
        assert_eq!(cap, None);
        assert!(unread.contains("would not read") && unread.contains("not a regular file"), "{unread}");
        std::fs::remove_dir(&max).unwrap();
        std::fs::write(&max, [0xff]).unwrap();
        let (_, decode) = live_ceiling_mb("s", &proc, &cgroup);
        assert!(decode.contains("would not decode"), "{decode}");
        for (raw, expected) in [("max", None), ("broken", None), ("18446744073709551616", None), ("0", Some(0))] {
            std::fs::write(&max, raw).unwrap();
            assert_eq!(live_ceiling_mb("s", &proc, &cgroup).0, expected, "{raw}");
        }
        std::fs::write(&max, (8192_u64 * 1024 * 1024).to_string()).unwrap();
        assert_eq!(live_ceiling_mb("s", &proc, &cgroup).0, Some(8192));
        std::fs::write(proc.join("self/cgroup"), format!("0::/user.slice/{manager}/agents.slice/agents-s.slice\n")).unwrap();
        assert_eq!(live_ceiling_mb("s", &proc, &cgroup).0, Some(8192), "already inside agents.slice");
        for raw in ["", "0::relative\n", "0::/agents.slice\n0::/agents.slice\n"] {
            std::fs::write(proc.join("self/cgroup"), raw).unwrap();
            let (cap, why) = live_ceiling_mb("s", &proc, &cgroup);
            assert_eq!(cap, None);
            assert!(why.contains("no unique absolute unified cgroup path"), "{why}");
        }
        for component in [".", ".."] {
            std::fs::write(proc.join("self/cgroup"), format!("0::/user.slice/{component}/{manager}/app.slice\n")).unwrap();
            let (cap, why) = live_ceiling_mb("s", &proc, &cgroup);
            assert_eq!(cap, None);
            assert!(why.contains("dot or dotdot"), "{why}");
        }
        std::fs::remove_dir_all(t).unwrap();
    }

    #[test]
    fn family_model_reads_the_oauth_word_of_a_proxy_seats_family() {
        let s = json!({"proxy.config_oauth": ["codex:codex:gpt-6.2-sol:gpt-6-luna"]}).as_object().unwrap().clone();
        let rec = |h: &str, f: &str| json!({"harness": h, "family": f}).as_object().unwrap().clone();
        assert_eq!(family_model(&rec("claude-proxy", "codex"), &s).as_deref(), Some("gpt-6.2-sol"));
        assert_eq!(family_model(&rec("claude-proxy", "devin"), &s), None);
        assert_eq!(family_model(&rec("claude-native", "codex"), &s), None);
    }
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;
    use serde_json::json;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn live_ceiling_mb_rejects_cgroup_traversal_and_fs_uuid_skips_fifo() {
        let base = std::env::temp_dir().join(format!("fleetd-seats-w3-startenv-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let proc_root = base.join("proc");
        let cgroup_root = base.join("fs/cgroup");
        let escape = base.join("escape").join("agents.slice").join("agents-s1.slice");
        std::fs::create_dir_all(proc_root.join("self")).unwrap();
        std::fs::create_dir_all(&cgroup_root).unwrap();
        std::fs::create_dir_all(&escape).unwrap();
        std::fs::write(proc_root.join("self").join("cgroup"), "0::/../../escape/agents.slice\n").unwrap();
        std::fs::write(escape.join("memory.max"), "104857600\n").unwrap();
        assert!(
            lsp_env("s1", &base, Some((json!(2048), "fixture".into())), &proc_root, &base).is_ok(),
            "cgroup traversal must not escape cgroup_root to read outside memory.max"
        );
        let fifo = base.join("mountinfo.fifo");
        assert!(std::process::Command::new("mkfifo").arg(&fifo).status().unwrap().success());
        let f_clone = fifo.clone();
        let b_clone = base.clone();
        let (tx, rx) = mpsc::channel();
        let handle = std::thread::spawn(move || {
            let host = Host { mountinfo: &f_clone, by_uuid: &b_clone, uid: 0 };
            let _ = tx.send(fs_uuid("/tmp", 1, &host));
        });
        let got = match rx.recv_timeout(Duration::from_secs(1)) {
            Ok(v) => {
                let _ = handle.join();
                v
            }
            Err(_) => {
                let _ = std::fs::OpenOptions::new().write(true).open(&fifo);
                let _ = handle.join();
                panic!("fs_uuid blocked on FIFO mountinfo");
            }
        };
        assert!(got.is_none());
        let _ = std::fs::remove_dir_all(&base);
    }
}
