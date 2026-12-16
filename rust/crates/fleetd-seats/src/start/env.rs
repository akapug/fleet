//! The start env gen3's \`_start_for\` composes and \`build_start\` (duty.rs) now carries from here, each piece a pure read of
//! the record, the settings a start reads (shipped defaults under the host's file), fab's own settings, and the host
//! files it names (fleet-rebuild 2b18709297 fleetd/seats/harnesses.py, workspace.py, fleetd/seatlsp.py,
//! fabd/storage_roots.py). Nothing here writes: a \`--print\`, a recipe and a dry run call it as a start does.
//!
//! Measured 12-09 by scripts/seat-conformance (751 GAP cells over 45 seats): the start dropped the native family, the
//! carry budgets and plugin folder, the LSP cap, the workspace placement, the host's \`seats.launch_unset\` words, the
//! lead-only role marker, a codex seat's family model and a vendor seat's model label.

use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

/// What must not ride from the launching shell into a seat: a session stamp marks the child a subprocess, and an inherited
/// proxy triple aims a native seat at another vendor (harnesses.py:28 \`STRIPPED\`).
pub const STRIPPED: [&str; 6] = ["CLAUDE_CODE_CHILD_SESSION", "CLAUDE_CODE_SESSION_ID", "CLAUDE_CODE_BRIDGE_SESSION_ID", "ANTHROPIC_BASE_URL", "ANTHROPIC_AUTH_TOKEN", "ANTHROPIC_API_KEY"];
/// A name whose mere presence is a leak: the follow account a followed launch was admitted for, and the retired integrator
/// words (harnesses.py:35 \`SCRUBBED\`). Scrubbed in code, so no setting can forget one.
pub const SCRUBBED: [&str; 4] = ["FLEET_FOLLOW_ACCOUNT", "FLEET_WORK_INTEGRATOR", "FAB_WORK_INTEGRATOR", "MELD_WORK_INTEGRATOR"];
/// The ambient vendor keys, builders MCP keys, inherited profiles, room pins and leak surfaces a host unsets at every start.
pub const LAUNCH_UNSET_KEY: &str = "seats.launch_unset";
/// The seat role marker (harnesses.py:43 \`ROLE_ENV\`).
pub const ROLE_ENV: &str = "FLEET_SEAT_ROLE";
/// The plugin folders Claude Code loads (harnesses.py:41 \`PLUGIN_DIRS_ENV\`).
pub const PLUGIN_DIRS_ENV: &str = "CLAUDE_CODE_PLUGIN_DIRS";
/// The fleet-carry plugin's folder: a power-compaction seat loads it (harnesses.py:1267 \`CARRY_PLUGIN\`, gen3's own tree;
/// gen5's release ships it at plugins/fleet-carry, scripts/stage-fleetd; the folder is a setting, empty loading none).
pub const CARRY_PLUGIN_KEY: &str = "carry.plugin_dir";
/// The release estate root (fleetd-seats duty/settings `release_roots` reads the same key) and its shipped default, so the
/// carry plugin resolves from the release the install runs.
const ESTATE_ROOT_KEY: &str = "release.gen5_follow.estate_root";
const DEFAULT_ESTATE_ROOT: &str = "{global}/artifacts/fleet/gen5";
/// The model a proxy seat's child agents run (harnesses.py:47 \`SUBAGENT_MODEL_ENV\`).
pub const SUBAGENT_MODEL_ENV: &str = "CLAUDE_CODE_SUBAGENT_MODEL";
/// The model id a vendor seat's join reads (harnesses.py:63 \`MODEL_LABEL\`).
pub const MODEL_LABEL: &str = "FLEET_MODEL_ID";
/// The LSP cap's fab setting, its env and its ledger's (fleetd/seatlsp.py \`KEY\`, \`ENV\`, \`LEDGER_ENV\`, \`LEDGER\`).
pub const LSP_KEY: &str = "seat.lsp_memory_max_mb";
pub const LSP_ENV: &str = "FLEET_LSP_MEMORY_MAX_MB";
pub const LSP_LEDGER_ENV: &str = "FLEET_LSP_LEDGER";
const LSP_LEDGER: &str = "seat-lsp.jsonl";

fn text(v: Option<&Value>) -> Option<&str> { v.and_then(Value::as_str).filter(|s| !s.is_empty()) }

fn words(settings: &Map<String, Value>, key: &str) -> Vec<String> {
    settings.get(key).and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect()).unwrap_or_default()
}

/// The names every start unsets, in gen3's order (harnesses.py:1248 \`unset_names\` + :2019): STRIPPED, SCRUBBED, the host's
/// \`seats.launch_unset\` words, then the record's own \`launch_unset\`. Only a valid env name is kept.
pub fn unset_names(settings: &Map<String, Value>, record: &Map<String, Value>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let adopted = record.get("launch_unset").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_owned);
    for name in STRIPPED.iter().chain(SCRUBBED.iter()).map(|s| (*s).to_owned()).chain(words(settings, LAUNCH_UNSET_KEY)).chain(adopted) {
        if crate::recipe::valid_env_name(&name) && !out.contains(&name) { out.push(name); }
    }
    out
}

/// The window words (crate::recipe::WINDOW_NAMES) the seat's config home `settings.json` `env` sets to a positive integer,
/// read once; a record with no config home, a missing or unreadable file, or a value that does not read sets none. The
/// harness lays this env over its launch words (crate::autocompact child_window_env, measured 11-24), so a name it holds
/// is the seat's window and `fleet seat window` reads it first.
pub fn home_windows(record: &Map<String, Value>) -> BTreeMap<&'static str, i64> {
    let Some(home) = text(record.get("config_home")) else { return BTreeMap::new() };
    let Ok(Some(bytes)) = crate::wake::read::read_regular(&Path::new(home).join("settings.json")) else { return BTreeMap::new() };
    let Ok(doc) = fleetd_infra::json::decode::<Value>(&bytes) else { return BTreeMap::new() };
    crate::recipe::WINDOW_NAMES.into_iter()
        .filter_map(|name| super::settings::positive_int_val(doc.get("env").and_then(|e| e.get(name))).map(|n| (name, n)))
        .collect()
}

/// Shed from `adopted` (crate::recipe::adopted_env) each window word the seat's config home sets, and name what went, for
/// the launch's unset list: the home is the one carrier of that window, so a stale gen 1 word (12-14: start=400000
/// home=500000, scripts/seat-conformance "window carriers agree" SPLIT) neither rides nor leaks in from the launching
/// shell. Only an adopted word goes: a `seat.env` word and a `compaction.seat_windows` window are laid on after this.
/// gen3 passed it through (ledger/divergences.jsonl start-sheds-an-adopted-window-word-the-home-sets).
pub fn shed_home_windows(record: &Map<String, Value>, adopted: &mut BTreeMap<String, String>) -> Vec<String> {
    if !crate::recipe::WINDOW_NAMES.iter().any(|n| adopted.contains_key(*n)) { return Vec::new(); }
    let home = home_windows(record);
    let mut shed = Vec::new();
    for name in crate::recipe::WINDOW_NAMES {
        if home.contains_key(name) && adopted.remove(name).is_some() { shed.push(name.to_owned()); }
    }
    shed
}

/// The role marker a start stamps, or None when it must be unset (harnesses.py:1355 \`_role\`): only a recorded lead reads
/// lead, so a worker spawned from a lead's pane never inherits the marker.
pub fn role(record: &Map<String, Value>) -> Option<&'static str> {
    record.get("role").and_then(Value::as_str).filter(|r| r.trim().eq_ignore_ascii_case("lead")).map(|_| "lead")
}

/// The family names a per-family setting word may match, most specific first (gen3 proxyconfig.py \`families\`): the adopted
/// FLEET_MODEL_FAMILY, the record's \`family\`, then its folder's old \`spawn.json\` family.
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

/// The model fleet chooses for a proxy seat's family: the \`<model>\` of the \`proxy.config_oauth\` word
/// (\`<family>:<channel>:<model>[:<compaction model>]\`) naming one of its families, else None (harnesses.py:1642
/// \`family_model\` over proxyconfig.py \`_oauth\`). One word moves the launch model, the child agents' model and the proxy's
/// alias rows together, so a seat whose adopted line spelled an old model never wakes on it.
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

/// \`~/\` read as this user's home, as gen3's \`os.path.expanduser\`.
fn expand(path: &str) -> String {
    match path.strip_prefix("~/") {
        Some(rest) => std::env::var("HOME").map_or_else(|_| path.to_owned(), |h| format!("{}/{rest}", h.trim_end_matches('/'))),
        None if path == "~" => std::env::var("HOME").unwrap_or_else(|_| path.to_owned()),
        None => path.to_owned(),
    }
}

/// What a start does with CLAUDE_CODE_PLUGIN_DIRS (harnesses.py:1318 \`_plugin_dirs\`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginDirs {
    /// Set the list: in the env when the launching shell is known, else ahead of the pane shell's own list.
    Set(String),
    /// Unset it: the known shell's list held only folders this tree decides, and this seat loads none.
    Unset,
    /// Leave the pane shell's list as it is: the shell is unknown and this seat loads nothing.
    Leave,
}

/// The fleet-carry plugin folder a launch loads: `carry.plugin_dir` when it names one, else the plugin the running
/// release's own estate ships (`<estate>/live/plugins/fleet-carry`, the estate the release tree's grandparent —
/// `live` names the serving release on the hub's `artifacts/fleet/gen5` and a stranger's
/// `~/.fleet/_global/artifacts/fleet/runtime` install alike), else the plugin the settings' estate root
/// (`release.gen5_follow.estate_root`, shipped default `{global}/artifacts/fleet/gen5`, a dev checkout's or test's
/// layout) ships. A new install turns carry on with one setting instead of a hand-typed path (owner 12-16), and a
/// stranger's install resolves it without naming our estate. Empty when none resolves, and the launch then loads
/// nothing rather than a guessed path: a folder only loads when it holds `.claude-plugin/plugin.json` (see
/// [`plugin_dirs`]).
pub fn carry_folder(global: &std::path::Path, settings: &Map<String, Value>) -> String {
    let named = plugin_folder(settings, CARRY_PLUGIN_KEY);
    if !named.is_empty() { return named; }
    if let Some(installed) = running_release_carry_folder() { return installed; }
    let raw = text(settings.get(ESTATE_ROOT_KEY)).unwrap_or(DEFAULT_ESTATE_ROOT);
    let root = raw.replace("{global}", &global.to_string_lossy());
    let root = expand(&root);
    let root = if root.starts_with('/') { root } else { format!("{}/{}", global.to_string_lossy(), root) };
    let shipped = format!("{}/live/plugins/fleet-carry", root.trim_end_matches('/'));
    if std::path::Path::new(&shipped).join(".claude-plugin/plugin.json").is_file() { shipped } else { String::new() }
}

/// The carry plugin the running release's own estate ships: `<estate>/live/plugins/fleet-carry`, the estate the
/// release tree's grandparent (`<estate>/releases/<sha>`), `live` naming the serving release in both the hub's and a
/// stranger's install layout — so a release flip's old front still answers for the release now serving. None outside
/// an installed layout, or when the folder holds no `.claude-plugin/plugin.json`.
fn running_release_carry_folder() -> Option<String> {
    running_release_carry_folder_at(crate::identity::running_release_root().as_deref())
}

/// [`running_release_carry_folder`] with the release root handed in, so a test names a stranger estate without
/// mutating this process's environment.
fn running_release_carry_folder_at(release: Option<&Path>) -> Option<String> {
    let release = release?;
    let estate = release.parent()?.parent()?;
    let candidate = estate.join("live/plugins/fleet-carry");
    candidate.join(".claude-plugin/plugin.json").is_file().then(|| candidate.to_string_lossy().into_owned())
}

fn plugin_folder(settings: &Map<String, Value>, key: &str) -> String {
    text(settings.get(key)).map(expand).unwrap_or_default()
}

/// The plugin folders this tree decides, each for the seats that load it: cv's compaction plugin for a seat
/// \`precompute.cv_seats\` names (the folder \`precompute.cv_plugin\`), and the fleet-carry plugin (\`carry.plugin_dir\`) for a
/// power-compaction seat (\`carries\`); a folder loads only when it holds \`.claude-plugin/plugin.json\`. \`inherited\` is the
/// launching shell's list when this tree reads that shell (an in-place \`fleet launch\`), else None: a pane's line only ever
/// ADDS its folders and never unsets a list it cannot see. Every other folder the shell handed down is kept (Orca's agent
/// view rides this variable).
pub fn plugin_dirs(seat: &str, global: &std::path::Path, settings: &Map<String, Value>, carries: bool, inherited: Option<&str>) -> PluginDirs {
    let cv = plugin_folder(settings, "precompute.cv_plugin");
    let carry = carry_folder(global, settings);
    let named = !cv.is_empty() && words(settings, "precompute.cv_seats").iter().any(|s| s == seat);
    let ours: Vec<&str> = [cv.as_str(), carry.as_str()].into_iter().filter(|f| !f.is_empty()).collect();
    let loads: Vec<&str> = [(cv.as_str(), named), (carry.as_str(), carries)].into_iter()
        .filter(|(folder, wanted)| *wanted && !folder.is_empty() && Path::new(folder).join(".claude-plugin/plugin.json").is_file())
        .map(|(folder, _)| folder).collect();
    let Some(inherited) = inherited else { return if loads.is_empty() { PluginDirs::Leave } else { PluginDirs::Set(loads.join(":")) }; };
    let mut dirs: Vec<&str> = inherited.split(':').filter(|d| !d.is_empty() && !ours.contains(d)).collect();
    dirs.extend(loads);
    if dirs.is_empty() { PluginDirs::Unset } else { PluginDirs::Set(dirs.join(":")) }
}

/// Gen3 harnesses.py:1735: the selected Set list must contain the configured carry folder.
pub fn carry_selected(selection: &PluginDirs, settings: &Map<String, Value>) -> bool {
    let PluginDirs::Set(dirs) = selection else { return false; };
    carry_in_dirs(dirs, settings)
}

/// Exact membership in a colon-separated plugin list, not a path prefix.
pub fn carry_in_dirs(dirs: &str, settings: &Map<String, Value>) -> bool {
    let carry = plugin_folder(settings, CARRY_PLUGIN_KEY);
    !carry.is_empty() && dirs.split(':').any(|dir| dir == carry)
}

/// A seat name as a slice component (seatlsp.py \`_seat_word\`).
fn seat_word(seat: &str) -> String { seat.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' { c } else { '_' }).collect() }

/// (MiB, why) of the seat's own ceiling, read live: \`agents-<seat>.slice/memory.max\` under agents.slice, found from this
/// process's unified cgroup line as gen3's \`slicelimits.fleet_slice\` finds it (agents.slice on the path, else beside the
/// user manager). None when it does not read or reads \`max\`. gen3's derived fallback (a quarter of agents.slice's derived
/// MemoryHigh) is not ported: with no live ceiling the cap is applied unjudged, as gen3 applies it when both fail.
fn live_ceiling_mb(seat: &str, proc_root: &Path, cgroup_root: &Path) -> (Option<u64>, String) {
    let raw = match fleetd_infra::fs::read_no_follow(&proc_root.join("self/cgroup"), 1 << 20, false) {
        Ok((bytes, _)) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(_) => String::new(),
    };
    let unified = raw.lines().find_map(|l| l.strip_prefix("0::")).unwrap_or("");
    let parts: Vec<&str> = unified.split('/').filter(|p| !p.is_empty()).collect();
    if parts.iter().any(|p| matches!(*p, "." | "..")) {
        return (None, "invalid cgroup path".into());
    }
    let keep: Vec<&str> = if let Some(at) = parts.iter().position(|p| *p == "agents.slice") { parts[..=at].to_vec() } else {
        let Some(at) = parts.iter().position(|p| p.strip_prefix("user@").and_then(|r| r.strip_suffix(".service")).is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))) else {
            return (None, "no agents.slice on this process's cgroup path".into());
        };
        parts[..=at].iter().copied().chain(std::iter::once("agents.slice")).collect()
    };
    let path = keep.iter().fold(cgroup_root.to_path_buf(), |p, part| p.join(part)).join(format!("agents-{}.slice", seat_word(seat))).join("memory.max");
    match fleetd_infra::fs::read_no_follow(&path, 4096, false).map(|(b, _)| String::from_utf8_lossy(&b).trim().to_owned()) {
        Err(_) => (None, format!("no {}", path.display())),
        Ok(v) if v == "max" => (None, format!("{} is max (the seat has no ceiling to refuse against)", path.display())),
        Ok(v) => match v.parse::<u64>() { Ok(n) => (Some(n / (1024 * 1024)), format!("live {}", path.display())), Err(_) => (None, format!("{} would not read", path.display())) },
    }
}

/// {FLEET_LSP_MEMORY_MAX_MB, FLEET_LSP_LEDGER} for the seat's language servers, from fab's \`seat.lsp_memory_max_mb\`
/// (\`lsp_mb\`, None when fab's catalog ships no such key: nothing to apply), or Err refusing the start by name: a cap that is
/// not a positive whole number, or one above the seat's own live ceiling, which the seat's line already binds and so would
/// bind nothing (fleetd/seatlsp.py \`cap\`, harnesses.py:1426 \`_lsp_cap\`). The shim records the applied value at launch.
pub fn lsp_env(seat: &str, global_dir: &Path, lsp_mb: Option<&Value>, proc_root: &Path, cgroup_root: &Path) -> Result<BTreeMap<String, String>, String> {
    let Some(value) = lsp_mb else { return Ok(BTreeMap::new()) };
    let mb = value.as_u64().filter(|n| *n > 0 && !value.is_boolean())
        .ok_or_else(|| format!("seat {seat}: {LSP_KEY}={value} is not a positive whole number of MiB"))?;
    if let (Some(ceiling), why) = live_ceiling_mb(seat, proc_root, cgroup_root) {
        if mb > ceiling {
            return Err(format!("seat {seat}: {LSP_KEY}={mb}M is above {seat}'s own ceiling {ceiling}M ({why}): a cap the seat's line already binds would bind nothing, so it is refused rather than clamped"));
        }
    }
    Ok(BTreeMap::from([(LSP_ENV.to_owned(), mb.to_string()), (LSP_LEDGER_ENV.to_owned(), global_dir.join(".state").join(LSP_LEDGER).to_string_lossy().into_owned())]))
}

// -- where a seat's scratch, caches and TMPDIR go (gen3 fleetd/seats/workspace.py over fabd/storage_roots.py) ----------

/// (setting suffix, the env names it fills) in gen 1's order (workspace.py \`DESTINATIONS\`).
const DESTINATIONS: [(&str, &[&str]); 5] = [
    ("npm_cache", &["npm_config_cache"]),
    ("pnpm_store", &["npm_config_store_dir", "pnpm_config_store_dir"]),
    ("fab_cache", &["FAB_CACHE_DIR", "MELD_CACHE_DIR"]),
    ("fab_scratch", &["FAB_SCRATCH_DIR", "MELD_SCRATCH_DIR"]),
    ("tmpdir", &["TMPDIR"]),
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
        .or_else(|| DESTINATIONS.iter().flat_map(|(_, aliases)| aliases.iter().copied())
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

/// {name: dir} for the TMP names \`base\` leaves unset (workspace.py \`work_tmp\`, gen 1's work-tmp stanza): FLEET_WORK_TMP,
/// else the workspace TMPDIR leaf when \`launch.workspace_enabled\`, else \`ram.work_tmp\`, when it is a writable directory.
fn work_tmp(base: &BTreeMap<String, String>, r: &Reads<'_>, uid: u32) -> BTreeMap<String, String> {
    let set = |k: &str| base.get(k).is_some_and(|v| !v.is_empty());
    if TMP_NAMES.iter().all(|k| set(k)) { return BTreeMap::new(); }
    let where_ = if let Some(w) = base.get("FLEET_WORK_TMP").filter(|v| !v.is_empty()) { w.clone() }
        else if r.fleet.get("launch.workspace_enabled") == Some(&Value::Bool(true)) {
            template(&fleet_text(r, "launch.workspace_tmpdir").unwrap_or_default(), &fleet_text(r, "launch.workspace_root").unwrap_or_default(), uid)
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
    for (name, aliases) in DESTINATIONS {
        let keys: Vec<&String> = base.keys().filter(|k| destination_matches(aliases, k)).collect();
        // Conflicting explicit aliases stay byte for byte; Fab's canonical alias wins, else the last one named.
        let pick = aliases.iter().find(|a| keys.iter().any(|k| k.as_str() == **a)).map(|a| base[*a].clone())
            .or_else(|| keys.last().map(|k| base[*k].clone()));
        let mut selected = pick.unwrap_or_else(|| template(&fleet_text(r, &format!("launch.workspace_{name}")).unwrap_or_default(), &root, uid));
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

/// {name: value} a claude start adds over \`base\` (the launching env with the seat's own on top): the work-tmp stanza first,
/// then the workspace over it, gen 1's order (workspace.py \`environment\`); Err refuses the start, fail-closed.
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
    use serde_json::json;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("gen5-startenv-unit-{tag}-{}", std::process::id()));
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
            "launch.workspace_npm_cache": "{workspace}/{uid}/cache/npm", "launch.workspace_pnpm_store": "{workspace}/{uid}/cache/pnpm",
            "launch.workspace_fab_cache": "{workspace}/{uid}/cache/fab", "launch.workspace_fab_scratch": "{workspace}/{uid}/scratch/fab",
            "launch.workspace_tmpdir": "{workspace}/{uid}/scratch/fab/small/tmpdir"});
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

    /// 0.1.1 (owner 12-16: a stranger is not turned away): with carry.plugin_dir empty, the folder resolves from the
    /// install's own release, so a new install turns carry on with one setting rather than a hand-typed path. A named
    /// folder still wins, and a tree with no plugin on disk resolves nothing.
    #[test]
    fn the_carry_folder_resolves_from_the_release_when_the_setting_is_empty() {
        let t = tmp("carryresolve");
        let global = t.join("_global");
        let plugin = global.join("artifacts/fleet/gen5/live/plugins/fleet-carry");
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

    /// A stranger's install (docs/install.md: `<home>/.fleet/_global/artifacts/fleet/runtime`, `live` a symlink to the
    /// serving release) resolves the carry plugin from the running release's estate — the shipped
    /// `release.gen5_follow.estate_root` default names only the hub's `artifacts/fleet/gen5` layout, so before this
    /// the plugin silently never loaded off the hub.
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
        assert_eq!(running_release_carry_folder_at(Some(&release)).as_deref(), Some(want.as_str()));
        assert_eq!(running_release_carry_folder_at(None), None, "no running release, no guess");
        // a tree whose estate ships no plugin resolves nothing either way
        let bare = t.join("bare/releases/0123456789abcdef");
        std::fs::create_dir_all(bare.join("bin")).unwrap();
        std::os::unix::fs::symlink(&bare, t.join("bare/live")).unwrap();
        assert_eq!(running_release_carry_folder_at(Some(&bare)), None);
        // no plugin.json under live: nothing resolves through the release either
        std::fs::remove_file(estate.join("live/plugins/fleet-carry/.claude-plugin/plugin.json")).unwrap();
        assert_eq!(running_release_carry_folder_at(Some(&release)), None);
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
        assert_eq!(plugin_dirs("s", &t, &s, true, None), PluginDirs::Set(c.clone()));
        assert_eq!(plugin_dirs("s", &t, &s, false, None), PluginDirs::Leave);
        assert_eq!(plugin_dirs("s", &t, &s, false, Some(&format!("/orca/view:{c}"))), PluginDirs::Set("/orca/view".into()));
        assert_eq!(plugin_dirs("s", &t, &s, false, Some(&c)), PluginDirs::Unset);
        assert_eq!(plugin_dirs("s", &t, &s, true, Some("/orca/view")), PluginDirs::Set(format!("/orca/view:{c}")));
        assert!(carry_selected(&plugin_dirs("s", &t, &s, true, None), &s), "planned pane prepend activates carry");
        assert!(carry_selected(&plugin_dirs("s", &t, &s, true, Some("/orca/view")), &s));
        assert!(!carry_selected(&plugin_dirs("s", &t, &s, false, None), &s));
        assert!(!carry_selected(&plugin_dirs("s", &t, &s, false, Some(&c)), &s));
        assert!(!carry_selected(&PluginDirs::Set(format!("{c}-other")), &s), "membership, not a path prefix");
        s.insert(CARRY_PLUGIN_KEY.to_owned(), json!(""));
        assert!(!carry_selected(&plugin_dirs("s", &t, &s, true, Some("/orca/view")), &s), "opt-in plus an unmanaged plugin is not carry");
    }

    #[test]
    fn lsp_cap_refuses_a_non_positive_value_and_names_the_ledger() {
        let g = Path::new("/home/u/.fleet/_global");
        let none = Path::new("/nonexistent-proc");
        assert!(lsp_env("s", g, None, none, none).unwrap().is_empty());
        assert!(lsp_env("s", g, Some(&json!(0)), none, none).unwrap_err().contains("not a positive whole number"));
        let env = lsp_env("s", g, Some(&json!(2048)), none, none).unwrap();
        assert_eq!(env.get(LSP_ENV).map(String::as_str), Some("2048"));
        assert_eq!(env.get(LSP_LEDGER_ENV).map(String::as_str), Some("/home/u/.fleet/_global/.state/seat-lsp.jsonl"));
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
        let cgroup_root = base.join("cgroup");
        let escape = base.join("escape").join("agents.slice").join("agents-s1.slice");
        std::fs::create_dir_all(proc_root.join("self")).unwrap();
        std::fs::create_dir_all(&cgroup_root).unwrap();
        std::fs::create_dir_all(&escape).unwrap();
        std::fs::write(proc_root.join("self").join("cgroup"), "0::/../../escape/agents.slice\n").unwrap();
        std::fs::write(escape.join("memory.max"), "104857600\n").unwrap();
        assert!(
            lsp_env("s1", &base, Some(&json!(2048)), &proc_root, &cgroup_root).is_ok(),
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
