//! Seat prompt-hook installation, agy's shared hooks file, OpenCode's plugin, and Devin MCP bearer-file rendering.

use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use fleetd_infra::fs::configwrite::{self, Unsaved};
use fleetd_infra::fs::{read_no_follow, replace_atomic, ReplaceOptions};
use fleetd_infra::json;
use fleetd_infra::peer::effective_uid;
use fleetd_infra::regex::python;
use serde_json::{json, Map, Value};

use crate::recipe::{program_row, Family};

/// Setting naming a Devin seat's bearer-file MCP servers (`<server>=<https url>` words).
pub const DEVIN_MCP_KEY: &str = "seats.devin_mcp_servers";
const CONFIG_MAX_BYTES: u64 = 16 << 20;
const MARK: &str = ": fleet move_seat front-seats;";

fn read_json_object(path: &Path) -> Result<Option<Map<String, Value>>, String> {
    let (bytes, cut) = match read_no_follow(path, CONFIG_MAX_BYTES, false) {
        Ok(got) => got,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.to_string()),
    };
    if cut { return Err("exceeds 16 MiB size cap".to_owned()); }
    let val: Value = json::decode(&bytes).map_err(|e| format!("invalid JSON: {e}"))?;
    val.as_object().cloned().ok_or_else(|| "root must be a JSON object".to_owned()).map(Some)
}

/// The one copy kept beside a file fleet writes, named for it: the bytes that stood there before fleet's rows went in.
pub(crate) const BACKUP_SUFFIX: &str = ".fleet-backup";

/// Keep the bytes of `path` beside it under [`BACKUP_SUFFIX`], in its mode.
// writes: <claude home>/settings.json; named door.hook_homes
pub(crate) fn keep_copy(path: &Path, was: &str) -> Result<(), String> {
    let copy = PathBuf::from(format!("{}{BACKUP_SUFFIX}", path.display()));
    let mode = fs::metadata(path).map_err(|e| format!("{}: {e}", path.display()))?.mode() & 0o777;
    replace_atomic(&copy, was.as_bytes(), ReplaceOptions { mode }).map_err(|e| format!("{}: {e}", copy.display()))
}

/// Take every mode bit past 600 from `path` and the copy beside it.
// writes: <claude home>/settings.json; named door.hook_homes
pub(crate) fn narrow(path: &Path) -> std::io::Result<()> {
    for file in [path.to_path_buf(), PathBuf::from(format!("{}{BACKUP_SUFFIX}", path.display()))] {
        match fs::symlink_metadata(&file) {
            Ok(md) if md.is_file() && md.mode() & 0o177 != 0 => fs::set_permissions(&file, fs::Permissions::from_mode(md.mode() & 0o600))?,
            _ => {}
        }
    }
    Ok(())
}

/// Whether [`keep_copy`] has kept one of `path`.
pub(crate) fn has_copy(path: &Path) -> bool {
    fs::symlink_metadata(format!("{}{BACKUP_SUFFIX}", path.display())).is_ok()
}

/// The config writer's backups dir a settings map names ([`BACKUPS_KEY`]), which holds the lock every writer of one file
/// takes: a writer of a home's files that named another would take another lock.
pub(crate) fn backups_dir(settings: &Map<String, Value>) -> Result<&Path, String> {
    settings.get(BACKUPS_KEY).and_then(Value::as_str).filter(|s| !s.is_empty()).map(Path::new)
        .ok_or_else(|| format!("{BACKUPS_KEY} must resolve to a path"))
}

/// The one door fleet changes a JSON file of a seat's home by: `change` gets the document as it stands under the config
/// writer's lock ([`configwrite::update`]) and whether the file was there, and says whether to write, so of many starts on
/// one home none drops the key another wrote. Without `backups` it is asked and nothing is written. A file that is no JSON
/// object is refused and left as it is ([`Unsaved::Change`]), as is one that does not read or is a link ([`Unsaved::Read`]).
///
/// A file that stood there keeps its mode (a new one is private) and leaves one copy beside it ([`BACKUP_SUFFIX`]), taken
/// at the first write and again only when fleet's hooks enter a file that holds none, so the copy is the user's file and
/// never one of fleet's own renders over it (0.1.2 left neither). -> true when it wrote, or would.
// writes: <claude home>/settings.json; named door.hook_homes
pub(crate) fn update_json(
    path: &Path, backups: Option<&Path>, mut change: impl FnMut(&mut Map<String, Value>, bool) -> Result<bool, String>,
) -> Result<bool, Unsaved<String>> {
    // The text to write, and whether fleet's hooks enter with it.
    let mut wanted = |was: Option<&str>| -> Result<Option<(String, bool)>, String> {
        let mut doc = match was.map(|text| json::decode::<Value>(text.as_bytes())) {
            None => Map::new(),
            Some(Ok(Value::Object(doc))) => doc,
            Some(Ok(_)) => return Err("root must be a JSON object".to_owned()),
            Some(Err(e)) => return Err(format!("invalid JSON: {e}")),
        };
        let held = !handlers(doc.get("hooks"), is_fleet).is_empty();
        if !change(&mut doc, was.is_some())? { return Ok(None); }
        let enter = !held && !handlers(doc.get("hooks"), is_fleet).is_empty();
        let text = serde_json::to_string_pretty(&Value::Object(doc)).map_err(|e| format!("encode JSON: {e}"))?;
        Ok(Some((text + "\n", enter)))
    };
    let dir = path.parent().unwrap_or(Path::new("/"));
    if matches!(fs::metadata(dir), Err(e) if e.kind() == ErrorKind::NotFound) {
        let would = wanted(None).map_err(Unsaved::Change)?.is_some();
        if !would || backups.is_none() { return Ok(would); }
        fs::create_dir_all(dir).map_err(|e| Unsaved::Change(format!("{}: {e}", dir.display())))?;
    }
    // The fleet home is a link to the account it runs on; the writer opens no folder through a link.
    let real = fs::canonicalize(dir).map_err(|e| Unsaved::Change(format!("{}: {e}", dir.display())))?.join(path.file_name().unwrap_or_default());
    let Some(backups) = backups else {
        let got = configwrite::read(&real).map_err(Unsaved::Read)?;
        return wanted(got.exists.then_some(got.content.as_str())).map(|text| text.is_some()).map_err(Unsaved::Change);
    };
    let mut locked = false; // the first look is before the lock: a copy waits for the second
    configwrite::update(&real, "json", backups, |got| {
        let Some((text, enter)) = wanted(got.exists.then_some(got.content.as_str()))? else { return Ok(None) };
        if locked && got.exists && (enter || !has_copy(&real)) { keep_copy(&real, &got.content)?; }
        locked = true;
        Ok(Some(text))
    }).map(|wrote| wrote.is_some())
}

/// Take fleet's hooks, any generation's, out of one Claude home's settings.json, every other hook and key kept; dry without
/// `backups`. -> how many commands were (or would be) taken out.
// writes: <claude home>/settings.json; asked fleet seat supervise --remove-hooks
pub(crate) fn remove_hooks(home: &Path, backups: Option<&Path>) -> Result<usize, String> {
    let mut found = 0;
    update_json(&home.join("settings.json"), backups, |doc, existed| {
        if !existed { return Err("no settings.json there".to_owned()); }
        found = handlers(doc.get("hooks"), is_fleet).len();
        if let (true, Some(hooks)) = (found > 0, doc.get_mut("hooks").and_then(Value::as_object_mut)) {
            place_rows(hooks, Map::new());
            if hooks.is_empty() { doc.remove("hooks"); }
        }
        Ok(found > 0)
    }).map_err(|e| e.to_string())?;
    Ok(found)
}

/// Take the hooks Orca writes for Claude, those that run its script, out of one home's settings.json, every other hook and
/// key kept. -> whether any stood there.
// writes: <claude home>/settings.json; named door.hook_homes
pub(crate) fn remove_orca_hooks(home: &Path, backups: &Path) -> Result<bool, String> {
    let held = home.join("settings.json");
    if !held.exists() { return Ok(false); }
    let orcas = |hook: &Value| hook.get("command").and_then(Value::as_str).is_some_and(|c| c.contains(".orca/agent-hooks/claude-hook.sh"));
    update_json(&held, Some(backups), |doc, _| {
        if handlers(doc.get("hooks"), orcas).is_empty() { return Ok(false); }
        let Some(events) = doc.get_mut("hooks").and_then(Value::as_object_mut) else { return Ok(false) };
        for groups in events.values_mut().filter_map(Value::as_array_mut) {
            for group in groups.iter_mut() {
                if let Some(hooks) = group.get_mut("hooks").and_then(Value::as_array_mut) { hooks.retain(|h| !orcas(h)); }
            }
            groups.retain(|g| !orcas(g) && g.get("hooks").and_then(Value::as_array).is_none_or(|h| !h.is_empty()));
        }
        events.retain(|_, groups| groups.as_array().is_none_or(|g| !g.is_empty()));
        if events.is_empty() { doc.remove("hooks"); }
        Ok(true)
    }).map_err(|e| e.to_string())
}

fn trimmed<'a>(record: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    record.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
}

/// Verify the seat's PROGRAM ROW (the harness it runs under, [`crate::recipe::program_row`] — not its family, which
/// says who trained it and never reaches a hook home) declares a prompt hook home; refuse by name if hookless.
pub fn require_prompt_hook(seat: &str, record: &Map<String, Value>) -> Result<&'static Family, String> {
    let program = program_row(record);
    let label = program.map(|f| f.name).or_else(|| trimmed(record, "family")).or_else(|| trimmed(record, "harness")).unwrap_or("unknown");
    match program {
        Some(f) if f.hooks.is_some() => Ok(f),
        _ => Err(format!("{seat} (program {label}) has no prompt hook (UserPromptSubmit): no hook home is declared in the seat catalog")),
    }
}

/// Ensure a seat's prompt hook file and (for Devin) its MCP header-file config are ready before launch, passing the
/// actual `fleet_home` so isolated `agy` account `hooks.json` symlinks are classified through [`crate::home::agy_link_is_ours`].
pub fn ensure_for_seat(seat: &str, record: &Map<String, Value>, fleet_home: &Path, settings: &Map<String, Value>) -> Result<(), String> {
    require_prompt_hook(seat, record)?;
    install(seat, record, fleet_home, settings, true, true).map(|_| ())
}

/// What a seat's hook files are beside what fleet writes now ([`seat_hooks`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeatHooks {
    /// Its CLI has no hook file fleet writes.
    Hookless,
    /// Its CLI has one, and its record names no folder to find it in.
    Unnamed,
    Current,
    /// They differ from what fleet writes now: written when asked to, else left.
    Stale,
}

/// A seat's hook files judged by the writer its start runs, and written by it when `apply`: `fleet seat rerender
/// --hooks`' plan and its apply are this one call, so neither can answer for a seat the other does not. WHY: the
/// apply ran a second renderer that knew only agy and a `hooks_file` word, and put two marker keys in a Claude
/// file; the plan asked nobody. A Devin seat's red hooks dot outlived the repair its own plan promised.
pub fn seat_hooks(seat: &str, record: &Map<String, Value>, seats_root: &Path, fleet_home: &Path, settings: &Map<String, Value>, apply: bool) -> Result<SeatHooks, String> {
    if crate::vendor_trust::vendor_cli(record).as_deref() == Some("opencode") {
        return opencode_hooks(record, seats_root, settings, apply).map(SeatHooks::of);
    }
    match program_row(record) {
        Some(program) if program.hooks.is_some() => Ok(install(seat, record, fleet_home, settings, apply, false)?.map_or(SeatHooks::Unnamed, SeatHooks::of)),
        _ => Ok(SeatHooks::Hookless),
    }
}

impl SeatHooks {
    fn of(stale: bool) -> Self {
        if stale { Self::Stale } else { Self::Current }
    }
}

/// When a seat already running takes its rewritten hooks up. OpenCode watches its plugin and Claude Code its settings file;
/// Devin reads its hooks only as it starts, and no other CLI is known to read them again.
pub fn taken_up(record: &Map<String, Value>) -> &'static str {
    let claude = program_row(record).is_some_and(|p| matches!(p.harness, crate::recipe::CLAUDE_NATIVE | crate::recipe::CLAUDE_PROXY));
    if claude || crate::vendor_trust::vendor_cli(record).as_deref() == Some("opencode") {
        "a running seat takes it up at once"
    } else {
        "a running seat takes it up at its next start"
    }
}

/// Resolve `<cli>=<path>` from `seats.vendor_cli_hooks_file` (array of expanded words, or single string for `agy`).
pub(crate) fn hooks_file_for<'a>(settings: &'a Map<String, Value>, cli: &str) -> Option<&'a str> {
    match settings.get(AGY_FILE_KEY) {
        Some(Value::Array(words)) => words
            .iter()
            .rev()
            .filter_map(Value::as_str)
            .filter_map(|w| w.split_once('='))
            .find(|(k, v)| k.trim() == cli && !v.trim().is_empty())
            .map(|(_, v)| v.trim()),
        Some(Value::String(path)) if cli == "agy" && !path.is_empty() => Some(path.as_str()),
        _ => None,
    }
}

/// For an `agy` seat launching under an isolated `HOME=` whose `.gemini/config` is NOT the same canonical directory as
/// `shared_path.parent()`, return `<acct_home>/.gemini/config/hooks.json`.
fn agy_seat_hooks_link(record: &Map<String, Value>, shared_path: &Path) -> Option<PathBuf> {
    let cmd = trimmed(record, "agent_cmd")?;
    let user_home = shared_path
        .parent()
        .and_then(|p| (p.file_name().and_then(|n| n.to_str()) == Some("config")).then(|| p.parent()).flatten())
        .and_then(|p| (p.file_name().and_then(|n| n.to_str()) == Some(".gemini")).then(|| p.parent()).flatten());
    let acct_home = match user_home {
        Some(uh) => crate::foldcarry::launch_home_for(cmd, uh)?,
        None => crate::foldcarry::launch_home(cmd)?,
    };
    let acct_cfg = acct_home.join(".gemini/config");
    if let (Some(shared_cfg), Ok(acct_real)) = (shared_path.parent(), fs::canonicalize(&acct_cfg)) {
        if fs::canonicalize(shared_cfg).ok().as_deref() == Some(acct_real.as_path()) {
            return None;
        }
    }
    Some(acct_cfg.join("hooks.json"))
}

/// Ensure `<acct_home>/.gemini/config/hooks.json` links to `shared_path` for an isolated `agy` account home without
/// overwriting a user's regular file or foreign symlink (classified via [`crate::home::agy_link_is_ours`]).
/// -> true when missing/stale Fleet-owned symlink (and linked when `apply`).
// writes: <agy account home>/.gemini/config/hooks.json: linked to shared hooks when missing or fleet-owned stale, never over a user's file or foreign symlink; shipped seats.vendor_cli_hooks_file
fn ensure_agy_account_hooks_link(link_path: &Path, shared_path: &Path, fleet_home: &Path, apply: bool) -> Result<bool, String> {
    let shared_real = fs::canonicalize(shared_path).ok();
    match fs::symlink_metadata(link_path) {
        Ok(md) if md.file_type().is_symlink() => {
            if shared_real.is_some() && fs::canonicalize(link_path).ok() == shared_real {
                return Ok(false);
            }
            let to = fs::read_link(link_path)
                .map_err(|e| format!("{} could not be read: {e}", link_path.display()))?;
            let acct_cfg = link_path.parent().unwrap_or(Path::new("/"));
            let real_cfg = fs::canonicalize(acct_cfg).unwrap_or_else(|_| acct_cfg.to_path_buf());
            let shared_cfg = shared_path.parent().unwrap_or(Path::new("/"));
            if !crate::home::agy_link_is_ours(&real_cfg, &to, fleet_home, shared_cfg) {
                return Err(format!(
                    "{} is a symlink to {} (not fleet's); refusing to overwrite",
                    link_path.display(),
                    to.display()
                ));
            }
            if !apply {
                return Ok(true);
            }
            fs::remove_file(link_path)
                .map_err(|e| format!("{} could not be unlinked: {e}", link_path.display()))?;
            std::os::unix::fs::symlink(shared_path, link_path)
                .map_err(|e| format!("{} could not be linked to {}: {e}", link_path.display(), shared_path.display()))?;
            Ok(true)
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {
            if !apply {
                return Ok(true);
            }
            if let Some(parent) = link_path.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("{} parent could not be made: {e}", link_path.display()))?;
            }
            std::os::unix::fs::symlink(shared_path, link_path)
                .map_err(|e| format!("{} could not be linked to {}: {e}", link_path.display(), shared_path.display()))?;
            Ok(true)
        }
        Ok(_) => Err(format!(
            "{} is an existing non-symlink file; refusing to overwrite",
            link_path.display()
        )),
        Err(e) => Err(format!("{} could not be inspected: {e}", link_path.display())),
    }
}

/// The install itself. -> whether a file differed from what fleet writes now (and, when `apply`, was written); None when the
/// record names no folder its hook file is in. `starts`: the seat is about to start on the file ([`as_it_runs`]).
fn install(seat: &str, record: &Map<String, Value>, fleet_home: &Path, settings: &Map<String, Value>, apply: bool, starts: bool) -> Result<Option<bool>, String> {
    let program = require_prompt_hook(seat, record)?;
    let hook_home = program.hooks.unwrap_or("unknown");
    if hook_home == AGY_HOOK_HOME {
        // agy reads the host's one hooks file (`seats.vendor_cli_hooks_file` agy=), never a file under the seat's
        // config_home: the stub this branch used to write into `<config_home>/hooks.json` was a file agy never opens.
        let fail = |why: String| format!("{seat} (program {}, hook home {hook_home}): {why}", program.name);
        let path = trimmed(record, "hooks_file").or_else(|| hooks_file_for(settings, "agy"))
            .ok_or_else(|| fail(format!("{AGY_FILE_KEY} has no agy= word: agy's hooks file is unnamed")))?;
        let shared = Path::new(path);
        let mut changed = ensure_agy(shared, settings, apply).map_err(&fail)?;
        if let Some(link_path) = agy_seat_hooks_link(record, shared) {
            if ensure_agy_account_hooks_link(&link_path, shared, fleet_home, apply).map_err(&fail)? {
                changed = true;
            }
        }
        return Ok(Some(changed));
    }
    if hook_home == CODEX_HOOK_HOME {
        // codex reads the host's one hooks file (`seats.vendor_cli_hooks_file` codex=, default ~/.codex/hooks.json).
        let fail = |why: String| format!("{seat} (program {}, hook home {hook_home}): {why}", program.name);
        let path = trimmed(record, "hooks_file").or_else(|| hooks_file_for(settings, "codex"))
            .ok_or_else(|| fail(format!("{AGY_FILE_KEY} has no codex= word: codex's hooks file is unnamed; add `codex=~/.codex/hooks.json` to {AGY_FILE_KEY}")))?;
        return ensure_codex(Path::new(path), settings, apply).map(Some).map_err(fail);
    }
    let mut stale = hook_file(hook_home, record).map(|path| ensure_hook_file(seat, program, hook_home, &path, settings, apply, starts)).transpose()?;
    if hook_home == "devin-config" {
        let dir = trimmed(record, "config_home").map(PathBuf::from)
            .or_else(|| trimmed(record, "config_file").and_then(|p| Path::new(p).parent().map(Path::to_path_buf)));
        if let Some(config_dir) = dir {
            let mcp = ensure_devin_mcp(&config_dir, settings, apply)?;
            stale = stale.map(|hooks| hooks || mcp);
        }
    }
    Ok(stale)
}

/// The file of the seat's own home its hook rows stand in.
fn hook_file(hook_home: &str, record: &Map<String, Value>) -> Option<PathBuf> {
    match hook_home {
        "claude-settings" => crate::recipe::config_home(record).map(|d| d.join("settings.json")),
        "devin-config" => trimmed(record, "config_file").map(PathBuf::from).or_else(|| trimmed(record, "config_home").map(|d| Path::new(d).join("config.json"))),
        "cursor-hooks" => trimmed(record, "hooks_file").map(PathBuf::from).or_else(|| trimmed(record, "config_home").map(|d| Path::new(d).join("hooks.json"))),
        _ => None,
    }
}

/// Whether the seat's hook file, as it stands, has a row that asks this fleet before a tool runs: a seat started on it is
/// guarded, if by an older set. A retired client's row guards nothing; a file that does not read holds none.
pub(crate) fn holds_guard(record: &Map<String, Value>, settings: &Map<String, Value>) -> bool {
    let Some(hook_home) = program_row(record).and_then(|program| program.hooks) else { return false };
    let agy = hook_home == AGY_HOOK_HOME;
    let path = if agy {
        let Some(shared) = trimmed(record, "hooks_file").or_else(|| hooks_file_for(settings, "agy")).map(PathBuf::from) else {
            return false;
        };
        if let Some(link_path) = agy_seat_hooks_link(record, &shared) {
            match fs::symlink_metadata(&link_path) {
                Ok(md) if md.file_type().is_symlink() => {
                    if fs::canonicalize(&link_path).ok() == fs::canonicalize(&shared).ok() {
                        Some(shared)
                    } else {
                        None
                    }
                }
                Ok(_) => Some(link_path),
                Err(_) => None,
            }
        } else {
            Some(shared)
        }
    } else if hook_home == CODEX_HOOK_HOME {
        trimmed(record, "hooks_file").or_else(|| hooks_file_for(settings, "codex")).map(PathBuf::from)
    } else {
        hook_file(hook_home, record)
    };
    let Some(Ok(Some(doc))) = path.map(|path| read_json_object(&path)) else { return false };
    let asks = |hook: &Value| agy || hook.get("command").and_then(Value::as_str).is_some_and(is_fleet_command);
    handlers(doc.get(if agy { AGY_NAME } else { "hooks" }), asks).iter().any(|row| row.event == "PreToolUse")
}

pub const ARTIFACT_ROOT_KEY: &str = "seats.artifact_root";
pub use fleetd_infra::release_estate::ESTATE_ROOT_KEY;
pub const HOOK_SOCK_KEY: &str = "release.follow.hook_sock";
pub(crate) const ESTATE_ROOT_LEGACY_KEY: &str = "release.follow.estate_root";
pub(crate) const HOOK_SOCK_LEGACY_KEY: &str = "release.follow.hook_sock";
pub const HOOK_PATH_KEYS: [&str; 3] = [ARTIFACT_ROOT_KEY, ESTATE_ROOT_KEY, HOOK_SOCK_KEY];
/// How long the hook line's client waits for fleetd's socket to come back across a front restart
/// (`FLEET_HOOK_RESTART_WAIT_MS`, go/client/cmd/fleet/main.go restartWaitEnv).
const RESTART_WAIT_MS: u64 = 3000;
/// The client's `--hello` in ms, which the line passes, and twice of which (connect,
/// then hello) a call spends before its patience starts, so a patience is held under the harness's timeout by that much.
const HELLO_MS: u64 = 2000;

/// The built-in `--hello` in ms.
fn hello_ms(_settings: &Map<String, Value>) -> u64 {
    HELLO_MS
}

/// What every client call in a hook line starts with. The client caps its own processors at one (go/client/internal/procs), but
/// only after the Go runtime has started, which by then has woken a thread for each idle processor; a cap in the
/// environment is there before the runtime. The client starts no program on a hook call that could inherit it.
const CLIENT_ENV: &str = "GOMAXPROCS=1";

/// Whether a new start's per-call rows run `fleetc-hook` (rust/crates/fleetc-hook), one thread instead of the client's
/// three, where the program stands beside the client; off, every row is the client's own line.
pub const SMALL_CLIENT_KEY: &str = "seathooks.small_client";
/// The events whose row may run it: the per-call ones it asks itself.
const SMALL_CLIENT_EVENTS: [&str; 3] = ["PreToolUse", "PostToolUse", "PostToolUseFailure"];

pub const AGENT_BRIDGE_KEY: &str = "seathooks.agent_bridge";
/// The bridge's own command tail: `is_agent_hook` and the seats-page diff tell these
/// rows from the event rows by it.
const AGENT_VERB: &str = "bin/fleetc agents";

/// Claude Code's own switch (code.claude.com/docs/en/deep-links): without it an agent's first message makes its home's
/// `claude` the program that opens `claude-cli://` links for the whole account, an app in ~/Applications on a Mac.
const DEEP_LINKS: &str = "disableDeepLinkRegistration";

/// The setting naming how many days Claude Code keeps transcripts before startup cleanup deletes them.
pub const CLEANUP_DAYS_KEY: &str = "corpus.claude_cleanup_days";
/// Claude Code's `settings.json` key that controls transcript retention days (default 30 if absent).
const CLEANUP_DAYS: &str = "cleanupPeriodDays";

/// Raise `cleanupPeriodDays` in a Claude seat home's `settings.json` to at least `corpus.claude_cleanup_days`
/// (shipped default 36500); never lowers a larger numeric value and preserves all other keys. A malformed setting
/// skips the raise rather than blocking seat start. -> whether `doc` changed.
fn raise_claude_cleanup_days(doc: &mut Map<String, Value>, settings: &Map<String, Value>) -> bool {
    let Some(want) = settings
        .get(CLEANUP_DAYS_KEY)
        .or_else(|| crate::duty::shipped_defaults().get(CLEANUP_DAYS_KEY))
        .and_then(Value::as_i64)
        .filter(|&days| days > 0)
    else {
        return false;
    };
    let ok = doc.get(CLEANUP_DAYS).is_some_and(|v| match v {
        Value::Number(n) => n
            .as_i64()
            .map(|h| h >= want)
            .or_else(|| n.as_u64().map(|h| h >= want as u64))
            .or_else(|| n.as_f64().filter(|d| d.is_finite()).map(|d| d >= want as f64))
            .unwrap_or(false),
        _ => false,
    });
    if ok {
        return false;
    }
    doc.insert(CLEANUP_DAYS.to_owned(), json!(want));
    true
}

/// The events whose Claude row also arms fleet's own wait ([`crate::wake::waiters::HOOK_WAIT_KEY`]): each wake opens a prompt,
/// so the wait that ended with it stands again and the agent starts none.
const WAIT_EVENTS: [&str; 2] = ["SessionStart", "UserPromptSubmit"];
/// Seconds Claude Code lets that wait run. The client ends it itself a little sooner (go/client/cmd/fleet hook_wait.go).
const WAIT_TIMEOUT_S: u64 = 86_400;

/// The footer's switch (`fleetc statusline`, read by fleetd-planner statusreading.rs).
pub const STATUSLINE_KEY: &str = "alive.statusline";
/// Which seats get the footer while the switch is off (`*` all).
pub const STATUSLINE_SEATS_KEY: &str = "statusline.seats";
/// Seconds after which Claude Code redraws fleet's status line while nothing is typed (`refreshInterval`).
const STATUSLINE_REFRESH_S: u64 = 5;
/// Words the hook settings' builder resolves and the writer alone reads: the readings folder, the named seats' config
/// homes, and the folder of the free-slots memos the footer counts helpers from.
pub const STATUSLINE_DIR: &str = "statusline dir";
pub const STATUSLINE_HOMES: &str = "statusline homes";
pub const STATUSLINE_MEMOS: &str = "statusline memos";
/// What fleet's statusLine command begins with: how the next writer knows its own line from the owner's.
pub const STATUSLINE_MARK: &str = ": fleet statusline;";
/// Where the line that stood there before fleet's is kept, so the switch off puts it back.
const STATUSLINE_WAS: &str = "fleetStatusLineWas";

/// With the switch on, or the home a named seat's, a Claude home's `statusLine` runs fleet's one client; else fleet's line leaves and the one it
/// replaced returns. A home fleet never wrote a line into is left as it is. -> whether `doc` changed.
fn place_statusline(doc: &mut Map<String, Value>, settings: &Map<String, Value>, home: &Path) -> bool {
    let ours = doc.get("statusLine").and_then(|line| line.get("command")).and_then(Value::as_str)
        .is_some_and(|command| command.starts_with(STATUSLINE_MARK));
    let text = |key: &str| settings.get(key).and_then(Value::as_str).filter(|s| !s.is_empty());
    let real = fs::canonicalize(home).unwrap_or_else(|_| home.to_path_buf());
    let named = settings.get(STATUSLINE_HOMES).and_then(Value::as_array)
        .is_some_and(|homes| homes.iter().any(|h| h.as_str().is_some_and(|h| Path::new(h) == real)));
    if named || settings.get(STATUSLINE_KEY).and_then(Value::as_bool) == Some(true) {
        let (Some(estate), Some(dir)) = (text(ESTATE_ROOT_KEY).or_else(|| text(ESTATE_ROOT_LEGACY_KEY)), text(STATUSLINE_DIR))
        else { return false };
        let memos = text(STATUSLINE_MEMOS).map(|memos| format!(" --memos {memos}")).unwrap_or_default();
        let command = format!("{STATUSLINE_MARK} {CLIENT_ENV} exec {}/live/bin/fleetc statusline --dir {dir}{memos}", estate.trim_end_matches('/'));
        let want = json!({"type": "command", "command": command, "refreshInterval": STATUSLINE_REFRESH_S});
        if doc.get("statusLine") == Some(&want) { return false; }
        if let Some(was) = doc.insert("statusLine".to_owned(), want).filter(|_| !ours) {
            doc.insert(STATUSLINE_WAS.to_owned(), was);
        }
        return true;
    }
    if !ours { return false; }
    match doc.remove(STATUSLINE_WAS) {
        Some(was) => doc.insert("statusLine".to_owned(), was),
        None => doc.remove("statusLine"),
    };
    true
}

/// Seed the default Claude attribution only when absent: even a partial operator value is authoritative.
pub(crate) fn seed_claude_attribution(doc: &mut Map<String, Value>) -> bool {
    const ATTRIBUTION_COMMIT: &str = "";
    const ATTRIBUTION_PR: &str = "";
    const ATTRIBUTION_SESSION_URL: bool = false;
    if doc.contains_key("attribution") {
        return false;
    }
    doc.insert("attribution".to_owned(), json!({"commit": ATTRIBUTION_COMMIT, "pr": ATTRIBUTION_PR, "sessionUrl": ATTRIBUTION_SESSION_URL}));
    true
}

/// -> whether the file differed from what fleet writes now; written only when `apply`.
// writes: <the agent's home>/settings.json, ~/.gemini/config/hooks.json: at a start, and again while the agent runs when fleet's hooks are not in it; shipped seats.dot_remedies
fn ensure_hook_file(seat: &str, program: &Family, hook_home: &str, path: &Path, settings: &Map<String, Value>, apply: bool, starts: bool) -> Result<bool, String> {
    let fail = |why: String| format!("{seat} (program {}, hook home {hook_home}): cannot install UserPromptSubmit hook in {}: {why}", program.name, path.display());
    let shape = match hook_home {
        "claude-settings" => Some(Shape::Claude),
        "devin-config" => Some(Shape::Devin),
        _ => None,
    };
    let backups = backups_dir(settings).map_err(fail)?;
    let wrote = update_json(path, apply.then_some(backups), |doc, existed| {
        let hooks_obj = doc.entry("hooks".to_string()).or_insert_with(|| Value::Object(Map::new()))
            .as_object_mut().ok_or("hooks field is not an object")?;
        let before = hooks_obj.clone();
        match shape {
            Some(shape) if starts => fleet_rows(hooks_obj, settings, shape)?,
            Some(shape) => fleet_rows(hooks_obj, &as_it_runs(settings, &before), shape)?,
            // Every other hook home keeps its one prompt hook as it was: Claude's event set is Claude's.
            None if !hooks_obj.contains_key("UserPromptSubmit") => {
                hooks_obj.insert("UserPromptSubmit".to_string(), json!([{"hooks": [{"type": "command", "command": "fleet hook UserPromptSubmit"}]}]));
            }
            None => {}
        }
        let hooks_current = existed && *hooks_obj == before;
        // Grok, Cursor and Pi also load Claude hooks, but do not run the Claude harness.
        // A bad seats.claude_attribution skips the seed, never the hook install: a seat that cannot start is an
        // arrest, a missing attribution only a visible trailer the land rung refuses.
        let claude = shape.is_some() && matches!(program.harness, crate::recipe::CLAUDE_NATIVE | crate::recipe::CLAUDE_PROXY);
        let seeded = claude && seed_claude_attribution(doc);
        let unlinked = claude && !doc.contains_key(DEEP_LINKS);
        if unlinked {
            doc.insert(DEEP_LINKS.to_owned(), json!("disable"));
        }
        let retained = claude && raise_claude_cleanup_days(doc, settings);
        let footed = claude && path.parent().is_some_and(|home| place_statusline(doc, settings, home));
        Ok(!hooks_current || seeded || unlinked || retained || footed)
    }).map_err(|e| fail(e.to_string()))?;
    // The file is the seat's alone, and so is the copy kept beside it: either may hold a token.
    if wrote && apply { narrow(path).map_err(|e| fail(e.to_string()))?; }
    Ok(wrote)
}

/// Which CLI's file a hook row set is rendered for: Claude Code's settings.json, a Devin seat's `--config` file
/// (whose every command names its event `devin:<Event>`), or Codex CLI's shared `~/.codex/hooks.json` (whose `hooks`
/// object is Claude-shaped and whose commands exit 0 immediately when `FLEET_CHAT_NAME` is unset so non-Fleet codex
/// runs are untouched).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shape { Claude, Devin, Codex }

/// The seat catalog's hook home for Codex CLI (`crate::recipe::FAMILIES`).
const CODEX_HOOK_HOME: &str = "codex-hooks";
/// The events Codex CLI 0.179.0 declares wire schemas for and fleetd serves.
const CODEX_EVENTS: [&str; 10] = [
    "SessionStart", "UserPromptSubmit", "PreToolUse", "PostToolUse", "Stop",
    "SubagentStart", "SubagentStop", "PreCompact", "PostCompact", "SessionEnd",
];
/// Codex's local tool names -> canonical rules names (`Bash` already matches Claude's matcher).
pub const CODEX_TOOLS: &[(&str, &str)] = &[("apply_patch", "Edit"), ("shell_command", "Bash"), ("exec_command", "Bash")];

const DEVIN_PREFIX: &str = "devin:";
const DEVIN_EVENTS: [&str; 9] =
    ["SessionStart", "UserPromptSubmit", "PreToolUse", "PostToolUse", "Stop", "SubagentStop", "PreCompact", "PostCompact", "SessionEnd"];
pub const DEVIN_TOOLS: &[(&str, &str)] = &[
    ("exec", "Bash"), ("grep", "Grep"), ("glob", "Glob"),
    ("write", "Write"), ("edit", "Edit"), ("apply_patch", "Edit"), ("notebook_edit", "NotebookEdit"), ("read", "Read"),
    ("write_to_process", "Bash"),
];
/// Devin's tool that starts a helper (`resume` wakes a finished one). What counts helpers reads this name: the cap,
/// the nested-spawn rule and the restart door.
pub const DEVIN_SPAWN: &str = "run_subagent";
/// Cursor's tools that write a file or run a line, as its hooks name them (2026.12.10-bbb5732, 9816.index.js): its model's
/// `StrReplace` and `Write` both come as `Write`. Cursor runs Claude's own settings file and puts its names for Claude's in the
/// matcher itself (`Bash` -> `Shell`, `Edit` -> `Write`), but Claude has no `Delete`: [`GROK_TOOLS`] holds these names too, and
/// with them the Claude row fires for each.
pub const CURSOR_TOOLS: &[(&str, &str)] = &[("Shell", "Bash"), ("Write", "Write"), ("Delete", "Write")];
pub const GROK_TOOLS: &[(&str, &str)] = &[
    ("run_terminal_command", "Bash"), ("run_terminal_cmd", "Bash"), ("bash", "Bash"), ("Shell", "Bash"), ("monitor", "Monitor"),
    ("write", "Write"), ("Delete", "Write"),
    ("search_replace", "Edit"), ("edit", "Edit"), ("StrReplace", "Edit"), ("hashline_edit", "Edit"), ("apply_patch", "Edit"),
    ("read_file", "Read"), ("hashline_read", "Read"), ("read", "Read"),
    ("grep", "Grep"), ("hashline_grep", "Grep"), ("grep_files", "Grep"), ("glob", "Glob"),
    ("spawn_subagent", "Agent"), ("task", "Agent"),
    ("kill_command_or_subagent", "TaskStop"), ("kill_terminal_command", "TaskStop"), ("kill_task", "TaskStop"),
    ("skill", "Skill"), ("todo_write", "TodoWrite"), ("todowrite", "TodoWrite"),
];
/// OpenCode's tool -> the name the rules read it under (2.4.4, the tools of its own request to a model; a model that says
/// `bash` or `apply_patch` is heard). Its plugin ([`opencode_plugin`]) asks about every call, so no matcher reads this table.
/// `subagent` starts a helper; the adapter maps its `agent` field to the brief's kind (adapters.rs opencode_agent_kind).
pub const OPENCODE_TOOLS: &[(&str, &str)] = &[
    ("shell", "Bash"), ("bash", "Bash"), ("write", "Write"), ("edit", "Edit"), ("patch", "Edit"), ("apply_patch", "Edit"),
    ("read", "Read"), ("grep", "Grep"), ("glob", "Glob"), ("subagent", "Agent"),
];
pub const DEVIN_SHOW_OUTPUT_KEY: &str = "seats.devin_hook_show_output";

/// The rows fleet renders, as `EVENT MATCHER TIMEOUT_S` words (`-` for no matcher), for every CLI: Claude's settings, a Devin
/// config and agy's named hook ([`AGY_EVENTS`]).
pub const EVENTS_KEY: &str = "seathooks.events";
/// How long fleetd holds each event's body, as `EVENT=seconds` words: the client's patience, where the row's timeout allows it.
const POLICY_SECONDS_KEY: &str = "fleetd.hook_policy_seconds";

/// One event fleet answers: the tools it fires for, the harness's timeout, and the client's patience (its --timeout and
/// FLEET_HOOK_PATIENCE_MS), which with the connect and the hello stays under that timeout.
struct HookEvent {
    event: String,
    matcher: Option<String>,
    timeout_s: u64,
    patience_ms: u64,
}

fn hook_events(settings: &Map<String, Value>) -> Result<Vec<HookEvent>, String> {
    let shipped = crate::duty::shipped_defaults();
    let words = |value: Option<&Value>| -> Vec<String> {
        value.and_then(Value::as_array).into_iter().flatten().filter_map(|w| w.as_str().map(str::to_owned)).collect()
    };
    let budgets = [words(settings.get(POLICY_SECONDS_KEY)), words(shipped.get(POLICY_SECONDS_KEY))].concat();
    let hello = hello_ms(settings);
    let mut out = Vec::new();
    for word in words(settings.get(EVENTS_KEY).or_else(|| shipped.get(EVENTS_KEY))) {
        let bad = || format!("{EVENTS_KEY} row {word:?} is not `EVENT MATCHER TIMEOUT_S`");
        let [event, matcher, timeout] = word.split_whitespace().collect::<Vec<_>>()[..] else { return Err(bad()) };
        let timeout_s: u64 = timeout.parse().map_err(|_| bad())?;
        let matcher = (matcher != "-").then(|| matcher.to_owned());
        if let Some(pattern) = matcher.as_deref().filter(|m| *m != "*") {
            python(pattern).map_err(|why| format!("{EVENTS_KEY} row {word:?}: {why}"))?;
        }
        let budget = budgets.iter().filter_map(|row| row.split_once('='))
            .find_map(|(name, seconds)| (name.trim() == event).then(|| seconds.trim().parse::<f64>().ok()).flatten());
        let Some(budget) = budget.and_then(|s| Duration::try_from_secs_f64(s).ok()) else { continue };
        let budget_ms = u64::try_from(budget.as_millis()).unwrap_or(u64::MAX);
        let patience_ms = budget_ms.min(timeout_s.saturating_mul(1000).saturating_sub(hello.saturating_mul(2)));
        if patience_ms > hello {
            out.push(HookEvent { event: event.to_owned(), matcher, timeout_s, patience_ms });
        }
    }
    Ok(out)
}

/// What the client of each fleet hook line waits, by event; none where the rows do not read (the render refuses them).
pub fn client_patience_ms(settings: &Map<String, Value>) -> std::collections::BTreeMap<String, u64> {
    hook_events(settings).unwrap_or_default().into_iter().map(|row| (row.event, row.patience_ms)).collect()
}

fn with_vendor_names(matcher: &str, tools: &[(&str, &str)]) -> Result<String, String> {
    if matcher == "*" {
        return Ok(matcher.to_owned());
    }
    let fires = python(matcher)?;
    Ok(tools.iter().filter(|(spoken, rules)| fires.is_match(rules) && !fires.is_match(spoken))
        .fold(matcher.to_owned(), |out, (spoken, _)| format!("{out}|^{spoken}$")))
}

struct HookLine {
    estate: String,
    pins: Option<String>,
    live: String,
    sock: String,
    wait: u64,
    hello: u64,
    small: bool,
}

fn default_global(estate: &str) -> Option<&Path> {
    let fleet = Path::new(estate).parent()?;
    if fleet.file_name().and_then(|n| n.to_str()) != Some("fleet") {
        return None;
    }
    let artifacts = fleet.parent()?;
    if artifacts.file_name().and_then(|n| n.to_str()) != Some("artifacts") {
        return None;
    }
    artifacts.parent()
}

/// Shipped default `(patience_ms, stop_wait_ms)` built into `fleetc hook --event EVENT` (go/client/cmd/fleet/hook_short.go).
/// When an event's computed timings match this table and the estate uses its default paths, the settings line needs no
/// timeout/hello/sock/pins flags or env vars.
fn default_timing(event: &str) -> Option<(u64, u64)> {
    let canonical = if event == "agy:PreInvocation" {
        "PreToolUse"
    } else {
        event
            .strip_prefix("devin:")
            .or_else(|| event.strip_prefix("agy:"))
            .or_else(|| event.strip_prefix("opencode:"))
            .unwrap_or(event)
    };
    Some(match canonical {
        "UserPromptSubmit" => (10_000, 0),
        "PostToolUse" => (8_000, 12_000),
        "SubagentStop" => (3_000, 0),
        "SubagentStart" => (6_000, 0),
        "SessionStart" => (14_000, 0),
        "Stop" => (20_000, 0),
        "StopFailure" => (5_000, 0),
        "PreToolUse" => (8_000, 48_000),
        "PreCompact" => (6_000, 0),
        "SessionEnd" => (5_000, 0),
        "PostToolUseFailure" => (8_000, 0),
        "PostCompact" => (5_000, 0),
        _ => return None,
    })
}

impl HookLine {
    fn read(settings: &Map<String, Value>) -> Result<HookLine, String> {
        let path_of = |key: &str| settings.get(key).and_then(Value::as_str).map(|s| s.trim_end_matches('/').to_owned()).filter(|s| !s.is_empty());
        let (Some(estate), Some(sock)) = (
            path_of(ESTATE_ROOT_KEY).or_else(|| path_of(ESTATE_ROOT_LEGACY_KEY)),
            path_of(HOOK_SOCK_KEY).or_else(|| path_of(HOOK_SOCK_LEGACY_KEY)),
        ) else {
            return Err(format!("{ESTATE_ROOT_KEY} and {HOOK_SOCK_KEY} must resolve to paths"));
        };
        let wait = RESTART_WAIT_MS;
        // An empty artifact root (the setting's own "adds nothing") has no pins to follow: the line runs the live client.
        let pins = path_of(ARTIFACT_ROOT_KEY).map(|artifacts| format!("{artifacts}/front-seats"));
        let small = settings.get(SMALL_CLIENT_KEY).or_else(|| crate::duty::shipped_defaults().get(SMALL_CLIENT_KEY)) != Some(&Value::Bool(false));
        let live = format!("{estate}/live/bin/fleetc");
        Ok(HookLine { estate, pins, live, sock, wait, hello: hello_ms(settings), small })
    }

    /// What the client reads from its environment. What the row's timeout leaves beside the call's patience and two hellos is
    /// the client's for a server that was stopped on purpose or starts, and for nothing else (main.go stopWaitEnv); a row
    /// that leaves less than the patience itself names none.
    fn env(&self, row: &HookEvent) -> String {
        let patience = row.patience_ms;
        let stop_wait = self.stop_wait_ms(row);
        let stop = if stop_wait > 0 { format!("FLEET_HOOK_STOP_WAIT_MS={stop_wait} ") } else { String::new() };
        format!("{stop}{CLIENT_ENV} FLEET_HOOK_RESTART_WAIT_MS={} FLEET_HOOK_PATIENCE_MS={patience}", self.wait)
    }

    fn stop_wait_ms(&self, row: &HookEvent) -> u64 {
        let patience = row.patience_ms;
        let room = row.timeout_s.saturating_mul(1000).saturating_sub(self.hello.saturating_mul(2)).saturating_sub(patience);
        if room > patience { room } else { 0 }
    }

    fn claude(&self, row: &HookEvent, named: Option<&str>) -> String {
        let event = named.unwrap_or(row.event.as_str());
        // A named event is another CLI's line, which keeps its way.
        let small = self.small && named.is_none() && SMALL_CLIENT_EVENTS.contains(&row.event.as_str());
        let global = default_global(&self.estate);
        let default_sock = global.map(|g| format!("{}/fleetd-front/run/fleetd-seat.sock", g.display()));
        let default_pins = global.map(|g| format!("{}/artifacts/fleet/front-seats", g.display()));
        let def = default_timing(event);
        let patience = row.patience_ms;
        let stop_wait = self.stop_wait_ms(row);
        let sock_arg = if default_sock.as_deref() == Some(self.sock.as_str()) { String::new() } else { format!(" --sock {}", self.sock) };
        let pins_arg = match self.pins.as_deref() {
            Some(p) if default_pins.as_deref() != Some(p) => format!(" --pins {p}"),
            _ => String::new(),
        };
        let timeout_arg = if def.is_some_and(|(p, _)| p == patience) { String::new() } else { format!(" --timeout {patience}") };
        let hello_arg = if def.is_some() && self.hello == HELLO_MS { String::new() } else { format!(" --hello {}", self.hello) };
        let stop_env = if def.is_some_and(|(_, s)| s == stop_wait) || (def.is_none() && stop_wait == 0) {
            String::new()
        } else {
            format!("FLEET_HOOK_STOP_WAIT_MS={stop_wait} ")
        };
        let call = format!("{} hook --event {event}{sock_arg}{pins_arg}{timeout_arg}{hello_arg}", self.live);
        if small {
            format!("{MARK} if [ -x {}-hook ]; then {stop_env}exec {}-hook {call}; fi; {stop_env}exec {call}", self.live, self.live)
        } else {
            format!("{stop_env}{call}")
        }
    }

    /// The wait of fleet's own hook: Claude Code runs it beside the session and opens a turn with its stderr when it ends with 2
    /// (`asyncRewake`). Only the client's 75, a message, becomes that 2: a client that fails or does not know the flag would
    /// else wake the agent again and again. The command opens as every line of fleet's does, so a release before it takes it out.
    fn waits(&self) -> Value {
        let sock = default_global(&self.estate).map(|g| format!("{}/fleetd-front/run/fleetd-seat.sock", g.display()));
        let sock_arg = if sock.as_deref() == Some(self.sock.as_str()) { String::new() } else { format!(" --sock {}", self.sock) };
        json!({"type": "command", "command": format!("{} hook --wait{sock_arg}; [ $? -eq 75 ] && exit 2; exit 0", self.live),
            "async": true, "asyncRewake": true, "timeout": WAIT_TIMEOUT_S})
    }

    /// Codex's command for a shared `~/.codex/hooks.json`: exits 0 immediately when `FLEET_CHAT_NAME` is unset (so the
    /// user's own non-Fleet `codex` runs never touch fleetd), else runs the pinned or live `fleetc hook`.
    fn codex(&self, row: &HookEvent) -> String {
        let (env, patience_ms) = (self.env(row), row.patience_ms);
        let client = |bin: &str| format!(
            "{env} exec {bin} hook --sock {} --timeout {patience_ms} --hello {}",
            self.sock, self.hello
        );
        let pinned = self.pins.as_deref().map(|front_seats| format!(
            "if [ -L {front_seats}/\"$FLEET_CHAT_NAME\" ]; then {}; fi; ",
            client(&format!("{front_seats}/\"$FLEET_CHAT_NAME\"/bin/fleetc"))
        )).unwrap_or_default();
        format!("{MARK} case \"${{FLEET_CHAT_NAME-}}\" in \"\"|*/*|.|..) exit 0 ;; esac; {pinned}{}", client(&self.live))
    }

    fn agy(&self, row: &HookEvent, event: &str) -> String {
        let (env, patience_ms) = (self.env(row), row.patience_ms);
        let neutral = agy_neutral(event);
        let pick = match self.pins.as_deref() {
            Some(front_seats) => format!(
                "if [ -L {front_seats}/\"$FLEET_CHAT_NAME\" ]; then c={front_seats}/\"$FLEET_CHAT_NAME\"/bin/fleetc; else c={}; fi; ",
                self.live
            ),
            None => format!("c={}; ", self.live),
        };
        format!(
            "{AGY_MARK} case \"${{FLEET_CHAT_NAME-}}\" in \"\"|*/*|.|..) printf \"%s\\n\" '{neutral}'; exit 0 ;; esac; \
             cd -P \"/proc/$PPID/cwd\" 2>/dev/null; {pick}\
             {env} exec \"$c\" hook --event {AGY_PREFIX}{event} --sock {} --timeout {patience_ms} --hello {}",
            self.sock, self.hello
        )
    }
}

// -- agy: the host's one hooks file -----------------------------------------------------------------------------------

/// The seat catalog's hook home for agy (crate::recipe FAMILIES, the programs each seat runs under).
const AGY_HOOK_HOME: &str = "gemini-hooks";
pub const AGY_NAME: &str = "fleet";
const AGY_MARK: &str = ": fleet agy-hook;";
const AGY_PREFIX: &str = "agy:";
pub const AGY_FILE_KEY: &str = "seats.vendor_cli_hooks_file";
pub const BACKUPS_KEY: &str = "owner_web.config_backups_dir";
/// agy's event -> (the fleet event whose budget and harness timeout it takes, whether agy wants a matcher group).
const AGY_EVENTS: [(&str, &str, bool); 5] = [
    ("SessionStart", "SessionStart", false),
    ("PreToolUse", "PreToolUse", true),
    ("PostToolUse", "PostToolUse", true),
    ("PreInvocation", "PreToolUse", false),
    ("Stop", "Stop", false),
];

/// The answer that changes nothing for an agy event.
pub fn agy_neutral(event: &str) -> &'static str {
    match event {
        "PreToolUse" => r#"{"decision": "allow"}"#,
        "Stop" => r#"{"decision": ""}"#,
        _ => "{}",
    }
}

pub fn agy_hooks(settings: &Map<String, Value>) -> Result<Map<String, Value>, String> {
    let line = HookLine::read(settings)?;
    let mut out = Map::new();
    let events = hook_events(settings)?;
    for (name, fleet, grouped) in AGY_EVENTS {
        let Some(row) = events.iter().find(|row| row.event == fleet) else { continue };
        let handler = json!({"type": "command", "command": line.agy(row, name), "timeout": row.timeout_s});
        out.insert(name.to_owned(), if grouped { json!([{"matcher": "*", "hooks": [handler]}]) } else { json!([handler]) });
    }
    Ok(out)
}

// writes: <the agent's home>/settings.json, ~/.gemini/config/hooks.json: at a start, and again while the agent runs when fleet's hooks are not in it; shipped seats.dot_remedies
fn ensure_agy(path: &Path, settings: &Map<String, Value>, apply: bool) -> Result<bool, String> {
    let named = Value::Object(agy_hooks(settings)?);
    let backups = backups_dir(settings)?;
    // A fresh host or estate fixture has no ~/.gemini/config yet; create only when absent so a symlinked parent still
    // trips configwrite::open_parent (O_NOFOLLOW).
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        if matches!(fs::symlink_metadata(parent), Err(e) if e.kind() == ErrorKind::NotFound) {
            if !apply {
                return Ok(true);
            }
            fs::create_dir_all(parent).map_err(|e| format!("{} parent could not be made: {e}", path.display()))?;
        }
    }
    let render = |got: &configwrite::Read| {
        let mut doc = if got.exists {
            match serde_json::from_str::<Value>(&got.content) {
                Ok(Value::Object(doc)) => doc,
                Ok(_) => return Err(format!("{} is not a JSON object", path.display())),
                Err(e) => return Err(format!("{} is not JSON ({e})", path.display())),
            }
        } else {
            Map::new()
        };
        if got.exists && doc.get(AGY_NAME) == Some(&named) {
            return Ok(None);
        }
        doc.insert(AGY_NAME.to_owned(), named.clone());
        serde_json::to_string_pretty(&Value::Object(doc)).map(|text| Some(format!("{text}\n"))).map_err(|e| format!("encode JSON: {e}"))
    };
    let saved = if apply {
        configwrite::update(path, "json", backups, render).map(|wrote| wrote.is_some())
    } else {
        configwrite::read(path).map_err(Unsaved::Read).and_then(|got| render(&got).map(|text| text.is_some()).map_err(Unsaved::Change))
    };
    saved.map_err(|why| match why {
        Unsaved::Change(why) => why,
        Unsaved::Read(e) => format!("{} will not read: {}", path.display(), e.message),
        Unsaved::Write(e) => format!("{}: its hooks could not be written: {}", path.display(), e.message),
    })
}

/// The release's pass over agy's hooks file at each green flip: a file that already holds fleet's named hook is rendered
/// again (a hand bridge, or a line an older release wrote, converges); a file with none, or no file, is not given one: a
/// seat's start installs it. -> one line for the flip's report.
pub fn converge_agy(settings: &Map<String, Value>) -> String {
    let Some(path) = hooks_file_for(settings, "agy").map(Path::new) else {
        return format!("unnamed ({AGY_FILE_KEY} has no agy= word)");
    };
    match read_json_object(path) {
        Ok(Some(doc)) if doc.contains_key(AGY_NAME) => match ensure_agy(path, settings, true) {
            Ok(true) => format!("{} rendered", path.display()),
            Ok(false) => format!("{} current", path.display()),
            Err(why) => format!("refused ({why})"),
        },
        Ok(_) => format!("{} holds no fleet hook (no agy seat has started on it)", path.display()),
        Err(why) => format!("refused ({}: {why})", path.display()),
    }
}

/// Make codex's shared `~/.codex/hooks.json` hold fleet's rows (guarded on `FLEET_CHAT_NAME`), leaving every other
/// hook untouched, through the config writer's lock and backup. -> true when the file differed; written only when `apply`.
// writes: ~/.codex/hooks.json: at a start, and again on release flips while it holds fleet's rows; asked fleet seat start
fn ensure_codex(path: &Path, settings: &Map<String, Value>, apply: bool) -> Result<bool, String> {
    let backups = backups_dir(settings)?;
    let wrote = update_json(path, apply.then_some(backups), |doc, existed| {
        let hooks_obj = doc.entry("hooks".to_string()).or_insert_with(|| Value::Object(Map::new()))
            .as_object_mut().ok_or("hooks field is not an object")?;
        let before = hooks_obj.clone();
        fleet_rows(hooks_obj, settings, Shape::Codex)?;
        Ok(!(existed && *hooks_obj == before))
    }).map_err(|e| e.to_string())?;
    if wrote && apply { narrow(path).map_err(|e| format!("{}: {e}", path.display()))?; }
    Ok(wrote)
}

/// The release's pass over codex's shared hooks file at each green flip: if the file already holds a fleet row, render
/// it again; if absent or holding none, leave it alone (a codex seat's start installs it, as [`converge_agy`]).
pub fn converge_codex(settings: &Map<String, Value>) -> String {
    let Some(path) = hooks_file_for(settings, "codex").map(Path::new) else {
        return format!("unnamed ({AGY_FILE_KEY} has no codex= word; add `codex=~/.codex/hooks.json` to {AGY_FILE_KEY})");
    };
    match read_json_object(path) {
        Ok(Some(doc)) if !fleets(CODEX_HOOK_HOME, &doc).is_empty() => match ensure_codex(path, settings, true) {
            Ok(true) => format!("{} rendered", path.display()),
            Ok(false) => format!("{} current", path.display()),
            Err(why) => format!("refused ({why})"),
        },
        Ok(_) => format!("{} holds no fleet hook (no codex seat has started on it)", path.display()),
        Err(why) => format!("refused ({}: {why})", path.display()),
    }
}

// -- OpenCode: a plugin in the seat's own config folder ---------------------------------------------------------------

/// Fleet's plugin, in the config folder the seat's launch line gives OpenCode ([`crate::vendor_trust::opencode_config_dir`]).
pub const OPENCODE_PLUGIN: &str = "plugin/fleet.js";
/// The event its line names, by which the intake reads OpenCode's payload (fleetd-hooks adapters.rs; go/client cursor.go).
const OPENCODE_EVENT: &str = "opencode:PreToolUse";
/// The event the plugin's compaction carry asks under: the SessionStart(compact) answer every family's fold start gets.
const OPENCODE_CARRY_EVENT: &str = "opencode:SessionStart";

/// The plugin as this release renders it: the hook line and the timeout of the PreToolUse row (and the carry line and
/// timeout of the SessionStart row, asked once after each compaction), then its fixed body.
fn opencode_plugin(settings: &Map<String, Value>) -> Result<String, String> {
    let events = hook_events(settings)?;
    let row = events.iter().find(|row| row.event == "PreToolUse").ok_or_else(|| format!("{EVENTS_KEY} has no PreToolUse row"))?;
    let line = Value::from(HookLine::read(settings)?.claude(row, Some(OPENCODE_EVENT)));
    // The SessionStart row's line and timeout for the compaction carry; a table without that row leaves no carry line to ask.
    let (carry, limit_carry_s) = match events.iter().find(|row| row.event == "SessionStart") {
        Some(start) => (Value::from(HookLine::read(settings)?.claude(start, Some(OPENCODE_CARRY_EVENT))), start.timeout_s),
        None => (Value::from(""), row.timeout_s),
    };
    Ok(format!("// Fleet writes this file at each start of the seat and at each release.\nconst LINE = {line};\nconst LINE_CARRY = {carry};\nconst LIMIT_S = {};\nconst LIMIT_CARRY_S = {limit_carry_s};\n\n{}", row.timeout_s, include_str!("opencode_plugin.js")))
}

/// Make `config`, a real folder, hold the plugin as it is rendered now. -> true when the file differed; written only when
/// `apply`.
// writes: fleet's own
fn write_opencode(config: &Path, plugin: &str, apply: bool) -> Result<bool, String> {
    let path = config.join(OPENCODE_PLUGIN);
    let dir = path.parent().unwrap_or(config);
    if !apply && matches!(fs::symlink_metadata(dir), Err(e) if e.kind() == ErrorKind::NotFound) {
        return Ok(true);
    }
    crate::home::create_private_dir(dir).map_err(|e| e.to_string())?;
    if fs::canonicalize(dir).map_err(|e| format!("{}: {e}", dir.display()))? != dir {
        return Err(format!("{} leads out of the seat's own folder", dir.display()));
    }
    match read_no_follow(&path, CONFIG_MAX_BYTES, false) {
        Ok((had, _)) if had == plugin.as_bytes() => return Ok(false),
        Ok(_) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(format!("{}: {e}", path.display())),
    }
    if !apply {
        return Ok(true);
    }
    replace_atomic(&path, plugin.as_bytes(), ReplaceOptions { mode: 0o600 }).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(true)
}

/// Give an OpenCode seat about to start its plugin; nothing for any other seat.
pub(crate) fn ensure_opencode(record: &Map<String, Value>, seats_root: &Path, settings: &Map<String, Value>) -> Result<(), String> {
    if crate::vendor_trust::vendor_cli(record).as_deref() != Some("opencode") {
        return Ok(());
    }
    opencode_hooks(record, seats_root, settings, true).map(|_| ())
}

/// An OpenCode seat's plugin beside the one fleet writes now. -> whether it differed; its folder is made and the plugin written
/// only when `apply`.
fn opencode_hooks(record: &Map<String, Value>, seats_root: &Path, settings: &Map<String, Value>, apply: bool) -> Result<bool, String> {
    let plugin = opencode_plugin(settings)?;
    let global = seats_root.parent().unwrap_or(seats_root);
    let made = trimmed(record, "seat").is_some_and(|seat| {
        fs::symlink_metadata(crate::opencodestore::seat_folder(global, seats_root, seat).join("opencode/config")).is_ok()
    });
    if !apply && !made {
        return Ok(true);
    }
    let config = crate::vendor_trust::opencode_config_dir(record, seats_root).map_err(|e| e.to_string())?;
    write_opencode(&config, &plugin, apply)
}

/// The release's pass over the seats' plugins at each green flip: one that is there is rendered again, and a seat with none is
/// given none, since its start installs it (as [`converge_agy`]). OpenCode watches the file and loads a changed one. -> counts
/// for the flip's report, and each seat whose plugin was left as it is.
pub(crate) fn converge_opencode(seats_root: &Path, settings: &Map<String, Value>) -> String {
    let plugin = opencode_plugin(settings);
    let (mut current, mut written, mut left) = (0, 0, Vec::new());
    let root = fs::canonicalize(seats_root).unwrap_or_else(|_| seats_root.to_path_buf());
    for seat in fs::read_dir(&root).into_iter().flatten().flatten() {
        let config = seat.path().join("opencode/config");
        if fs::symlink_metadata(config.join(OPENCODE_PLUGIN)).is_err() {
            continue;
        }
        match plugin.as_deref().map_err(String::clone).and_then(|plugin| write_opencode(&config, plugin, true)) {
            Ok(true) => written += 1,
            Ok(false) => current += 1,
            Err(why) => left.push(format!("{}: {why}", seat.file_name().to_string_lossy())),
        }
    }
    let left = if left.is_empty() { String::new() } else { format!(" ({})", left.join("; ")) };
    format!("{current} current, {written} written{left}")
}

/// A Devin seat's `--config` file, under its folder in the seats dir.
const DEVIN_CONFIG: &str = "devin-cli/config/config.json";

/// The release's pass over the Devin seats' configs at each green flip: fleet's rows in a file that already holds
/// one are rendered again, and a file with none is left to its seat's start (as [`converge_agy`]). -> counts for
/// the flip's report, and each seat whose config was left as it is. WHY: a start was the only writer of these rows,
/// so a seat up since before a matcher change kept the old matcher until its next start.
pub(crate) fn converge_devin(seats_root: &Path, settings: &Map<String, Value>) -> String {
    let (mut current, mut written, mut left) = (0, 0, Vec::new());
    let root = fs::canonicalize(seats_root).unwrap_or_else(|_| seats_root.to_path_buf());
    for seat in fs::read_dir(&root).into_iter().flatten().flatten() {
        match render_devin(&seat.path().join(DEVIN_CONFIG), settings) {
            Ok(None) => {}
            Ok(Some(true)) => written += 1,
            Ok(Some(false)) => current += 1,
            Err(why) => left.push(format!("{}: {why}", seat.file_name().to_string_lossy())),
        }
    }
    left.sort();
    let left = if left.is_empty() { String::new() } else { format!(" ({})", left.join("; ")) };
    format!("{current} current, {written} written{left}")
}

/// Render fleet's rows again in one Devin config, through the config writer (read and changed under its lock, the displaced
/// bytes backed up; the CLI writes this file too). -> None when there is no file or it holds no row of fleet's, else
/// whether it wrote.
// writes: fleet's own
fn render_devin(path: &Path, settings: &Map<String, Value>) -> Result<Option<bool>, String> {
    let Some(doc) = read_json_object(path)? else { return Ok(None) };
    if fleets("devin-config", &doc).is_empty() {
        return Ok(None);
    }
    let dir = path.parent().unwrap_or(path);
    if fs::canonicalize(dir).map_err(|e| e.to_string())? != dir {
        return Err("its config folder leads out of the seat's own folder".to_owned());
    }
    let render = |got: &configwrite::Read| {
        let had: Value = serde_json::from_str(&got.content).map_err(|e| format!("invalid JSON: {e}"))?;
        let mut doc = had.clone();
        let hooks = doc.get_mut("hooks").and_then(Value::as_object_mut).ok_or("hooks field is not an object")?;
        fleet_rows(hooks, settings, Shape::Devin)?;
        if doc == had {
            return Ok(None);
        }
        serde_json::to_string_pretty(&doc).map(Some).map_err(|e| format!("encode JSON: {e}"))
    };
    configwrite::update(path, "json", backups_dir(settings)?, render).map(|wrote| Some(wrote.is_some())).map_err(|why| match why {
        Unsaved::Change(why) => why,
        Unsaved::Read(e) | Unsaved::Write(e) => e.message,
    })
}

fn is_fleet(hook: &Value) -> bool {
    hook.get("command").and_then(Value::as_str).is_some_and(|command| is_fleet_command(command) || is_retired_fleet_command(command))
}

pub fn is_retired_fleet_command(command: &str) -> bool {
    python(concat!(
        r"^(?:[A-Za-z_][A-Za-z0-9_]*=\S+ )*(?:exec )?(?:'?\S*/bin/fleet-hook'?(?:\s|$)",
        r"|(?:/usr/bin/env )?\S*python[0-9.]*\s+(?:-\S+\s+)*'?\S*(?:/bin/fleet'?\s+hooks|/fleetd/hooks/\S+\.py'?)(?:\s|$))"
    )).is_ok_and(|rx| rx.is_match(command))
}

fn is_fleet_command(command: &str) -> bool {
    command.starts_with(MARK)
        || python(r"^(?:[A-Za-z_][A-Za-z0-9_]*=\S+ )*(?:exec )?(?:\S*/bin/fleetc-hook'?\s+)?\S*/bin/fleetc'?\s+(?:hook|agents)(?:\s|$)")
            .is_ok_and(|rx| rx.is_match(command))
}

/// Whether a hook is one of the agent bridge's rows ([`AGENT_BRIDGE_KEY`]): fleet's own
/// command like every event row, but the `agents` verb rather than `hook`, so
/// [`place_agent_rows`] and the seats-page diff keep the two families apart.
fn is_agent_hook(hook: &Value) -> bool {
    hook.get("command")
        .and_then(Value::as_str)
        .is_some_and(|command| is_fleet_command(command) && command.contains(AGENT_VERB))
}

/// Whether the agent bridge is on: on unless [`AGENT_BRIDGE_KEY`] says false, read the
/// way [`SMALL_CLIENT_KEY`] is (the setting, else the shipped default).
fn agent_bridge_on(settings: &Map<String, Value>) -> bool {
    settings.get(AGENT_BRIDGE_KEY).or_else(|| crate::duty::shipped_defaults().get(AGENT_BRIDGE_KEY)) != Some(&Value::Bool(false))
}

fn agent_rows(settings: &Map<String, Value>, shape: Shape) -> Result<BTreeMap<String, Vec<Value>>, String> {
    let mut rows = BTreeMap::new();
    if shape != Shape::Claude || !agent_bridge_on(settings) {
        return Ok(rows);
    }
    let line = HookLine::read(settings)?;
    let events = hook_events(settings)?;
    let event = "PostToolUse";
    // The bridge asks only about a tool [`EVENTS_KEY`]'s own row for the event asks about.
    let asked = |tool: &&str| events.iter().any(|row| row.event == event
        && row.matcher.as_deref().is_none_or(|m| m == "*" || python(m).is_ok_and(|rx| rx.is_match(tool))));
    let tools: Vec<&str> = ["SendMessage", "ListAgents"].into_iter().filter(asked).collect();
    if !tools.is_empty() {
        let command = format!("{CLIENT_ENV} {} agents || true", line.live);
        let group = json!({
            "matcher": tools.join("|"),
            "hooks": [{"type": "command", "command": command, "timeout": 30}],
        });
        rows.insert(event.to_owned(), vec![group]);
    }
    Ok(rows)
}

/// [`place_rows`]' sibling for the agent-bridge rows: the same splice, but only hooks
/// [`is_agent_hook`] counts, so the event rows and the bridge rows never evict each
/// other. With the setting off `rows` is empty and this only takes the bridge's rows
/// out (a release pass that ran [`place_rows`] first has already taken them, as fleet's).
fn place_agent_rows(hooks_obj: &mut Map<String, Value>, rows: BTreeMap<String, Vec<Value>>) {
    place_groups(hooks_obj, rows, is_agent_hook);
}

/// The splice both row families share: drop every hook `ours` takes from each group,
/// extend with the event's wanted groups where its first fleet group stood (else the
/// group stays), then append each event's leftover wanted groups. `ours` is the family
/// predicate — [`is_fleet`] for the event rows, [`is_agent_hook`] for the bridge's.
fn place_groups(hooks_obj: &mut Map<String, Value>, mut want: BTreeMap<String, Vec<Value>>, ours: impl Fn(&Value) -> bool) {
    for (event, groups) in hooks_obj.iter_mut().filter_map(|(event, groups)| Some((event, groups.as_array_mut()?))) {
        for mut group in std::mem::take(groups) {
            let Some(members) = group.get_mut("hooks").and_then(Value::as_array_mut) else {
                groups.push(group);
                continue;
            };
            let before = members.len();
            members.retain(|hook| !ours(hook));
            let fleets = before - members.len();
            if fleets > 0 {
                if let Some(wanted) = want.remove(event) {
                    groups.extend(wanted);
                }
            }
            if members.len() > 0 || fleets == 0 {
                groups.push(group);
            }
        }
    }
    for (event, wanted) in want {
        // Beside the event's other rows (Orca's); a value that is no list is replaced.
        match hooks_obj.get_mut(&event).and_then(Value::as_array_mut) {
            Some(groups) => groups.extend(wanted),
            None => {
                hooks_obj.insert(event, Value::Array(wanted));
            }
        }
    }
    hooks_obj.retain(|_, groups| groups.as_array().is_none_or(|g| !g.is_empty()));
}

fn fleet_rows(hooks_obj: &mut Map<String, Value>, settings: &Map<String, Value>, shape: Shape) -> Result<(), String> {
    place_rows(hooks_obj, wanted_rows(settings, shape)?);
    if shape == Shape::Claude {
        place_agent_rows(hooks_obj, agent_rows(settings, shape)?);
    }
    Ok(())
}

/// Whether fleet's rows of one hooks object already run the small client.
fn runs_small_client(hooks: &Map<String, Value>) -> bool {
    let runs_it = |hook: &Value| hook.get("command").and_then(Value::as_str).is_some_and(|c| is_fleet_command(c) && c.contains("/bin/fleetc-hook "));
    !handlers(Some(&Value::Object(hooks.clone())), runs_it).is_empty()
}

/// The settings a file's rows are rendered by anywhere but at a seat's start. A seat that runs now reads its file at once,
/// so only a start brings it the small client: a file that runs it keeps it (the setting off takes it out here too), and
/// one that does not is not given it.
fn as_it_runs(settings: &Map<String, Value>, hooks: &Map<String, Value>) -> Map<String, Value> {
    let mut by = settings.clone();
    if !runs_small_client(hooks) {
        by.insert(SMALL_CLIENT_KEY.to_owned(), Value::Bool(false));
    }
    by
}

/// The row fleet wants for each event fleetd answers, in one CLI's shape.
fn wanted_rows(settings: &Map<String, Value>, shape: Shape) -> Result<Map<String, Value>, String> {
    let line = HookLine::read(settings)?;
    let hide_output = shape == Shape::Devin && settings.get(DEVIN_SHOW_OUTPUT_KEY) != Some(&Value::Bool(true));
    let waits = shape == Shape::Claude
        && settings.get(crate::wake::waiters::HOOK_WAIT_KEY).and_then(Value::as_array).is_some_and(|agents| !agents.is_empty());
    let mut rows = Map::new();
    for asked in hook_events(settings)? {
        let event = &asked.event;
        if shape == Shape::Devin && !DEVIN_EVENTS.contains(&event.as_str()) {
            continue;
        }
        if shape == Shape::Codex && !CODEX_EVENTS.contains(&event.as_str()) {
            continue;
        }
        let mut row = Map::new();
        if let Some(matcher) = &asked.matcher {
            let tools = match shape {
                Shape::Claude => GROK_TOOLS.to_vec(),
                Shape::Devin => [DEVIN_TOOLS, &[(DEVIN_SPAWN, "Agent")]].concat(),
                Shape::Codex => CODEX_TOOLS.to_vec(),
            };
            row.insert("matcher".to_owned(), json!(with_vendor_names(matcher, &tools)?));
        }
        let command = match shape {
            Shape::Codex => line.codex(&asked),
            Shape::Devin => line.claude(&asked, Some(&format!("{DEVIN_PREFIX}{event}"))),
            Shape::Claude => line.claude(&asked, None),
        };
        let mut hook = json!({"type": "command", "command": command, "timeout": asked.timeout_s});
        if hide_output {
            hook["show_output"] = Value::Bool(false);
        }
        let mut hooks = vec![hook];
        if waits && WAIT_EVENTS.contains(&event.as_str()) {
            hooks.push(line.waits());
        }
        row.insert("hooks".to_owned(), Value::Array(hooks));
        rows.insert(asked.event, Value::Object(row));
    }
    Ok(rows)
}

fn place_rows(hooks_obj: &mut Map<String, Value>, rows: Map<String, Value>) {
    let want = rows.into_iter().map(|(event, row)| (event, vec![row])).collect();
    place_groups(hooks_obj, want, is_fleet);
}

/// How a hook file differs from what the writer would leave, in plain words. All empty: it would be left as it is.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Differences {
    /// No row of fleet's at all (a retired client's row is none): fleet is asked nothing.
    pub no_row: bool,
    /// An event or a tool fleet is never asked about.
    pub unasked: Vec<String>,
    /// Another command text, a time limit, a grouping, a row fleet does not write: it is asked all the same.
    pub other: Vec<String>,
}

/// What fleet would write now into each kind of hook file, worked out once: [`fleet_rows`]' rows for a Claude
/// settings file and for a Devin config, [`agy_hooks`] for agy's file, and OpenCode's plugin. The seats page
/// compares a seat's file with it. WHY: the page's hooks badge was green as soon as one command named fleet's
/// client, so 71 of 109 homes whose rows never asked fleet about `Read` read green for four days. The rows here
/// come from the functions that write the files, so the page says a file is current only when the writer would
/// leave it as it is.
#[derive(Debug, Clone)]
pub struct HookRows {
    claude: Result<Map<String, Value>, String>,
    /// Claude's rows for a file that does not run the small client ([`as_it_runs`]).
    claude_plain: Result<Map<String, Value>, String>,
    /// The agent bridge's rows ([`agent_rows`]), the same for both Claude spellings.
    agents: Result<BTreeMap<String, Vec<Value>>, String>,
    devin: Result<Map<String, Value>, String>,
    codex: Result<Map<String, Value>, String>,
    agy: Result<Map<String, Value>, String>,
    opencode: Result<String, String>,
    devin_mcps: usize,
}

impl HookRows {
    pub fn read(settings: &Map<String, Value>) -> Self {
        Self {
            claude: wanted_rows(settings, Shape::Claude),
            claude_plain: wanted_rows(&as_it_runs(settings, &Map::new()), Shape::Claude),
            agents: agent_rows(settings, Shape::Claude),
            devin: wanted_rows(settings, Shape::Devin),
            codex: wanted_rows(settings, Shape::Codex),
            agy: agy_hooks(settings),
            opencode: opencode_plugin(settings),
            devin_mcps: parse_devin_mcp_servers(settings).map_or(1, |s| s.len()),
        }
    }

    /// Whether this estate gives Devin seats any MCP server ([`DEVIN_MCP_KEY`]). Words that do not parse count as some.
    pub fn gives_devin_mcps(&self) -> bool {
        self.devin_mcps > 0
    }

    /// An OpenCode seat's [`OPENCODE_PLUGIN`], whole, or why fleet cannot render it.
    pub fn opencode(&self) -> Result<&str, &str> {
        self.opencode.as_deref().map_err(String::as_str)
    }

    /// The rows of the estate whose global dir this is, by the settings its writers read (a kept read of the settings file).
    pub fn of_estate(global_dir: &Path) -> Self {
        Self::read(&crate::duty::hook_settings(global_dir))
    }

    /// `doc`, a whole hook file of the kind `hook_home` names ([`crate::recipe`]), as the writer would leave it.
    /// None for a kind fleet writes no rows into.
    pub fn written(&self, hook_home: &str, doc: &Map<String, Value>) -> Option<Result<Map<String, Value>, String>> {
        let runs = doc.get("hooks").and_then(Value::as_object).is_some_and(runs_small_client);
        let rows = match hook_home {
            "claude-settings" if runs => &self.claude,
            "claude-settings" => &self.claude_plain,
            "devin-config" => &self.devin,
            CODEX_HOOK_HOME => &self.codex,
            AGY_HOOK_HOME => &self.agy,
            _ => return None,
        };
        Some(rows.clone().and_then(|rows| {
            let mut doc = doc.clone();
            if hook_home == AGY_HOOK_HOME {
                doc.insert(AGY_NAME.to_owned(), Value::Object(rows));
                return Ok(doc);
            }
            let hooks = doc.entry("hooks".to_owned()).or_insert_with(|| Value::Object(Map::new()));
            let hooks = hooks.as_object_mut().ok_or("hooks field is not an object")?;
            place_rows(hooks, rows);
            if hook_home == "claude-settings" {
                place_agent_rows(hooks, self.agents.clone().unwrap_or_default());
            }
            Ok(doc)
        }))
    }

    /// Each way `doc` differs from what the writer would leave, by kind ([`Differences`]). None as in [`HookRows::written`].
    pub fn differences(&self, hook_home: &str, doc: &Map<String, Value>) -> Option<Result<Differences, String>> {
        let written = match self.written(hook_home, doc)? {
            Ok(written) => written,
            Err(why) => return Some(Err(why)),
        };
        if written == *doc {
            return Some(Ok(Differences::default()));
        }
        let (mut had, wants) = (fleets(hook_home, doc), fleets(hook_home, &written));
        had.retain(|h| !h.hook.get("command").and_then(Value::as_str).is_some_and(is_retired_fleet_command));
        if had.is_empty() && !wants.is_empty() {
            return Some(Ok(Differences { no_row: true, ..Differences::default() }));
        }
        let (mut unasked, mut other) = (Vec::new(), Vec::new());
        for want in &wants {
            // Pair each wanted row with the one had row of its own family: the event rows, the hook's wait and
            // the agent bridge's rows share an event name but never each other.
            let of_event: Vec<&Handler> = had.iter().filter(|h| h.family() == want.family()).collect();
            let event = &if want.waits() { format!("{} wait", want.event) } else { want.event.clone() };
            let [had] = of_event[..] else {
                if of_event.is_empty() {
                    if had.iter().any(|h| h.event == want.event) {
                        unasked.push(format!("no {event} row for {}", want.matcher.unwrap_or("*")));
                    } else {
                        unasked.push(format!("no {event} row"));
                    }
                } else {
                    other.push(format!("{} {event} rows of fleet's, not one", of_event.len()));
                }
                continue;
            };
            if had.matcher != want.matcher {
                match tools_not_asked(had.matcher, want.matcher) {
                    tools if tools.is_empty() => other.push(format!("{event} asks about other tools than fleet's row does")),
                    tools => unasked.push(format!("{event} does not ask about {}", named(&tools))),
                }
            }
            let (had, want) = (had.hook, want.hook);
            if had.get("command") != want.get("command") {
                other.push(format!("{event} runs another command than fleet writes now"));
            }
            if had.get("timeout") != want.get("timeout") {
                let seconds = |hook: &Value| hook.get("timeout").map_or("no limit".to_owned(), |t| format!("{t} s"));
                other.push(format!("{event} may take {}, not {}", seconds(had), seconds(want)));
            }
            if had.get("show_output") != want.get("show_output") {
                other.push(format!("{event} shows its output where fleet's row says otherwise"));
            }
        }
        for had in had.iter().filter(|had| !wants.iter().any(|want| want.family() == had.family())) {
            other.push(format!("a {} row fleet does not write", had.event));
        }
        if unasked.is_empty() && other.is_empty() {
            other.push("fleet's rows are grouped another way than fleet writes them".to_owned());
        }
        Some(Ok(Differences { no_row: false, unasked, other }))
    }
}

/// One hook command of a file: its event, its group's matcher, and the hook itself.
struct Handler<'a> {
    event: &'a String,
    matcher: Option<&'a str>,
    hook: &'a Value,
}

impl Handler<'_> {
    /// Fleet's own wait ([`HookLine::waits`]), not a question to fleet.
    fn waits(&self) -> bool {
        self.hook.get("asyncRewake") == Some(&Value::Bool(true))
    }

    /// What fleet writes once in a file: an event's own row, its wait, or the agent bridge's.
    fn family(&self) -> (&str, bool, bool) {
        (self.event, self.waits(), is_agent_hook(self.hook))
    }
}

/// Fleet's own hooks in a file of the kind `hook_home` names.
fn fleets<'a>(hook_home: &str, doc: &'a Map<String, Value>) -> Vec<Handler<'a>> {
    if hook_home == AGY_HOOK_HOME {
        handlers(doc.get(AGY_NAME), |_| true)
    } else {
        handlers(doc.get("hooks"), is_fleet)
    }
}

/// Every hook of one event map that `ours` takes: Claude's `{matcher, hooks: [...]}` groups and agy's bare handlers.
fn handlers(events: Option<&Value>, ours: impl Fn(&Value) -> bool) -> Vec<Handler<'_>> {
    let mut out = Vec::new();
    for (event, groups) in events.and_then(Value::as_object).into_iter().flatten() {
        for group in groups.as_array().into_iter().flatten() {
            let matcher = group.get("matcher").and_then(Value::as_str);
            let hooks = group.get("hooks").and_then(Value::as_array).map_or(std::slice::from_ref(group), Vec::as_slice);
            out.extend(hooks.iter().filter(|hook| ours(hook)).map(|hook| Handler { event, matcher, hook }));
        }
    }
    out
}

/// The tools `want` names that a row with the matcher `had` does not fire for.
fn tools_not_asked(had: Option<&str>, want: Option<&str>) -> Vec<String> {
    let all = |matcher: Option<&str>| matcher.is_none_or(|m| m.is_empty() || m == "*" || m == ".*");
    if all(had) {
        return Vec::new();
    }
    if all(want) {
        return vec!["every tool".to_owned()];
    }
    let fires = had.and_then(|had| python(had).ok());
    want.unwrap_or_default().split('|').map(|name| name.trim_start_matches('^').trim_end_matches('$'))
        .filter(|name| fires.as_ref().is_none_or(|fires| !fires.is_match(name))).map(str::to_owned).collect()
}

/// The first few names, and how many more there are.
fn named(names: &[String]) -> String {
    const SHOWN: usize = 4;
    let shown = names[..names.len().min(SHOWN)].join(", ");
    if names.len() > SHOWN { format!("{shown} and {} more", names.len() - SHOWN) } else { shown }
}

pub const HOOK_HOMES_KEY: &str = "door.hook_homes";

/// What one pass over the hook homes did ([`converge_homes`]): the settings files it rewrote, how many it found already
/// converged, how many homes hold no settings.json, and each file it would not touch, with why.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct HomesApplied {
    pub rewritten: Vec<PathBuf>,
    pub unchanged: usize,
    pub absent: usize,
    pub refused: Vec<String>,
}

impl HomesApplied {
    /// One line for the caller's report: counts, then each refusal by its file.
    pub fn line(&self) -> String {
        let mut out = format!("{} rewritten, {} unchanged, {} without settings.json", self.rewritten.len(), self.unchanged, self.absent);
        if !self.refused.is_empty() {
            out.push_str(&format!(", {} refused ({})", self.refused.len(), self.refused.join("; ")));
        }
        out
    }
}

pub fn converge_homes(homes: &[PathBuf], settings: &Map<String, Value>) -> HomesApplied {
    let empty = std::collections::BTreeSet::new();
    converge_homes_with_code_mode(homes, settings, &empty, &empty, Path::new(""))
}

/// Setting naming the Claude Code config homes fleet renders seatconfig settings into (`seatconfig.claude_homes`).
pub const CLAUDE_HOMES_KEY: &str = "seatconfig.claude_homes";
/// Setting naming the seats whose Claude Code config home receives experimental code mode (`seatconfig.code_mode_seats`).
pub const CODE_MODE_SEATS_KEY: &str = "seatconfig.code_mode_seats";
pub const CODE_MODE_ENV: &str = "CLAUDE_CODE_EXPERIMENTAL_CODE_MODE";

pub(crate) fn with_code_mode(doc: &mut Map<String, Value>, on: bool) -> Result<bool, String> {
    match doc.get_mut("env") {
        None => {
            if !on {
                return Ok(false);
            }
            let mut env = Map::new();
            env.insert(CODE_MODE_ENV.to_owned(), Value::String("1".to_owned()));
            doc.insert("env".to_owned(), Value::Object(env));
            Ok(true)
        }
        Some(Value::Object(env)) => {
            if on {
                if env.get(CODE_MODE_ENV).and_then(Value::as_str) == Some("1") {
                    return Ok(false);
                }
                env.insert(CODE_MODE_ENV.to_owned(), Value::String("1".to_owned()));
                Ok(true)
            } else {
                Ok(env.remove(CODE_MODE_ENV).is_some())
            }
        }
        Some(_) => Err("its env is not an object: its code mode is left as it is".to_owned()),
    }
}

/// Converge `env.CLAUDE_CODE_EXPERIMENTAL_CODE_MODE` on one Claude home's `settings.json`; without `backups`, asks what
/// it would refuse without writing.
/// Returns `Ok(true)` when rewritten (or would rewrite), `Ok(false)` when unchanged (or absent when `!create_if_absent`).
// writes: <claude home>/settings.json; named door.hook_homes
pub(crate) fn converge_code_mode_file(home: &Path, on: bool, create_if_absent: bool, backups: Option<&Path>) -> Result<bool, String> {
    update_json(&home.join("settings.json"), backups, |doc, existed| {
        if existed || (create_if_absent && on) { with_code_mode(doc, on) } else { Ok(false) }
    }).map_err(|e| e.to_string())
}

/// Converge every listed hook home's `settings.json` on fleet's hook rows and, for homes in `claude_homes` outside
/// `proxy_root`, on `env.CLAUDE_CODE_EXPERIMENTAL_CODE_MODE` (`"1"` when in `opted_homes`, removed otherwise).
/// Any home in `claude_homes` outside `proxy_root` not already in `homes` also has its code-mode word converged.
// writes: <claude home>/settings.json; named door.hook_homes
pub(crate) fn converge_homes_with_code_mode(
    homes: &[PathBuf],
    settings: &Map<String, Value>,
    claude_homes: &std::collections::BTreeSet<PathBuf>,
    opted_homes: &std::collections::BTreeSet<PathBuf>,
    proxy_root: &Path,
) -> HomesApplied {
    let mut out = HomesApplied::default();
    let mut seen: std::collections::BTreeSet<PathBuf> = std::collections::BTreeSet::new();
    let is_proxy = |real: &Path| !proxy_root.as_os_str().is_empty() && real.starts_with(proxy_root);
    let listed = homes.iter().map(|home| (home, true)).chain(claude_homes.iter().map(|home| (home, false)));
    for (home, hooked) in listed {
        let real = fs::canonicalize(home).unwrap_or_else(|_| home.clone());
        if !hooked && (seen.contains(&real) || is_proxy(&real)) {
            continue;
        }
        let coded = claude_homes.contains(&real) && !is_proxy(&real);
        let path = home.join("settings.json");
        let mut absent = false;
        let done = backups_dir(settings).and_then(|backups| update_json(&path, Some(backups), |doc, existed| {
            absent = !existed;
            if absent { return Ok(false); }
            let mut changed = false;
            if hooked {
                let hooks_obj = doc.entry("hooks".to_string()).or_insert_with(|| Value::Object(Map::new()))
                    .as_object_mut().ok_or("hooks field is not an object")?;
                let before = hooks_obj.clone();
                fleet_rows(hooks_obj, &as_it_runs(settings, &before), Shape::Claude)?;
                changed = *hooks_obj != before;
                changed |= place_statusline(doc, settings, home);
            }
            if coded || !hooked { changed |= with_code_mode(doc, opted_homes.contains(&real))?; }
            Ok(changed)
        }).map_err(|e| e.to_string()));
        match done {
            Ok(true) => out.rewritten.push(path),
            Ok(false) if absent => out.absent += 1,
            Ok(false) => out.unchanged += 1,
            Err(why) => out.refused.push(format!("{}: {why}", path.display())),
        }
        if hooked { seen.insert(real); }
    }
    out
}

/// Parse `seats.devin_mcp_servers` `<server>=<https url>` words; any malformed word refuses.
pub fn parse_devin_mcp_servers(settings: &Map<String, Value>) -> Result<Vec<(String, String)>, String> {
    let Some(raw) = settings.get(DEVIN_MCP_KEY) else { return Ok(Vec::new()) };
    let words = raw.as_array().ok_or_else(|| format!("{DEVIN_MCP_KEY} must be a list of `<server>=<https url>` words"))?;
    let mut out: Vec<(String, String)> = Vec::new();
    for item in words {
        let word = item.as_str().ok_or_else(|| format!("{DEVIN_MCP_KEY} word {item} is not `<server>=<https url>`"))?;
        let Some((name_raw, url_raw)) = word.split_once('=') else {
            return Err(format!("{DEVIN_MCP_KEY} word {word:?} is not `<server>=<https url>`"));
        };
        let (name, url) = (name_raw.trim(), url_raw.trim());
        let name_ok = !name.is_empty() && !matches!(name, "." | "..")
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'));
        let host = url.strip_prefix("https://").unwrap_or("");
        let url_ok = !host.is_empty() && !host.starts_with('/') && !url.chars().any(char::is_whitespace);
        if !name_ok || !url_ok {
            return Err(format!("{DEVIN_MCP_KEY} word {word:?} is not `<server>=<https url>`"));
        }
        if let Some(slot) = out.iter_mut().find(|(k, _)| k == name) {
            slot.1 = url.to_string();
        } else {
            out.push((name.to_string(), url.to_string()));
        }
    }
    Ok(out)
}

/// True when `path` is a nonempty, private (`0600`), owned regular file; false when absent or empty.
fn header_present(path: &Path) -> Result<bool, String> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(format!("MCP header file {} could not be read safely ({e})", path.display())),
    };
    if !meta.file_type().is_file() || meta.uid() != effective_uid() || (meta.mode() & 0o077) != 0 {
        return Err(format!("MCP header file {} is not a private owned regular file", path.display()));
    }
    Ok(meta.len() > 0)
}

fn is_fleet_mcp(entry: &Value, header: &str) -> bool {
    let Some(obj) = entry.as_object() else { return false };
    if obj.get("command").and_then(Value::as_str) != Some("npx") { return false; }
    let Some(args) = obj.get("args").and_then(Value::as_array) else { return false };
    let n = args.len();
    n >= 2 && args.iter().any(|a| a.as_str() == Some("mcp-remote"))
        && args[n - 2].as_str() == Some("--header-file")
        && args[n - 1].as_str() == Some(header)
}

/// Render `<config_dir>/mcp_config.json` stdio `--header-file` entries for every configured Devin MCP
/// server whose private header file is minted. Returns `Ok(true)` if they differed (written only when `apply`), `Ok(false)` if unchanged.
// writes: <devin home>/mcp_config.json; named seats.devin_mcp_servers
fn ensure_devin_mcp(config_dir: &Path, settings: &Map<String, Value>, apply: bool) -> Result<bool, String> {
    let servers = parse_devin_mcp_servers(settings)?;
    if servers.is_empty() { return Ok(false); }
    let path = config_dir.join("mcp_config.json");
    update_json(&path, apply.then_some(backups_dir(settings)?), |doc, existed| {
        let listed = match doc.get("mcpServers") {
            None => Map::new(),
            Some(Value::Object(map)) => map.clone(),
            Some(_) => return Err("its mcpServers value is not an object".to_owned()),
        };
        let mut out = listed.clone();
        for (name, url) in &servers {
            let header_path = config_dir.join(format!("{name}.headers"));
            let header = header_path.to_string_lossy().into_owned();
            let entry = json!({"command": "npx", "args": ["-y", "mcp-remote", url, "--header-file", header]});
            let existing = out.get(name);
            if header_present(&header_path)? {
                if existing == Some(&entry) || existing.is_some_and(|e| !is_fleet_mcp(e, &header)) { continue; }
                out.insert(name.clone(), entry);
            } else if existing.is_some_and(|e| is_fleet_mcp(e, &header)) {
                out.remove(name);
            }
        }
        if (existed && out == listed) || (!existed && out.is_empty()) { return Ok(false); }
        if out.is_empty() { doc.remove("mcpServers"); } else { doc.insert("mcpServers".to_string(), Value::Object(out)); }
        Ok(true)
    }).map_err(|e| format!("{}: {e}", path.display()))
}

#[cfg(test)]
mod hardening_audit_tests {
    use super::*;

    /// `fleet seat start --dry-run` refuses before it prints when the seat's program declares no hook home (`require_prompt_hook`).
    #[test]
    fn grok_start_dry_run_sees_a_claude_settings_prompt_hook() {
        let grok = crate::recipe::row_named("grok").expect("grok row");
        assert_eq!(grok.hooks, Some("claude-settings"));
        assert!(grok.hookless(), "declaring the hook home does not make a grok seat wake itself");
        let mut record = Map::new();
        record.insert("harness".into(), json!(crate::recipe::VENDOR_CLI));
        record.insert("cli".into(), json!("grok"));
        let program = require_prompt_hook("seat-x-grok", &record)
            .expect("start --dry-run's prompt-hook check");
        assert_eq!(program.name, "grok");
        assert_eq!(program.hooks, Some("claude-settings"));
    }

    /// `fleet seat start --dry-run` refuses before it prints when the seat's program declares no hook home
    /// (`require_prompt_hook`). OpenCode 2 runs no hook command of its own: fleet's plugin in the seat's own
    /// config folder (`plugin/fleet.js`, [`ensure_opencode`]) holds each tool call before it runs, so the
    /// catalog names that home `opencode-plugin`. The wake stays the pane, and the rules ride the seat guide.
    #[test]
    fn opencode_start_dry_run_sees_its_plugin_hook_home() {
        let opencode = crate::recipe::row_named("opencode").expect("opencode row");
        assert_eq!(opencode.hooks, Some("opencode-plugin"));
        assert!(opencode.hookless(), "declaring the hook home does not make an opencode seat wake itself");
        let mut record = Map::new();
        record.insert("harness".into(), json!(crate::recipe::VENDOR_CLI));
        record.insert("cli".into(), json!("opencode"));
        let program = require_prompt_hook("seat-x-opencode", &record)
            .expect("start --dry-run's prompt-hook check");
        assert_eq!(program.name, "opencode");
        assert_eq!(program.hooks, Some("opencode-plugin"));
    }


    /// A claude-settings home with no hooks gets fleet's real hook set, never the dead stub
    /// `fleet hook UserPromptSubmit` ("unknown command hook"). Each Claude event runs `<live>/bin/fleetc hook --event EVENT`
    /// (with `fleetc-hook` ahead on per-tool-call events), and a hook already present is kept, never doubled.
    #[test]
    fn a_claude_settings_home_gets_the_real_hook_set_and_keeps_what_is_there() {
        let dir = std::env::temp_dir().join(format!("sav-hooks-{}-{}", std::process::id(), line!()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("settings.json");
        let mut settings = Map::new();
        settings.insert(BACKUPS_KEY.into(), json!(dir.join("backups")));
        settings.insert("release.follow.hook_sock".into(), json!("/run/fleetd-seat.sock"));
        settings.insert("release.follow.estate_root".into(), json!("/estate"));
        settings.insert("seats.artifact_root".into(), json!("/artifacts"));
        let mut record = Map::new();
        record.insert("harness".into(), json!(crate::recipe::VENDOR_CLI));
        record.insert("cli".into(), json!("grok"));
        record.insert("config_home".into(), json!(dir.to_str().unwrap()));
        ensure_for_seat("fleet-main-grok", &record, &dir, &settings).expect("install");
        let doc: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        let hooks = doc["hooks"].as_object().expect("hooks");
        for ev in ["UserPromptSubmit", "PreToolUse", "PostToolUse", "Stop", "SessionStart", "PreCompact"] {
            let row = hooks.get(ev).unwrap_or_else(|| panic!("{ev} is installed: {doc}"));
            let cmd = row[0]["hooks"][0]["command"].as_str().unwrap();
            assert!(is_fleet_command(cmd), "{ev}: {cmd}");
            assert!(cmd.contains(&format!("/bin/fleetc hook --event {ev}")), "{ev}: {cmd}");
            assert!(cmd.contains("/run/fleetd-seat.sock"), "{ev}: {cmd}");
            assert!(!cmd.contains("fleet hook UserPromptSubmit"), "{ev}: the dead stub: {cmd}");
            assert!(row[0]["hooks"][0]["timeout"].is_number(), "{ev} carries its timeout");
        }
        // Custom non-default sock/pins paths are passed as explicit flags; default timings stay inside fleetc.
        let ups = hooks["UserPromptSubmit"][0]["hooks"][0]["command"].as_str().unwrap();
        assert_eq!(ups, "/estate/live/bin/fleetc hook --event UserPromptSubmit --sock /run/fleetd-seat.sock --pins /artifacts/front-seats");
        assert_eq!(hooks["UserPromptSubmit"][0]["hooks"][0]["timeout"], json!(15));
        let pre = hooks["PreToolUse"][0]["matcher"].as_str().unwrap();
        assert_eq!(pre, ".*", "a tool no row names is a call no guard is asked about");
        assert_eq!(hooks["PostToolUse"][0]["matcher"], json!("*"));
        // A second install changes nothing: each event keeps one row, and its command is not doubled.
        ensure_for_seat("fleet-main-grok", &record, &dir, &settings).expect("reinstall");
        let doc2: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        for (ev, rows) in doc2["hooks"].as_object().unwrap() {
            let event_rows: Vec<&Value> = rows
                .as_array()
                .unwrap()
                .iter()
                .filter(|group| {
                    group["hooks"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .any(|hook| hook["command"].as_str().is_some_and(|cmd| cmd.contains("/bin/fleetc hook")))
                })
                .collect();
            assert_eq!(event_rows.len(), 1, "{ev} is doubled: {rows}");
            let cmd = event_rows[0]["hooks"][0]["command"].as_str().unwrap();
            // Live client once, and once more behind the small client on a per-call row.
            let lines = if SMALL_CLIENT_EVENTS.contains(&ev.as_str()) { 2 } else { 1 };
            assert_eq!(cmd.matches("/bin/fleetc hook").count(), lines, "{ev}'s command is doubled: {cmd}");
        }
        // The bridge's one row, and none where a post could go out beside another hook's refusal.
        for (ev, wanted) in [("PreToolUse", false), ("PostToolUse", true)] {
            let bridged = doc2["hooks"][ev]
                .as_array()
                .unwrap()
                .iter()
                .any(|group| {
                    group["matcher"].as_str() == Some("SendMessage|ListAgents")
                        && group["hooks"].as_array().into_iter().flatten().any(|hook| {
                            hook["command"].as_str().is_some_and(|cmd| cmd.contains("bin/fleetc agents"))
                        })
                });
            assert_eq!(bridged, wanted, "{ev}: {}", doc2["hooks"][ev]);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_small_client_enters_at_a_start_and_leaves_with_the_setting() {
        let dir = std::env::temp_dir().join(format!("sav-hooks-{}-{}", std::process::id(), line!()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut settings = Map::new();
        settings.insert(BACKUPS_KEY.into(), json!(dir.join("backups")));
        settings.insert(HOOK_SOCK_KEY.into(), json!("/run/fleetd-seat.sock"));
        settings.insert(ESTATE_ROOT_KEY.into(), json!("/estate"));
        settings.insert(ARTIFACT_ROOT_KEY.into(), json!("/artifacts"));
        let mut off = settings.clone();
        off.insert(SMALL_CLIENT_KEY.into(), json!(false));
        let command = |rows: &Map<String, Value>, event: &str| rows[event]["hooks"][0]["command"].as_str().unwrap().to_owned();
        let on = wanted_rows(&settings, Shape::Claude).unwrap();
        let old = wanted_rows(&off, Shape::Claude).unwrap();
        for event in SMALL_CLIENT_EVENTS {
            let line = command(&on, event);
            assert!(line.contains("if [ -x /estate/live/bin/fleetc-hook ]; then "), "{line}");
            assert!(line.contains(&format!(" exec /estate/live/bin/fleetc-hook /estate/live/bin/fleetc hook --event {event} ")), "{line}");
            assert!(!command(&old, event).contains("fleetc-hook"), "off is the client's own line");
        }
        assert_eq!(command(&on, "UserPromptSubmit"), command(&old, "UserPromptSubmit"));
        for shape in [Shape::Devin, Shape::Codex] {
            assert!(!serde_json::to_string(&wanted_rows(&settings, shape).unwrap()).unwrap().contains("fleetc-hook"));
        }
        assert!(is_fleet_command("A=1 exec /e/bin/fleetc-hook /e/bin/fleetc hook --sock /s"));
        let path = dir.join("settings.json");
        let pre = || fs::read_to_string(&path).unwrap().matches("/bin/fleetc-hook ").count();
        fs::write(&path, serde_json::to_vec(&json!({"hooks": old})).unwrap()).unwrap();
        converge_homes(std::slice::from_ref(&dir), &settings);
        assert_eq!(pre(), 0, "a running seat keeps its line across a release");
        let mut record = Map::new();
        record.insert("harness".into(), json!(crate::recipe::CLAUDE_NATIVE));
        record.insert("config_home".into(), json!(dir.to_str().unwrap()));
        // Only a start brings it: the dot's mend and a rerender render the file as it runs, and call it current.
        seat_hooks("seat-a", &record, &dir, &dir, &settings, true).expect("mend");
        assert_eq!(pre(), 0, "a mend is no start");
        let doc: Map<String, Value> = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let differs = HookRows::read(&settings).differences("claude-settings", &doc).unwrap().unwrap();
        assert_eq!(differs, Differences::default(), "a seat that runs the old line is not stale");
        ensure_for_seat("seat-a", &record, &dir, &settings).expect("start");
        let started = pre();
        assert!(started > 0, "a start brings it");
        converge_homes(std::slice::from_ref(&dir), &settings);
        assert_eq!(pre(), started, "a home that runs it keeps it");
        converge_homes(std::slice::from_ref(&dir), &off);
        assert_eq!(pre(), 0, "the setting off puts the old line back");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_agent_bridge_rows_ride_beside_the_event_rows() {
        let mut settings = Map::new();
        settings.insert(HOOK_SOCK_KEY.into(), json!("/run/fleetd-seat.sock"));
        settings.insert(ESTATE_ROOT_KEY.into(), json!("/estate"));
        settings.insert(ARTIFACT_ROOT_KEY.into(), json!("/artifacts"));
        let on = agent_rows(&settings, Shape::Claude).unwrap();
        assert_eq!(on.keys().collect::<Vec<_>>(), ["PostToolUse"], "{on:?}");
        let send = &on.get("PostToolUse").unwrap()[0];
        assert_eq!(send["matcher"], json!("SendMessage|ListAgents"));
        assert_eq!(send["hooks"][0]["timeout"], json!(30));
        let command = send["hooks"][0]["command"].as_str().unwrap();
        assert!(is_agent_hook(&send["hooks"][0]), "{command}");
        assert!(command.contains("bin/fleetc agents"), "{command}");
        assert!(!command.starts_with(MARK) && command.ends_with(" || true"), "{command}");
        for shape in [Shape::Devin, Shape::Codex] {
            assert!(agent_rows(&settings, shape).unwrap().is_empty(), "{shape:?}");
        }
        let mut off = settings.clone();
        off.insert(AGENT_BRIDGE_KEY.into(), json!(false));
        assert!(!agent_bridge_on(&off));
        assert!(agent_bridge_on(&settings), "on unless the setting says false");
        assert!(agent_rows(&off, Shape::Claude).unwrap().is_empty());
    }

    /// The bridge rows place beside the event rows and come out with the setting: a
    /// second pass changes nothing, and `false` strips them while the event rows stay.
    #[test]
    fn the_bridge_rows_place_and_leave_with_the_setting() {
        let mut settings = Map::new();
        settings.insert(HOOK_SOCK_KEY.into(), json!("/run/fleetd-seat.sock"));
        settings.insert(ESTATE_ROOT_KEY.into(), json!("/estate"));
        settings.insert(ARTIFACT_ROOT_KEY.into(), json!("/artifacts"));
        let mut hooks = Map::new();
        fleet_rows(&mut hooks, &settings, Shape::Claude).unwrap();
        let agent_hooks = |h: &Map<String, Value>| handlers(Some(&Value::Object(h.clone())), is_agent_hook).len();
        assert_eq!(agent_hooks(&hooks), 1, "{hooks:?}");
        let once = hooks.clone();
        fleet_rows(&mut hooks, &settings, Shape::Claude).unwrap();
        assert_eq!(hooks, once, "a second pass doubles nothing");
        let mut off = settings.clone();
        off.insert(AGENT_BRIDGE_KEY.into(), json!(false));
        fleet_rows(&mut hooks, &off, Shape::Claude).unwrap();
        assert_eq!(agent_hooks(&hooks), 0, "the setting off takes them out");
        assert!(handlers(Some(&Value::Object(hooks.clone())), is_fleet).len() > 2, "the event rows stay");
    }

    /// The seats page's diff pairs each wanted row with the had row of its own family:
    /// a file written with the bridge reads current, and one whose bridge row is gone
    /// names SendMessage and ListAgents as unasked, not "rows of fleet's, not one".
    #[test]
    fn the_seats_page_pairs_the_bridge_rows_with_their_own() {
        let mut settings = Map::new();
        settings.insert(HOOK_SOCK_KEY.into(), json!("/run/fleetd-seat.sock"));
        settings.insert(ESTATE_ROOT_KEY.into(), json!("/estate"));
        settings.insert(ARTIFACT_ROOT_KEY.into(), json!("/artifacts"));
        let mut hooks = Map::new();
        fleet_rows(&mut hooks, &settings, Shape::Claude).unwrap();
        let doc = Map::from_iter([("hooks".to_owned(), Value::Object(hooks.clone()))]);
        let rows = HookRows::read(&settings);
        let differs = rows.differences("claude-settings", &doc).unwrap().unwrap();
        assert_eq!(differs, Differences::default(), "{differs:?}");
        // Take the bridge's group out of the shared event.
        let mut stripped = doc.clone();
        for event in ["PostToolUse"] {
            let groups = stripped
                .get_mut("hooks")
                .and_then(Value::as_object_mut)
                .and_then(|h| h.get_mut(event))
                .and_then(Value::as_array_mut)
                .unwrap();
            groups.retain(|group| {
                !group["hooks"].as_array().into_iter().flatten().any(is_agent_hook)
            });
        }
        let differs = rows.differences("claude-settings", &stripped).unwrap().unwrap();
        assert!(differs.unasked.iter().any(|u| u.contains("SendMessage")), "{differs:?}");
        assert!(differs.unasked.iter().any(|u| u.contains("ListAgents")), "{differs:?}");
        assert!(!differs.other.iter().any(|o| o.contains("not one")), "{differs:?}");
    }

    /// A stale line rendered by an older writer (old front/bin path, 682-char shell wrapper) converges onto the
    /// shortened `<live>/bin/fleetc hook --event EVENT` line on the live estate layout: the owner's own rows are
    /// untouched, seathooks.events matchers and timeouts apply, and a second launch writes nothing.
    #[test]
    fn a_stale_fleet_hook_line_converges_on_the_restart_wait_setting() {
        let dir = std::env::temp_dir().join(format!("sav-hooks-{}-{}", std::process::id(), line!()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("settings.json");
        let g = "/srv/fleet/_global";
        let stale = |patience: u32, client: &str| format!(
            ": fleet move_seat front-seats; case \"${{FLEET_CHAT_NAME-}}\" in \"\"|*/*|.|..) ;; *) if [ -L {g}/artifacts/fleet/front-seats/\"$FLEET_CHAT_NAME\" ]; then FLEET_HOOK_PATIENCE_MS={patience} exec {g}/artifacts/fleet/front-seats/\"$FLEET_CHAT_NAME\"/bin/fleetc hook --sock {g}/fleetd-front/run/fleetd-seat.sock --timeout {patience} --hello 2000; fi ;; esac; FLEET_HOOK_PATIENCE_MS={patience} exec {g}/artifacts/fleet/{client}/bin/fleetc hook --sock {g}/fleetd-front/run/fleetd-seat.sock --timeout {patience} --hello 2000");
        let owner = "bash \"$HOME/.claude/hooks/owner-own.sh\" ambient";
        let narrow = "Bash|Monitor|Write|Edit|MultiEdit|NotebookEdit|Agent|^Task$|Workflow|Skill|SendMessage";
        fs::write(&path, serde_json::to_vec_pretty(&json!({"hooks": {
            "UserPromptSubmit": [{"hooks": [{"type": "command", "command": owner}]},
                                 {"hooks": [{"type": "command", "command": stale(10000, "front"), "timeout": 15}]}],
            "PreToolUse": [{"matcher": narrow, "hooks": [{"type": "command", "command": stale(8000, "runtime/live"), "timeout": 13}]}],
            "SubagentStop": [{"matcher": "*", "hooks": [{"type": "command", "command": stale(3000, "runtime/live"), "timeout": 7}]}],
            "PreCompact": [{"hooks": [{"type": "command", "command": stale(6000, "runtime/live"), "timeout": 3}]}],
        }})).unwrap()).unwrap();
        let mut settings = Map::new();
        settings.insert(BACKUPS_KEY.into(), json!(dir.join("backups")));
        settings.insert(HOOK_SOCK_KEY.into(), json!(format!("{g}/fleetd-front/run/fleetd-seat.sock")));
        settings.insert(ESTATE_ROOT_KEY.into(), json!(format!("{g}/artifacts/fleet/runtime")));
        settings.insert(ARTIFACT_ROOT_KEY.into(), json!(format!("{g}/artifacts/fleet")));
        let mut record = Map::new();
        record.insert("harness".into(), json!(crate::recipe::CLAUDE_NATIVE));
        record.insert("config_home".into(), json!(dir.to_str().unwrap()));
        assert_eq!(program_row(&record).and_then(|f| f.hooks), Some("claude-settings"), "a claude seat's home");
        ensure_for_seat("seat-a", &record, &dir, &settings).expect("converge");
        let doc: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        let ups = &doc["hooks"]["UserPromptSubmit"];
        assert_eq!(ups[0]["hooks"][0]["command"], json!(owner), "the owner's own row is untouched: {ups}");
        let cmd = ups[1]["hooks"][0]["command"].as_str().unwrap();
        assert_eq!(cmd, format!("{g}/artifacts/fleet/runtime/live/bin/fleetc hook --event UserPromptSubmit"));
        assert!(!cmd.contains("/front/bin/fleetc"), "the old path is gone: {cmd}");
        assert_eq!(ups.as_array().unwrap().len(), 2, "never doubled: {ups}");
        let ptu = &doc["hooks"]["PreToolUse"][0];
        assert_eq!(ptu["matcher"], json!(".*"), "the row fires for what seathooks.events lists: {ptu}");
        assert_eq!(ptu["hooks"][0]["timeout"], json!(60), "seathooks.events' timeout");
        assert!(ptu["hooks"][0]["command"].as_str().unwrap().contains(&format!("{g}/artifacts/fleet/runtime/live/bin/fleetc hook --event PreToolUse")), "{ptu}");
        assert_eq!(doc["hooks"]["PreCompact"][0]["hooks"][0]["timeout"], json!(10));
        assert_eq!(doc["hooks"]["PreCompact"][0]["hooks"][0]["command"], json!(format!("{g}/artifacts/fleet/runtime/live/bin/fleetc hook --event PreCompact")));
        assert_eq!(doc["hooks"]["SubagentStop"][0]["hooks"][0]["command"], json!(format!("{g}/artifacts/fleet/runtime/live/bin/fleetc hook --event SubagentStop")));
        // A launch that finds the file already converged writes nothing.
        let stamp = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        fs::File::options().write(true).open(&path).unwrap().set_modified(stamp).unwrap();
        ensure_for_seat("seat-a", &record, &dir, &settings).expect("again");
        assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), stamp, "an unchanged home is not rewritten");
        let _ = fs::remove_dir_all(&dir);
    }

    /// The built-in 2000 ms `--hello` sizes the patience calc cleanly; a custom event timeout renders explicit --timeout.
    #[test]
    fn the_hello_setting_renders_the_client_hello_and_sizes_the_patience() {
        let mut settings = Map::new();
        settings.insert(HOOK_SOCK_KEY.into(), json!("/run/fleetd-seat.sock"));
        settings.insert(ESTATE_ROOT_KEY.into(), json!("/estate"));
        settings.insert(ARTIFACT_ROOT_KEY.into(), json!("/artifacts"));
        let rows = wanted_rows(&settings, Shape::Claude).expect("rows at the default");
        let ups = rows.get("UserPromptSubmit").and_then(|r| r["hooks"][0]["command"].as_str()).expect("the row");
        assert_eq!(ups, "/estate/live/bin/fleetc hook --event UserPromptSubmit --sock /run/fleetd-seat.sock --pins /artifacts/front-seats");
        assert!(rows.get("PreCompact").is_some(), "the default hello leaves it room: {rows:?}");
        // A non-default event timeout (e.g. UserPromptSubmit 12 s -> patience 8000 instead of 10000) renders --timeout explicitly.
        settings.insert(EVENTS_KEY.into(), json!(["UserPromptSubmit - 12"]));
        let custom = wanted_rows(&settings, Shape::Claude).expect("custom rows");
        let custom_ups = custom["UserPromptSubmit"]["hooks"][0]["command"].as_str().unwrap();
        assert!(custom_ups.contains("--timeout 8000"), "{custom_ups}");
    }

    #[test]
    fn one_pass_converges_every_listed_home_and_touches_nothing_else() {
        let dir = std::env::temp_dir().join(format!("sav-hooks-{}-{}", std::process::id(), line!()));
        let _ = fs::remove_dir_all(&dir);
        let [stale, done, bare, broken] = ["claude", "profile-a", "profile-b", "profile-c"].map(|h| dir.join(h));
        for h in [&stale, &done, &bare, &broken] {
            fs::create_dir_all(h).unwrap();
        }
        let owner = "bash \"$HOME/.claude/hooks/owner-own.sh\" ambient";
        let old = ": fleet move_seat front-seats; FLEET_HOOK_PATIENCE_MS=10000 exec /old/front/bin/fleetc hook --sock /old.sock --timeout 10000 --hello 2000";
        let stale_doc = json!({"model": "opus", "hooks": {"UserPromptSubmit": [
            {"hooks": [{"type": "command", "command": owner}]},
            {"hooks": [{"type": "command", "command": old, "timeout": 15}]},
        ]}});
        fs::write(stale.join("settings.json"), serde_json::to_vec_pretty(&stale_doc).unwrap()).unwrap();
        fs::write(done.join("settings.json"), b"{}").unwrap();
        fs::write(broken.join("settings.json"), b"{not json").unwrap();
        let mut settings = Map::new();
        settings.insert(BACKUPS_KEY.into(), json!(dir.join("backups")));
        settings.insert(HOOK_SOCK_KEY.into(), json!("/run/fleetd-seat.sock"));
        settings.insert(ESTATE_ROOT_KEY.into(), json!("/estate"));
        settings.insert(ARTIFACT_ROOT_KEY.into(), json!("/artifacts"));
        // The converged home is converged once beforehand, so the pass under test finds it current.
        assert_eq!(converge_homes(std::slice::from_ref(&done), &settings).rewritten, vec![done.join("settings.json")]);
        let stamp = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        fs::File::options().write(true).open(done.join("settings.json")).unwrap().set_modified(stamp).unwrap();
        let got = converge_homes(&[stale.clone(), done.clone(), bare.clone(), broken.clone()], &settings);
        assert_eq!(got.rewritten, vec![stale.join("settings.json")], "{got:?}");
        assert_eq!((got.unchanged, got.absent), (1, 1), "{got:?}");
        assert_eq!(got.refused.len(), 1, "{got:?}");
        assert!(got.refused[0].starts_with(&broken.join("settings.json").display().to_string()), "refused by name: {got:?}");
        assert!(got.line().starts_with("1 rewritten, 1 unchanged, 1 without settings.json, 1 refused ("), "{}", got.line());
        let doc: Value = serde_json::from_str(&fs::read_to_string(stale.join("settings.json")).unwrap()).unwrap();
        assert_eq!(doc["model"], json!("opus"), "the home's other keys are kept");
        let ups = doc["hooks"]["UserPromptSubmit"].as_array().unwrap();
        assert_eq!(ups.len(), 2, "never doubled: {ups:?}");
        assert_eq!(ups[0]["hooks"][0]["command"], json!(owner), "the owner's row is untouched");
        let cmd = ups[1]["hooks"][0]["command"].as_str().unwrap();
        assert_eq!(cmd, "/estate/live/bin/fleetc hook --event UserPromptSubmit --sock /run/fleetd-seat.sock --pins /artifacts/front-seats");
        assert!(!cmd.contains("/old/"), "the stale path is gone: {cmd}");
        assert!(is_fleet_command(doc["hooks"]["Stop"][0]["hooks"][0]["command"].as_str().unwrap()), "an event with no fleet row gets one");
        assert_eq!(fs::metadata(done.join("settings.json")).unwrap().modified().unwrap(), stamp, "an unchanged home is not rewritten");
        assert!(!bare.join("settings.json").exists(), "a home with no settings.json is not given one");
        assert_eq!(fs::read(broken.join("settings.json")).unwrap(), b"{not json", "a refused file is left as it was");
        // A second pass finds every file current.
        let again = converge_homes(&[stale, done], &settings);
        assert_eq!((again.rewritten.len(), again.unchanged), (0, 2), "{again:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_wait_stands_beside_the_question_and_only_a_message_wakes() {
        let dir = std::env::temp_dir().join(format!("sav-hooks-{}-{}", std::process::id(), line!()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("estate/live/bin")).unwrap();
        let path = dir.join("settings.json");
        fs::write(&path, b"{}").unwrap();
        let mut off = Map::new();
        off.insert(BACKUPS_KEY.into(), json!(dir.join("backups")));
        off.insert(HOOK_SOCK_KEY.into(), json!("/run/fleetd-seat.sock"));
        off.insert(ESTATE_ROOT_KEY.into(), json!(dir.join("estate")));
        let mut on = off.clone();
        on.insert(crate::wake::waiters::HOOK_WAIT_KEY.into(), json!(["*"]));
        let pass = |settings: &Map<String, Value>| {
            converge_homes(std::slice::from_ref(&dir), settings);
            let doc: Map<String, Value> = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            assert_eq!(HookRows::read(settings).differences("claude-settings", &doc), Some(Ok(Differences::default())));
            doc
        };
        let before = pass(&off);
        let with = pass(&on);
        let (had, got) = (handlers(before.get("hooks"), is_fleet), handlers(with.get("hooks"), is_fleet));
        assert_eq!(got.iter().filter(|h| h.waits()).map(|h| h.event.as_str()).collect::<Vec<_>>(), WAIT_EVENTS, "{with:?}");
        assert_eq!(got.len(), had.len() + 2, "each question stands as before");
        assert_eq!(HookRows::read(&on).differences("claude-settings", &before).unwrap().unwrap().unasked.len(), 2, "a file without the wait is told");
        let hook = got.iter().find(|h| h.waits()).unwrap().hook;
        assert_eq!((&hook["async"], &hook["timeout"]), (&json!(true), &json!(86_400)));
        for (client, harness) in [(75, 2), (0, 0), (1, 0), (2, 0)] {
            let bin = dir.join("estate/live/bin/fleetc");
            fs::write(&bin, format!("#!/bin/sh\n[ \"$1 $2\" = 'hook --wait' ] && exit {client}\nexit 75\n")).unwrap();
            fs::set_permissions(&bin, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
            let ended = std::process::Command::new("sh").arg("-c").arg(hook["command"].as_str().unwrap()).status().unwrap();
            assert_eq!(ended.code(), Some(harness), "the client ended with {client}");
        }
        assert_eq!(pass(&off), before, "an empty setting takes the wait out");
        let _ = fs::remove_dir_all(&dir);
    }

    /// A stranger's own hook that only mentions fleet's client mid-command is never fleet's to replace: `is_fleet`
    /// matches the command's start — its mark, or env assignments and `exec` leading `/bin/fleetc hook` — so those rows
    /// keep their bytes while real fleet rows, marked or legacy, still converge to the one rendered row.
    #[test]
    fn a_strangers_hook_mentioning_the_client_survives_the_render() {
        let dir = std::env::temp_dir().join(format!("sav-hooks-{}-{}", std::process::id(), line!()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("settings.json");
        let mentions = "python3 \"$HOME/.claude/hooks/notes.py\" --doc \"wraps /bin/fleetc hook output\"";
        let execs_other = "exec /opt/stranger/bin/my-hook /bin/fleetc hook --not-ours";
        let legacy = "FLEET_HOOK_PATIENCE_MS=10000 exec /old/front/bin/fleetc hook --sock /old.sock --timeout 10000 --hello 2000";
        let retired = "FLEET_X=1 exec /old/releases/aaaa/bin/fleet-hook PreToolUse";
        let marked = ": fleet move_seat front-seats; FLEET_HOOK_PATIENCE_MS=5000 exec /old/live/bin/fleetc hook --sock /old.sock --timeout 5000 --hello 2000";
        fs::write(&path, serde_json::to_vec_pretty(&json!({"hooks": {
            "PreToolUse": [
                {"matcher": "Bash", "hooks": [{"type": "command", "command": mentions}]},
                {"hooks": [{"type": "command", "command": execs_other}]},
                {"hooks": [{"type": "command", "command": legacy}]},
                {"hooks": [{"type": "command", "command": marked}]},
                {"hooks": [{"type": "command", "command": retired}]},
            ],
        }})).unwrap()).unwrap();
        let mut settings = Map::new();
        settings.insert(BACKUPS_KEY.into(), json!(dir.join("backups")));
        settings.insert(HOOK_SOCK_KEY.into(), json!("/run/fleetd-seat.sock"));
        settings.insert(ESTATE_ROOT_KEY.into(), json!("/estate"));
        settings.insert(ARTIFACT_ROOT_KEY.into(), json!("/artifacts"));
        let mut record = Map::new();
        record.insert("harness".into(), json!(crate::recipe::CLAUDE_NATIVE));
        record.insert("config_home".into(), json!(dir.to_str().unwrap()));
        ensure_for_seat("fixture-claude", &record, &dir, &settings).expect("converge");
        let doc: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        let groups = doc["hooks"]["PreToolUse"].as_array().unwrap();
        let commands: Vec<&str> = groups.iter()
            .flat_map(|g| g["hooks"].as_array().unwrap().iter())
            .filter_map(|h| h["command"].as_str())
            .collect();
        assert!(commands.contains(&mentions), "a mid-command mention is not ours: {commands:?}");
        assert!(commands.contains(&execs_other), "another binary's exec is not ours: {commands:?}");
        assert!(!commands.contains(&legacy) && !commands.contains(&marked) && !commands.contains(&retired), "fleet's own rows converge: {commands:?}");
        assert_eq!(groups.iter().filter(|g| g["hooks"].as_array().unwrap().iter()
            .any(|h| h["command"].as_str().is_some_and(is_fleet_command) && !is_agent_hook(h))).count(), 1,
            "one event row stands where the first fleet command did (the agent bridge's rows are their own family): {groups:?}");
        assert_eq!(groups[0]["matcher"], json!("Bash"), "the stranger's matcher and place are kept: {groups:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn devin_mcp_rejects_dot_names_empty_host_and_whitespace_urls() {
        for bad in [
            ".=https://example.com/mcp",
            "..=https://example.com/mcp",
            "srv=https://",
            "srv=https:///path",
            "srv=https://example.com/a b",
        ] {
            let mut settings = Map::new();
            settings.insert(DEVIN_MCP_KEY.to_owned(), json!([bad]));
            assert!(parse_devin_mcp_servers(&settings).is_err(), "must reject {bad:?}");
        }
        let mut ok_settings = Map::new();
        ok_settings.insert(DEVIN_MCP_KEY.to_owned(), json!(["srv=https://example.com/mcp"]));
        assert_eq!(
            parse_devin_mcp_servers(&ok_settings).unwrap(),
            vec![("srv".to_owned(), "https://example.com/mcp".to_owned())]
        );
    }

    #[test]
    fn holds_guard_requires_isolated_agy_home_hooks_link_and_accepts_whole_dir_symlink() {
        let dir = std::env::temp_dir().join(format!("seathooks-agy-guard-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let shared_cfg = dir.join(".gemini/config");
        let acct1 = dir.join(".fleet/agy-homes/acct1");
        let acct2 = dir.join(".fleet/agy-homes/acct2");
        fs::create_dir_all(&shared_cfg).unwrap();
        fs::create_dir_all(acct1.join(".gemini/config")).unwrap();
        fs::create_dir_all(acct2.join(".gemini")).unwrap();
        std::os::unix::fs::symlink(&shared_cfg, acct2.join(".gemini/config")).unwrap();

        let shared_hooks = shared_cfg.join("hooks.json");
        fs::write(
            &shared_hooks,
            json!({
                AGY_NAME: {
                    "PreToolUse": [{"matcher": "*", "hooks": [{"type": "command", "command": "/opt/live/bin/fleetc hook --event agy:PreToolUse"}]}]
                }
            })
            .to_string(),
        )
        .unwrap();

        let mut settings = Map::new();
        settings.insert(AGY_FILE_KEY.into(), json!([format!("agy={}", shared_hooks.display())]));

        let mk = |home: &Path| {
            json!({
                "harness": crate::recipe::VENDOR_CLI,
                "family": "gemini-agy",
                "agent_cmd": format!("env HOME={} /opt/bin/agy", home.display()),
            })
            .as_object()
            .unwrap()
            .clone()
        };
        let rec1 = mk(&acct1);
        let rec2 = mk(&acct2);

        assert!(!holds_guard(&rec1, &settings), "unlinked acct1 must not report guarded");
        assert!(holds_guard(&rec2, &settings), "acct2 whole-dir symlink must report guarded");

        std::os::unix::fs::symlink(&shared_hooks, acct1.join(".gemini/config/hooks.json")).unwrap();
        assert!(holds_guard(&rec1, &settings), "linked acct1 must report guarded");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_new_homes_stop_line_is_one_short_program_call_under_120_letters() {
        let dir = std::env::temp_dir().join(format!("sav-hooks-short-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let g = "/srv/newcomer/.fleet/_global";
        let home = dir.join("c");
        fs::create_dir_all(&home).unwrap();
        let mut settings = Map::new();
        settings.insert(BACKUPS_KEY.into(), json!(dir.join("backups")));
        settings.insert(ESTATE_ROOT_KEY.into(), json!(format!("{g}/artifacts/fleet/runtime")));
        settings.insert(ARTIFACT_ROOT_KEY.into(), json!(format!("{g}/artifacts/fleet")));
        settings.insert(HOOK_SOCK_KEY.into(), json!(format!("{g}/fleetd-front/run/fleetd-seat.sock")));
        let mut record = Map::new();
        record.insert("harness".into(), json!(crate::recipe::CLAUDE_NATIVE));
        record.insert("config_home".into(), json!(home.to_str().unwrap()));
        ensure_for_seat("newcomer-claude", &record, &dir.join(".fleet"), &settings).expect("install");
        let doc: Value = serde_json::from_str(&fs::read_to_string(home.join("settings.json")).unwrap()).unwrap();
        let stop = doc["hooks"]["Stop"][0]["hooks"][0]["command"].as_str().unwrap();
        let want = format!("{g}/artifacts/fleet/runtime/live/bin/fleetc hook --event Stop");
        assert_eq!(stop, want, "Stop line must be one short program call: {stop}");
        assert!(stop.chars().count() < 120, "Stop line ({} letters) must be under 120 letters: {stop}", stop.chars().count());
        assert!(is_fleet_command(stop), "short Stop line must be recognized as fleet's own: {stop}");
        assert!(!stop.contains("case ") && !stop.contains("FLEET_CHAT_NAME"), "no shell wrapper in Stop line: {stop}");
        let _ = fs::remove_dir_all(&dir);
    }
}
