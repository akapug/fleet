
use crate::backing::{settled_dir_stamp, settled_link_stamp, FileStamp};
use crate::seat_card::{badge, badge_absent, badge_standing, non_empty_len, read_file_bounded, read_json_doc, str_opt, SettingsRead};
use fleetd_seats::seathooks::{HookRows, OPENCODE_PLUGIN};
use serde_json::{Map, Value};
use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

const HUB_CACHE_MAX_ENTRIES: usize = 16;

/// Live waiter state for one seat's beacon badge.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum WaiterState {
    /// A proven live `fleet chat wait` of this seat.
    Live(Vec<i32>),
    /// A waiter process exists for this seat, but could not be proven to wake it.
    Unproven(i32, String),
    /// This walk measured waiters and none is running for this seat.
    None,
    /// This walk did not measure waiters.
    #[default]
    Unmeasured,
}

/// Pre-read canonical skills-hub snapshot shared across all seats in one render.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HubSnapshot {
    real: Option<PathBuf>,
    names: BTreeSet<String>,
}

struct CachedHub {
    path: PathBuf,
    link_stamp: FileStamp,
    dir_stamp: FileStamp,
    snap: Option<HubSnapshot>,
}

static HUB_CACHE: OnceLock<Mutex<Vec<CachedHub>>> = OnceLock::new();

fn hub_cache() -> &'static Mutex<Vec<CachedHub>> {
    HUB_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| {
            use fleetd_infra::heap::Reading;
            let r = Reading::new(
                "console.seat_culture.hub_cache",
                "seat_culture.rs:HUB_CACHE",
                "stat-keyed skills-hub directory snapshot cache",
            )
            .bound(HUB_CACHE_MAX_ENTRIES);
            let Some(held) = HUB_CACHE.get() else {
                return Some(vec![r.entries(0)]);
            };
            Some(vec![r.read(held, |r, c| r.entries(c.len()))])
        });
        Mutex::new(Vec::new())
    })
}

impl HubSnapshot {
    pub(crate) fn load(hub: &Path) -> Option<Self> {
        Self::load_counted(hub).0
    }

    fn load_counted(hub: &Path) -> (Option<Self>, bool) {
        let stamps = settled_link_stamp(hub).zip(settled_dir_stamp(hub));
        if let Some((link_stamp, dir_stamp)) = stamps {
            if let Ok(mut held) = hub_cache().lock() {
                if let Some(pos) = held
                    .iter()
                    .position(|e| e.path == hub && e.link_stamp == link_stamp && e.dir_stamp == dir_stamp)
                {
                    let snap = held[pos].snap.clone();
                    fleetd_infra::filecache::touch(&mut held, pos);
                    return (snap, true);
                }
            }
        }
        let snap = read_skill_names(hub)
            .ok()
            .and_then(|names| (!names.is_empty()).then(|| Self { real: fs::canonicalize(hub).ok(), names }));
        if let Some((link_stamp, dir_stamp)) = stamps {
            if settled_link_stamp(hub) == Some(link_stamp) && settled_dir_stamp(hub) == Some(dir_stamp) {
                if let Ok(mut held) = hub_cache().lock() {
                    fleetd_infra::filecache::hold_newest(&mut held, HUB_CACHE_MAX_ENTRIES, CachedHub { path: hub.to_path_buf(), link_stamp, dir_stamp, snap: snap.clone() }, |a, b| a.path == b.path);
                }
            }
        }
        (snap, false)
    }
}

/// What the culture badges read beyond the seat's own record: the vendor skills homes the catalog names
/// (`seats.vendor_cli_skills_home`), the shared skills hub, and the user's home for their `~`.
#[derive(Clone, Debug, Default)]
pub struct Culture {
    pub vendor_words: Vec<String>,
    pub user_home: Option<PathBuf>,
    pub hub: Option<PathBuf>,
    /// Whether the configured assistant binary (`assistant.command`) is on PATH.
    pub assistant_on_path: bool,
    /// The configured assistant's name (`assistant.command`'s first word); empty names none.
    pub assistant_name: String,
    /// What fleet would write into a seat's hook file now, worked out once a page; None where no estate is bound.
    pub hook_rows: Option<Arc<HookRows>>,
    /// What a start's guide render reads (fleetd_seats::guide), for the rules badge; None leaves the guide unjudged.
    pub guides: Option<fleetd_seats::guide::Reads>,
    /// Every seat's name judged among them all (fleetd_seats::record::judge_names), worked out once a page, for the name badge.
    pub names: Option<Arc<std::collections::BTreeMap<String, fleetd_seats::record::NameRow>>>,
}

/// What the badges read beyond the seat's own files: the walk's live facts (its census's waiters) and the
/// culture homes the catalog names. One bundle, so the read stays one argument as it grows.
#[derive(Clone, Debug, Default)]
pub struct Live {
    pub waiter: WaiterState,
    pub culture: Culture,
    /// The console's JSON read limit, which every file badge reads through.
    pub max_bytes: usize,
}

/// The catalog vendor CLI word for a record: explicit `cli`, else the matched recipe family's `cli`
/// (live agy/neon seats carry `family: "gemini-agy"` with no `cli` field and name `agy` in `agent_cmd`),
/// else `family`.
pub(crate) fn vendor_cli_word(rec: &Map<String, Value>) -> Option<&str> {
    str_opt(rec, "cli")
        .or_else(|| fleetd_seats::recipe::program_row(rec).and_then(|f| f.cli))
        .or_else(|| str_opt(rec, "family"))
}

/// The absolute folder a record's `agent_cmd` assigns to `key` before its command (the last one wins).
pub(crate) fn launch_dir(rec: &Map<String, Value>, key: &str) -> Option<PathBuf> {
    let env = fleetd_seats::recipe::launch_env(str_opt(rec, "agent_cmd")?);
    env.into_iter().rev().find(|(k, v)| k == key && v.starts_with('/') && !v.contains('\0')).map(|(_, v)| PathBuf::from(v))
}

/// The launch `$HOME` for a seat: a `HOME=` assignment in `agent_cmd` (absolute or `~`-prefixed) if present, else `user_home`.
pub(crate) fn effective_home(rec: &Map<String, Value>, user_home: Option<&Path>) -> Option<PathBuf> {
    if let Some(dir) = launch_dir(rec, "HOME") {
        return Some(dir);
    }
    if let (Some(cmd), Some(uh)) = (str_opt(rec, "agent_cmd"), user_home) {
        if let Some(dir) = fleetd_seats::foldcarry::launch_home_for(cmd, uh) {
            return Some(dir);
        }
    }
    user_home.map(Path::to_path_buf)
}

/// Where an OpenCode v2 seat keeps its own files. Its launch line (`seats.vendor_cli_cmd`) gives each seat its own
/// `OPENCODE_CONFIG_DIR`, which replaces `~/.config/opencode`, and its own `XDG_DATA_HOME`.
pub(crate) struct OpenCodeHome {
    config: PathBuf,
    data: PathBuf,
}

impl OpenCodeHome {
    /// The file in `data` OpenCode v2 keeps its logins in (its `credential` table), beside its sessions: only stat'd.
    pub(crate) const LOGIN_STORE: &'static str = "opencode.db";

    /// None for a seat that does not run OpenCode, or whose name is no folder name.
    pub(crate) fn of(rec: &Map<String, Value>, config_home: Option<&str>, seat: &str, global_dir: &Path) -> Option<Self> {
        if str_opt(rec, "harness") != Some("vendor-cli") || vendor_cli_word(rec) != Some("opencode") {
            return None;
        }
        let own = fleetd_seats::record::seat_dir(&global_dir.join("seats"), seat).ok()?.join("opencode");
        Some(Self {
            config: launch_dir(rec, "OPENCODE_CONFIG_DIR").or_else(|| config_home.map(PathBuf::from)).unwrap_or_else(|| own.join("config")),
            data: launch_dir(rec, "XDG_DATA_HOME").unwrap_or_else(|| own.join("data")).join("opencode"),
        })
    }
}

/// The native credential home for a vendor-cli seat whose record names no `cred_home`.
pub(crate) fn vendor_cred_home(rec: &Map<String, Value>, culture: &Culture, opencode: Option<&OpenCodeHome>) -> Option<PathBuf> {
    if str_opt(rec, "harness") != Some("vendor-cli") {
        return None;
    }
    match vendor_cli_word(rec) {
        Some("agy") => effective_home(rec, culture.user_home.as_deref()).map(|h| h.join(".gemini")),
        Some("grok") => effective_home(rec, culture.user_home.as_deref()).map(|h| h.join(".grok")),
        Some("codex") => launch_dir(rec, "CODEX_HOME").or_else(|| effective_home(rec, culture.user_home.as_deref()).map(|h| h.join(".codex"))),
        Some("opencode") => opencode.map(|h| h.data.clone()),
        // Devin keeps its login as `credentials.toml` in its data folder.
        Some("devin") => launch_dir(rec, "XDG_DATA_HOME")
            .or_else(|| effective_home(rec, culture.user_home.as_deref()).map(|h| h.join(".local/share")))
            .map(|data| data.join("devin")),
        _ => None,
    }
}

/// Extra rules directories a vendor-cli seat reads beyond `config_home` and `worktree`:
/// - Devin: `<config_home>/devin/AGENTS.md` (`$XDG_CONFIG_HOME/devin/AGENTS.md`);
/// - Catalog vendor home (`seats.vendor_cli_skills_home`, e.g. `~/.claude/CLAUDE.md` for grok, `~/.gemini/config` for agy);
/// - Agy: `<effective_home>/.gemini/GEMINI.md` (honoring any `HOME=` override in `agent_cmd`);
/// - OpenCode v2: its config folder's `AGENTS.md`, else `<effective_home>/.claude/CLAUDE.md` (2.4.4's instruction plugin).
pub(crate) fn vendor_rules_roots(
    rec: &Map<String, Value>,
    config_home: Option<&str>,
    culture: &Culture,
    opencode: Option<&OpenCodeHome>,
) -> Vec<(PathBuf, &'static [&'static str])> {
    if str_opt(rec, "harness") != Some("vendor-cli") {
        return Vec::new();
    }
    let mut out = Vec::new();
    match vendor_cli_word(rec) {
        Some("devin") => {
            if let Some(ch) = config_home {
                out.push((Path::new(ch).join("devin"), &["AGENTS.md"][..]));
            }
        }
        Some("grok") => {
            if let Some(vh) = culture.skills_home(rec) {
                out.push((vh, &["CLAUDE.md", "AGENTS.md"][..]));
            }
        }
        Some("agy") => {
            if let Some(vh) = culture.skills_home(rec) {
                out.push((vh, &["GEMINI.md", "AGENTS.md"][..]));
            }
            if let Some(home) = effective_home(rec, culture.user_home.as_deref()) {
                out.push((home.join(".gemini"), &["GEMINI.md"][..]));
            }
        }
        Some("opencode") => {
            if let Some(oc) = opencode {
                out.push((oc.config.clone(), &["AGENTS.md"][..]));
            }
            if let Some(home) = effective_home(rec, culture.user_home.as_deref()) {
                out.push((home.join(".claude"), &["CLAUDE.md"][..]));
            }
        }
        _ => {}
    }
    out
}

impl Culture {
    /// The file this seat's program reads its guide from, if the seat gets one; Err says why it does not start with the guide a
    /// start writes it (fleetd_seats::guide `held` and `fault`).
    pub(crate) fn guide(&self, seat: &str, rec: &Map<String, Value>) -> Result<Option<PathBuf>, String> {
        let Some(guides) = &self.guides else { return Ok(None) };
        let mut rec = rec.clone();
        rec.entry("seat".to_owned()).or_insert_with(|| seat.into());
        guides.fault(&rec).map_or_else(|| Ok(guides.held(&rec)), Err)
    }

    /// Whether a start writes this seat no guide, so that a relaunch brings none (fleetd_seats::guide `writes_none`).
    pub(crate) fn writes_no_guide(&self, seat: &str, rec: &Map<String, Value>) -> bool {
        let mut rec = rec.clone();
        rec.entry("seat".to_owned()).or_insert_with(|| seat.into());
        self.guides.as_ref().is_some_and(|guides| guides.writes_none(&rec))
    }

    pub(crate) fn skills_home(&self, rec: &Map<String, Value>) -> Option<PathBuf> {
        let cli = vendor_cli_word(rec)?;
        let home = if cli == "agy" {
            effective_home(rec, self.user_home.as_deref())?
        } else {
            self.user_home.as_deref()?.to_path_buf()
        };
        vendor_skills_home(&self.vendor_words, cli, &home)
    }

    /// Where a seat's `settings.json` reads: a vendor CLI seat's own CLI home, else its `config_home`.
    pub(crate) fn hooks_home(&self, rec: &Map<String, Value>, config_home: Option<&str>) -> Option<PathBuf> {
        if rec.get("harness").and_then(Value::as_str) == Some("vendor-cli") {
            if let Some(home) = self.skills_home(rec) {
                return Some(home);
            }
        }
        config_home.map(PathBuf::from)
    }
}

/// The vendor skills folder one CLI reads, by its exact cli word first, then any word naming it.
pub(crate) fn vendor_skills_home(words: &[String], cli: &str, user_home: &Path) -> Option<PathBuf> {
    let folder = words.iter().rev().find_map(|w| {
        let (k, v) = w.split_once('=')?;
        (k.trim() == cli && !v.trim().is_empty()).then_some(v.trim())
    })?;
    Some(if let Some(rest) = folder.strip_prefix("~/") {
        user_home.join(rest)
    } else if folder == "~" {
        user_home.to_path_buf()
    } else {
        PathBuf::from(folder)
    })
}

/// Skill names inside `dir` (bounded to 1024 entries, skipping dotfiles, requiring `<entry>/SKILL.md`).
pub(crate) fn read_skill_names(dir: &Path) -> io::Result<BTreeSet<String>> {
    let entries = fs::read_dir(dir)?;
    Ok(entries
        .take(1024)
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            (!name.starts_with('.') && e.path().join("SKILL.md").is_file()).then_some(name)
        })
        .collect())
}

/// Whether this state word is a seat taking a turn right now: the SAME word `fleet seat availability` prints, which is
/// the one classifier's answer (`fleetd_seats::state::Facts::classify`, state.rs `if is_word(&self.turn, TURN_MID)` ->
/// [`fleetd_seats::state::WORKING`]), handed in from the walk that stated the row and printed beside this badge. A seat
/// mid-turn takes its rows at its next step, so nothing has to wake it; between turns it does, and only there is one owed.
pub(crate) fn in_a_turn(state: Option<&str>) -> bool {
    state.is_some_and(|word| word.eq_ignore_ascii_case(fleetd_seats::state::WORKING))
}

/// The beacon badge: live proven waiter -> green; unproven / absent / unmeasured -> yellow (never fail-open). A seat only its
/// pane wakes (fleetd_seats::recipe::hookless) owes no waiter: its rows are typed there, so having none is green. A seat
/// taking a turn (the row's own state word, never a second reading of it) owes none either: its rows reach it at its next
/// step. Between turns with no waiter it stays yellow, word for word, and an unread state never turns it green by guess.
pub(crate) fn eval_waiter(waiter: &WaiterState, rec: &Map<String, Value>, state: Option<&str>) -> Value {
    match waiter {
        WaiterState::Live(ids) if !ids.is_empty() => {
            badge("green", "a waiter of this seat is running")
        }
        WaiterState::Unproven(_, why) => {
            badge("yellow", format!("a waiter of this seat could not be proven to wake it: {why}"))
        }
        WaiterState::Live(_) | WaiterState::None if fleetd_seats::recipe::hookless(str_opt(rec, "harness").unwrap_or(""), Some(rec)) => {
            badge("green", "only its pane wakes it: its rows are typed there, and no waiter is owed")
        }
        WaiterState::Live(_) | WaiterState::None if in_a_turn(state) => {
            badge("green", "in a turn: its rows reach it at its next step; a waiter is owed when the turn ends")
        }
        WaiterState::Live(_) | WaiterState::None => {
            badge("yellow", "no waiter running: nothing wakes this seat, rows wait unread")
        }
        WaiterState::Unmeasured => badge_standing("the waiter was not measured by this walk"),
    }
}

pub(crate) fn names_fleetc(cmd: &str) -> bool {
    cmd.split_whitespace().any(|raw| {
        let stripped = raw.trim_matches(|c| matches!(c, '\'' | '"' | ';'));
        let rhs = stripped.rsplit_once('=').map_or(stripped, |(_, v)| v);
        let w = rhs.trim_matches(|c| matches!(c, '\'' | '"' | ';'));
        w.rsplit('/').next() == Some("fleetc") && !w.contains("/front/bin/")
    })
}

fn collect_entry_commands(entry: &Value, first: &mut Option<String>, fleetc: &mut Option<String>) {
    let mut record = |cmd: &str| {
        let cmd = cmd.trim();
        if cmd.is_empty() {
            return;
        }
        if first.is_none() {
            *first = Some(cmd.to_owned());
        }
        if fleetc.is_none() && names_fleetc(cmd) {
            *fleetc = Some(cmd.to_owned());
        }
    };
    if let Some(cmd) = entry.get("command").and_then(Value::as_str) {
        record(cmd);
    }
    if let Some(nested) = entry.get("hooks").and_then(Value::as_array) {
        for item in nested {
            if let Some(cmd) = item.get("command").and_then(Value::as_str) {
                record(cmd);
            }
        }
    }
}

fn scan_event_map(events: &Map<String, Value>, first: &mut Option<String>, fleetc: &mut Option<String>) -> usize {
    for val in events.values() {
        if let Some(arr) = val.as_array() {
            for entry in arr {
                collect_entry_commands(entry, first, fleetc);
            }
        } else if val.is_object() {
            collect_entry_commands(val, first, fleetc);
        }
    }
    events.len()
}

/// Inspect a hook config object (`settings.json`, `hooks.json`, `config.json`), returning `(entry_count, best_cmd)`.
/// Handles direct `entry.command`, Claude's nested `entry.hooks[*].command`, and agy's grouped `hooks.json`
/// (`{"orca-status": {...}, "fleet": {"SessionStart": [...], "PreToolUse": [{"hooks": [...]}]}}`).
fn inspect_hooks(map: &Map<String, Value>, allow_grouped: bool) -> (usize, Option<String>) {
    let (mut first, mut fleetc) = (None, None);
    if let Some(val) = map.get("hooks") {
        if let Some(n) = non_empty_len(Some(val)) {
            if let Some(obj) = val.as_object() {
                scan_event_map(obj, &mut first, &mut fleetc);
            } else if let Some(arr) = val.as_array() {
                for entry in arr {
                    collect_entry_commands(entry, &mut first, &mut fleetc);
                }
            }
            return (n, fleetc.or(first));
        }
    }
    if allow_grouped {
        let mut total = 0usize;
        for val in map.values() {
            if let Some(group) = val.as_object() {
                if !group.is_empty() {
                    total += scan_event_map(group, &mut first, &mut fleetc);
                }
            }
        }
        if total > 0 {
            return (total, fleetc.or(first));
        }
    }
    (0, None)
}

/// One hook file's badge.
fn hook_badge_from_doc(map: &Map<String, Value>, (label, hook_home): (&str, &str), hookless: bool, rows: Option<&HookRows>) -> Value {
    let (n, cmd) = inspect_hooks(map, !matches!(hook_home, "claude-settings" | "devin-config" | "codex-hooks"));
    if n == 0 {
        return if hookless {
            badge_absent("hookless harness")
        } else {
            badge("red", format!("no hooks configured in {label}"))
        };
    }
    match rows.and_then(|rows| rows.differences(hook_home, map)) {
        Some(Ok(found)) => {
            let said = |of: &[String]| match of {
                [] => None,
                [only] => Some(format!("{label}: {only}")),
                [first, rest @ ..] => Some(format!("{label}: {first}; {} more", rest.len())),
            };
            return if found.no_row {
                badge("red", format!("{label}: no row of fleet's"))
            } else if let Some(unasked) = said(&found.unasked) {
                badge("yellow", unasked)
            } else if let Some(other) = said(&found.other) {
                badge_standing(other)
            } else if hook_home == "devin-config" {
                // Devin reads its hooks only as it starts, and the file does not say whether that was before its last write.
                badge_standing(format!("{n} hook entry(s) in {label}, as fleet writes them now; new at its next start"))
            } else {
                badge("green", format!("{n} hook entry(s) in {label}, as fleet writes them now"))
            };
        }
        Some(Err(why)) => return badge("unknown", format!("not read: {n} hook entry(s) in {label}; what fleet writes now did not read: {why}")),
        None => {}
    }
    match cmd {
        Some(cmd) if names_fleetc(&cmd) => badge("yellow", format!("{n} hook entry(s) in {label} (fleetc), not compared with what fleet writes now")),
        Some(cmd) => {
            let short = if cmd.chars().count() <= 80 { cmd } else { format!("{}...", cmd.chars().take(77).collect::<String>()) };
            badge("yellow", format!("{n} hook entry(s) in {label} but not fleetc: {short}"))
        }
        None => badge("yellow", format!("{n} hook entry(s) in {label}, no command to prove they are fleetc")),
    }
}

fn unreadable_hook_badge(label: &str, why: &str) -> Value {
    if why.contains("symlink") || why.contains("symbolic link") {
        badge("red", format!("{label} refused: {why}"))
    } else {
        badge("unknown", format!("not read: {label} unreadable: {why}"))
    }
}

/// OpenCode's one hook: fleet's plugin in the seat's own config folder (`fleetd_seats::seathooks::OPENCODE_PLUGIN`), compared whole.
fn opencode_hook_badge(home: &OpenCodeHome, max_bytes: usize, rows: Option<&HookRows>) -> Value {
    let path = home.config.join(OPENCODE_PLUGIN);
    let had = match read_file_bounded(&path, max_bytes) {
        Ok(Some(had)) => had,
        Ok(None) => return badge("red", format!("{OPENCODE_PLUGIN} missing: fleet is asked about none of its tool calls")),
        Err(why) => return unreadable_hook_badge(OPENCODE_PLUGIN, &why),
    };
    match rows.map(HookRows::opencode) {
        Some(Ok(plugin)) if had == plugin.as_bytes() => badge("green", format!("{OPENCODE_PLUGIN}, as fleet writes it now")),
        Some(Ok(_)) => badge("red", format!("{OPENCODE_PLUGIN} is not the one fleet writes now")),
        Some(Err(why)) => badge("unknown", format!("not read: {OPENCODE_PLUGIN}; what fleet writes now did not read: {why}")),
        None => badge("yellow", format!("{OPENCODE_PLUGIN}, not compared with what fleet writes now")),
    }
}

pub(crate) fn eval_hooks(
    rec: &Map<String, Value>,
    config_home: Option<&str>,
    settings: &SettingsRead,
    max_bytes: usize,
    culture: &Culture,
    opencode: Option<&OpenCodeHome>,
) -> Value {
    if rec.get("hooks") == Some(&Value::Bool(false)) {
        return badge("red", "hooks disabled on seat record");
    }
    if let Some(home) = opencode {
        return opencode_hook_badge(home, max_bytes, culture.hook_rows.as_deref());
    }
    let named_family = str_opt(rec, "cli")
        .or_else(|| str_opt(rec, "family"))
        .and_then(fleetd_seats::recipe::row_named);
    let family = fleetd_seats::recipe::program_row(rec);
    // A CLI whose catalog row has no hook home runs none: the vendor home's settings.json is Claude's, not its own.
    if let Some(cli) = family.filter(|f| f.hooks.is_none()).and_then(|f| f.cli) {
        return badge_absent(format!("hookless harness: {cli} has no fleet hooks"));
    }
    let hookless = rec.get("hookless") == Some(&Value::Bool(true))
        || named_family.is_some_and(|f| f.hooks.is_none());

    let vendor_home = (str_opt(rec, "harness") == Some("vendor-cli"))
        .then(|| culture.skills_home(rec))
        .flatten();
    let cfg_pb = config_home.map(PathBuf::from);
    let rows = culture.hook_rows.as_deref();
    let family_hook_file = match family.and_then(|f| f.hooks) {
        Some(home @ ("gemini-hooks" | "cursor-hooks" | "codex-hooks")) => str_opt(rec, "hooks_file")
            .map(PathBuf::from)
            .or_else(|| vendor_home.as_ref().or(cfg_pb.as_ref()).map(|d| d.join("hooks.json")))
            .map(|p| (p, ("hooks.json", home))),
        Some(home @ "devin-config") => str_opt(rec, "config_file")
            .map(PathBuf::from)
            .or_else(|| cfg_pb.as_ref().map(|d| d.join("config.json")))
            .map(|p| (p, ("config.json", home))),
        _ => None,
    };

    const CLAUDE: (&str, &str) = ("settings.json", "claude-settings");
    if let Some((path, file)) = family_hook_file {
        let label = file.0;
        // For an isolated agy account home, a `hooks.json` symlink pointing directly to the host's shared
        // `<user_home>/.gemini/config/hooks.json` is Fleet's own link; any other symlink still fails closed.
        let read_path = if file.1 == "gemini-hooks"
            && fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_symlink())
        {
            let shared = culture
                .user_home
                .as_deref()
                .and_then(|u| vendor_skills_home(&culture.vendor_words, "agy", u))
                .map(|d| d.join("hooks.json"));
            match shared.and_then(|s| Some((fs::canonicalize(&path).ok()?, fs::canonicalize(&s).ok()?))) {
                Some((got, exp)) if got == exp => got,
                _ => path.clone(),
            }
        } else {
            path.clone()
        };
        match read_json_doc(&read_path, max_bytes) {
            Ok(Some(map)) => return hook_badge_from_doc(&map, file, hookless, rows),
            Err(why) => return unreadable_hook_badge(label, &why),
            Ok(None) => {
                // Fall back to already-read settings.json if present (e.g., fixtures or settings-based setups).
                match settings {
                    SettingsRead::Ready(_, map) => return hook_badge_from_doc(map, CLAUDE, hookless, rows),
                    SettingsRead::Broken(why) => return unreadable_hook_badge("settings.json", why),
                    SettingsRead::Missing(_) | SettingsRead::NoHome => {
                        return if hookless {
                            badge_absent("hookless harness")
                        } else {
                            badge("red", format!("{label} missing"))
                        };
                    }
                }
            }
        }
    }

    match settings {
        SettingsRead::Broken(why) => unreadable_hook_badge("settings.json", why),
        SettingsRead::Ready(_, map) => hook_badge_from_doc(map, CLAUDE, hookless, rows),
        SettingsRead::Missing(_) if hookless => badge_absent("hookless harness"),
        SettingsRead::Missing(_) => badge("red", "settings.json missing in config_home"),
        SettingsRead::NoHome => {
            if rec.get("hooks") == Some(&Value::Bool(true)) || non_empty_len(rec.get("hooks")).is_some() {
                badge("green", "hooks declared on seat record")
            } else if hookless {
                badge_absent("hookless harness")
            } else {
                badge("yellow", "unproven: no config_home set")
            }
        }
    }
}

pub(crate) fn eval_skills(
    rec: &Map<String, Value>,
    config_home: Option<&str>,
    culture: &Culture,
    cached_hub: Option<&HubSnapshot>,
) -> Value {
    if rec.get("skills") == Some(&Value::Bool(false)) {
        return badge("red", "skills disabled on seat record");
    }
    let (dir, source) = if str_opt(rec, "harness") == Some("vendor-cli") {
        if let Some(home) = culture.skills_home(rec) {
            (home.join("skills"), "vendor cli")
        } else if let Some(ch) = config_home {
            (Path::new(ch).join("skills"), "config_home")
        } else if culture.user_home.is_none() {
            return badge("yellow", "unproven: vendor skills home not loaded by this walk");
        } else {
            return badge("red", "no skills home for this vendor cli in seats.vendor_cli_skills_home");
        }
    } else if let Some(ch) = config_home {
        (Path::new(ch).join("skills"), "config_home")
    } else if let Some(home) = culture.user_home.as_deref() {
        (home.join(".claude").join("skills"), "user home")
    } else {
        return if rec.get("skills") == Some(&Value::Bool(true)) || non_empty_len(rec.get("skills")).is_some() {
            badge("green", "skills declared on seat record")
        } else {
            badge("yellow", "unproven: no config_home set")
        };
    };

    let meta = match fs::symlink_metadata(&dir) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return badge("red", format!("skills directory missing ({source})")),
        Err(e) => return badge("red", format!("skills dir unreadable: {e}")),
    };
    let is_link = meta.file_type().is_symlink();
    if is_link {
        match fs::metadata(&dir) {
            Ok(target) if target.is_dir() => {}
            Ok(_) => return badge("red", "skills symlink does not point to a directory"),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return badge("red", "skills symlink target missing"),
            Err(e) => return badge("red", format!("skills symlink unreadable: {e}")),
        }
    } else if !meta.is_dir() {
        return badge("red", "skills path is not a regular directory");
    }
    let suffix = if is_link { " (symlink)" } else { "" };

    let owned_hub;
    let hub_snap = match cached_hub {
        Some(snap) => Some(snap),
        None => {
            owned_hub = culture.hub.as_deref().and_then(HubSnapshot::load);
            owned_hub.as_ref()
        }
    };
    // Fast path: a symlink resolving directly to the cached canonical hub reuses its already-read skill set.
    if is_link {
        if let Some(snap) = hub_snap {
            if let Some(hub_real) = snap.real.as_deref() {
                if fs::canonicalize(&dir).ok().as_deref() == Some(hub_real) {
                    let n = snap.names.len();
                    return badge("green", format!("{n} of the hub's {n} culture skill(s) in {source}/skills{suffix}"));
                }
            }
        }
    }

    let names = match read_skill_names(&dir) {
        Ok(n) => n,
        Err(e) => return badge("red", format!("skills dir unreadable: {e}")),
    };
    if names.is_empty() {
        return badge("red", format!("no skill by name in {source}/skills{suffix}"));
    }
    if let Some(snap) = hub_snap {
        let have = names.intersection(&snap.names).count();
        let color = if have == snap.names.len() { "green" } else { "yellow" };
        return badge(color, format!("{have} of the hub's {} culture skill(s) in {source}/skills{suffix}", snap.names.len()));
    }
    badge("green", format!("{} skill(s) by name in {source}/skills{suffix}", names.len()))
}

fn has_assistant_key(servers: Option<&Value>, name: &str) -> bool {
    !name.is_empty()
        && servers
            .and_then(Value::as_object)
            .is_some_and(|m| m.keys().any(|k| k.eq_ignore_ascii_case(name)))
}

fn assistant_suffix(named: bool, culture: &Culture) -> String {
    if culture.assistant_name.is_empty() {
        return String::new();
    }
    match (named, culture.assistant_on_path) {
        (true, _) => format!(", {} named", culture.assistant_name),
        (false, true) => format!(", {} not named (it is on PATH)", culture.assistant_name),
        (false, false) => format!(", {} neither named nor on PATH", culture.assistant_name),
    }
}

/// Extract server names from Codex `config.toml` `[mcp_servers.<name>]` table headers (bounded, no secrets read).
fn codex_toml_mcp_servers(bytes: &[u8]) -> Result<BTreeSet<String>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("invalid UTF-8: {e}"))?;
    let mut names = BTreeSet::new();
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if !line.starts_with('[') || line.starts_with("[[") {
            continue;
        }
        let Some(end) = line.find(']') else { continue };
        let header = line[1..end].trim();
        let Some(rest) = header.strip_prefix("mcp_servers.") else { continue };
        let rest = rest.trim();
        let name = if let Some(after) = rest.strip_prefix('"') {
            after.split('"').next().unwrap_or("")
        } else if let Some(after) = rest.strip_prefix('\'') {
            after.split('\'').next().unwrap_or("")
        } else {
            rest.split('.').next().unwrap_or("").trim()
        };
        if !name.is_empty() {
            names.insert(name.to_owned());
        }
    }
    Ok(names)
}

fn read_json_allow_empty(path: &Path, max_bytes: usize) -> Result<Option<Option<Map<String, Value>>>, String> {
    let Some(bytes) = read_file_bounded(path, max_bytes)? else {
        return Ok(None);
    };
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(Some(None));
    }
    match serde_json::from_slice::<Value>(&bytes) {
        Ok(Value::Object(map)) => Ok(Some(Some(map))),
        Ok(_) => Err(format!("{} is not a JSON object", path.display())),
        Err(e) => Err(format!("{} invalid JSON: {e}", path.display())),
    }
}

/// An OpenCode seat's MCP servers: `mcp.servers` (v2) or `mcp` (v1) in its own config folder, the only user-level config
/// it reads. Its `.jsonc` may hold comments, which this strict read cannot prove either way.
fn opencode_mcps(home: &OpenCodeHome, max_bytes: usize, culture: &Culture) -> Value {
    let mut unproven = None;
    for label in ["opencode.json", "opencode.jsonc"] {
        match read_json_doc(&home.config.join(label), max_bytes) {
            Ok(Some(map)) => {
                let mcp = map.get("mcp");
                let servers = mcp.and_then(|m| m.get("servers")).or(mcp);
                if let Some(n) = non_empty_len(servers) {
                    return badge("green", format!("{n} MCP server(s) in {label}{}", assistant_suffix(has_assistant_key(servers, &culture.assistant_name), culture)));
                }
            }
            Ok(None) => {}
            Err(why) if label == "opencode.jsonc" && why.contains("invalid JSON") => {
                unproven = Some(format!("unproven: {label} does not read as plain JSON (comments?)"));
            }
            Err(why) => return badge("red", format!("{label} unreadable: {why}")),
        }
    }
    match unproven {
        Some(why) => badge("yellow", why),
        None => badge_standing(format!("no MCP servers configured{}", assistant_suffix(false, culture))),
    }
}

struct McpCtx<'a> {
    rec: &'a Map<String, Value>,
    config_home: Option<&'a str>,
    worktree: Option<&'a str>,
    max_bytes: usize,
    culture: &'a Culture,
}

pub(crate) fn eval_mcps(
    rec: &Map<String, Value>,
    config_home: Option<&str>,
    worktree: Option<&str>,
    settings: &SettingsRead,
    max_bytes: usize,
    culture: &Culture,
    opencode: Option<&OpenCodeHome>,
) -> Value {
    if rec.get("mcps") == Some(&Value::Bool(false)) {
        return badge("red", "MCPs disabled on seat record");
    }
    if let Some(home) = opencode {
        return opencode_mcps(home, max_bytes, culture);
    }
    let family = fleetd_seats::recipe::program_row(rec)
        .filter(|f| f.mcp.is_some())
        .or_else(|| {
            str_opt(rec, "agent_cmd").is_none().then(|| {
                str_opt(rec, "cli")
                    .or_else(|| str_opt(rec, "family"))
                    .and_then(fleetd_seats::recipe::row_named)
            })?
        });
    if let Some(why) = family.and_then(|f| f.mcp).and_then(|m| m.none) {
        return badge_absent(format!("{why}{}", assistant_suffix(false, culture)));
    }
    let ctx = McpCtx { rec, config_home, worktree, max_bytes, culture };
    match settings {
        SettingsRead::Broken(why) => unreadable_hook_badge("settings.json", why),
        SettingsRead::Ready(dir, map) => match non_empty_len(map.get("mcpServers")) {
            Some(n) => badge(
                "green",
                format!("{n} MCP server(s) in settings.json{}", assistant_suffix(has_assistant_key(map.get("mcpServers"), &culture.assistant_name), culture)),
            ),
            None => mcp_files(&ctx, Some(dir.as_path()), false),
        },
        SettingsRead::Missing(dir) => mcp_files(&ctx, Some(dir.as_path()), true),
        SettingsRead::NoHome => {
            let mut any_present = false;
            if let Some(v) = check_vendor_mcps(&ctx, None, &mut any_present) {
                return v;
            }
            if rec.get("mcps") == Some(&Value::Bool(true)) || non_empty_len(rec.get("mcps")).is_some() {
                badge("green", "MCPs declared on seat record")
            } else {
                badge("yellow", "unproven: no config_home set")
            }
        }
    }
}

/// What [`check_claude_json`] reads of a `.claude.json`: the names of its servers and of its projects' that have some.
fn server_names(map: &Map<String, Value>) -> Map<String, Value> {
    let names = |servers: Option<&Value>| match servers {
        Some(Value::Object(m)) if !m.is_empty() => Some(Value::Object(m.keys().map(|k| (k.clone(), Value::Null)).collect())),
        Some(Value::Array(a)) if !a.is_empty() => Some(Value::Array(vec![Value::Null; a.len()])),
        _ => None,
    };
    let mut out: Map<String, Value> = names(map.get("mcpServers")).map(|n| ("mcpServers".to_owned(), n)).into_iter().collect();
    let projects: Map<String, Value> = map.get("projects").and_then(Value::as_object).into_iter().flatten()
        .filter_map(|(at, p)| Some((at.clone(), serde_json::json!({ "mcpServers": names(p.get("mcpServers"))? })))).collect();
    if !projects.is_empty() {
        out.insert("projects".to_owned(), Value::Object(projects));
    }
    out
}

/// [`server_names`] of the file at `path`, held by its stamp.
fn claude_json_names(path: &Path, max_bytes: usize) -> Result<Option<Arc<Map<String, Value>>>, String> {
    type Names = std::collections::HashMap<PathBuf, (FileStamp, Arc<Map<String, Value>>)>;
    static HELD: OnceLock<Mutex<Names>> = OnceLock::new();
    let held = || HELD.get_or_init(Mutex::default).lock().unwrap_or_else(|e| e.into_inner());
    let before = FileStamp::of_file(path).filter(|s| s.len <= max_bytes as u64);
    if let Some((_, names)) = held().get(path).filter(|(s, _)| Some(*s) == before) {
        return Ok(Some(Arc::clone(names)));
    }
    let Some(map) = crate::seat_card::read_json_unheld(path, max_bytes)? else { return Ok(None) };
    let names = Arc::new(server_names(&map));
    if let Some(stamp) = before.filter(|s| FileStamp::of_file(path) == Some(*s)) {
        let mut held = held();
        if held.len() >= CLAUDE_JSON_HELD && !held.contains_key(path) {
            held.clear();
        }
        held.insert(path.to_path_buf(), (stamp, Arc::clone(&names)));
    }
    Ok(Some(names))
}
const CLAUDE_JSON_HELD: usize = 2048;

fn check_claude_json(ctx: &McpCtx<'_>, path: &Path, label: &str, any_present: &mut bool) -> Option<Value> {
    match claude_json_names(path, ctx.max_bytes) {
        Ok(Some(map)) => {
            *any_present = true;
            if let Some(n) = non_empty_len(map.get("mcpServers")) {
                return Some(badge(
                    "green",
                    format!("{n} MCP server(s) in {label}{}", assistant_suffix(has_assistant_key(map.get("mcpServers"), &ctx.culture.assistant_name), ctx.culture)),
                ));
            }
            let proj_servers = ctx
                .worktree
                .and_then(|wt| map.get("projects").and_then(Value::as_object).and_then(|ps| ps.get(wt)))
                .and_then(Value::as_object)
                .and_then(|p| p.get("mcpServers"));
            if let Some(n) = non_empty_len(proj_servers) {
                return Some(badge(
                    "green",
                    format!("{n} MCP server(s) in {label} (project){}", assistant_suffix(has_assistant_key(proj_servers, &ctx.culture.assistant_name), ctx.culture)),
                ));
            }
            None
        }
        Ok(None) => None,
        Err(why) => Some(badge("red", format!("{label} unreadable: {why}"))),
    }
}

fn check_mcp_config_paths(ctx: &McpCtx<'_>, paths: [Option<PathBuf>; 2], any_present: &mut bool) -> Option<Value> {
    let mut seen: Vec<PathBuf> = Vec::new();
    for path in paths.into_iter().flatten() {
        if seen.contains(&path) {
            continue;
        }
        seen.push(path.clone());
        match read_json_allow_empty(&path, ctx.max_bytes) {
            Ok(Some(Some(map))) => {
                *any_present = true;
                let servers = map.get("mcpServers");
                if let Some(n) = non_empty_len(servers) {
                    return Some(badge(
                        "green",
                        format!("{n} MCP server(s) in mcp_config.json{}", assistant_suffix(has_assistant_key(servers, &ctx.culture.assistant_name), ctx.culture)),
                    ));
                }
            }
            Ok(Some(None)) => *any_present = true,
            Ok(None) => {}
            Err(why) => return Some(badge("red", format!("mcp_config.json unreadable: {why}"))),
        }
    }
    None
}

fn check_vendor_mcps(ctx: &McpCtx<'_>, dir: Option<&Path>, any_present: &mut bool) -> Option<Value> {
    let cli = vendor_cli_word(ctx.rec);
    let user_home = ctx.culture.user_home.as_deref();
    let vendor_home = (str_opt(ctx.rec, "harness") == Some("vendor-cli"))
        .then(|| ctx.culture.skills_home(ctx.rec))
        .flatten();
    let cfg_pb = ctx.config_home.map(PathBuf::from);
    let mut seen: Vec<PathBuf> = Vec::new();
    let mut mark = |p: PathBuf| -> Option<PathBuf> {
        if seen.contains(&p) { None } else { seen.push(p.clone()); Some(p) }
    };

    match cli {
        Some("agy") => check_mcp_config_paths(
            ctx,
            [
                vendor_home.as_ref().map(|h| h.join("mcp_config.json")),
                user_home.map(|h| h.join(".gemini/config/mcp_config.json")),
            ],
            any_present,
        ),
        Some("devin") => check_mcp_config_paths(
            ctx,
            [
                cfg_pb.as_ref().map(|h| h.join("mcp_config.json")),
                vendor_home.as_ref().map(|h| h.join("mcp_config.json")),
            ],
            any_present,
        ),
        Some("cursor") => {
            let candidates = [
                user_home.map(|h| (h.join(".cursor/mcp.json"), ".cursor/mcp.json")),
                ctx.worktree.map(|wt| (Path::new(wt).join(".cursor/mcp.json"), "worktree/.cursor/mcp.json")),
            ];
            for (path, label) in candidates.into_iter().flatten() {
                let Some(path) = mark(path) else { continue };
                match read_json_doc(&path, ctx.max_bytes) {
                    Ok(Some(map)) => {
                        *any_present = true;
                        let servers = map.get("mcpServers");
                        let n = servers.map_or_else(|| map.len(), |s| non_empty_len(Some(s)).unwrap_or(0));
                        if n > 0 {
                            let named = servers.map_or_else(
                                || map.keys().any(|k| !ctx.culture.assistant_name.is_empty() && k.eq_ignore_ascii_case(&ctx.culture.assistant_name)),
                                |s| has_assistant_key(Some(s), &ctx.culture.assistant_name),
                            );
                            return Some(badge("green", format!("{n} MCP server(s) in {label}{}", assistant_suffix(named, ctx.culture))));
                        }
                    }
                    Ok(None) => {}
                    Err(why) => return Some(badge("red", format!("{label} unreadable: {why}"))),
                }
            }
            None
        }
        Some("grok") => user_home
            .map(|h| h.join(".claude.json"))
            .filter(|path| dir.map(|d| d.join(".claude.json")).as_deref() != Some(path.as_path()))
            .and_then(|path| check_claude_json(ctx, &path, "~/.claude.json", any_present)),
        Some("codex") => {
            let paths = [
                cfg_pb.as_ref().map(|h| h.join("config.toml")),
                user_home.map(|h| h.join(".codex/config.toml")),
            ];
            for path in paths.into_iter().flatten().filter_map(&mut mark) {
                match read_file_bounded(&path, ctx.max_bytes) {
                    Ok(Some(bytes)) => {
                        *any_present = true;
                        match codex_toml_mcp_servers(&bytes) {
                            Ok(servers) if !servers.is_empty() => {
                                let named = servers.iter().any(|k| !ctx.culture.assistant_name.is_empty() && k.eq_ignore_ascii_case(&ctx.culture.assistant_name));
                                return Some(badge(
                                    "green",
                                    format!("{} MCP server(s) in config.toml{}", servers.len(), assistant_suffix(named, ctx.culture)),
                                ));
                            }
                            Ok(_) => {}
                            Err(why) => return Some(badge("red", format!("config.toml unreadable: {why}"))),
                        }
                    }
                    Ok(None) => {}
                    Err(why) => return Some(badge("red", format!("config.toml unreadable: {why}"))),
                }
            }
            None
        }
        _ => None,
    }
}

fn mcp_files(ctx: &McpCtx<'_>, dir: Option<&Path>, settings_missing: bool) -> Value {
    let mut any_present = false;
    if let Some(dir) = dir.filter(|d| !d.as_os_str().is_empty()) {
        if let Some(v) = check_claude_json(ctx, &dir.join(".claude.json"), ".claude.json", &mut any_present) {
            return v;
        }
    }
    if let Some(v) = check_vendor_mcps(ctx, dir, &mut any_present) {
        return v;
    }
    let mut candidates = Vec::new();
    if let Some(dir) = dir.filter(|d| !d.as_os_str().is_empty()) {
        candidates.push((dir.join("mcp.json"), "mcp.json"));
        candidates.push((dir.join(".mcp.json"), ".mcp.json"));
    }
    if let Some(wt) = ctx.worktree {
        candidates.push((Path::new(wt).join(".mcp.json"), "worktree/.mcp.json"));
    }
    for (path, label) in candidates {
        match read_json_doc(&path, ctx.max_bytes) {
            Ok(Some(map)) => {
                any_present = true;
                let servers = map.get("mcpServers");
                let n = servers.map_or_else(|| map.len(), |s| non_empty_len(Some(s)).unwrap_or(0));
                if n > 0 {
                    let named = servers.map_or_else(
                        || map.keys().any(|k| !ctx.culture.assistant_name.is_empty() && k.eq_ignore_ascii_case(&ctx.culture.assistant_name)),
                        |s| has_assistant_key(Some(s), &ctx.culture.assistant_name),
                    );
                    return badge("green", format!("{n} MCP server(s) in {label}{}", assistant_suffix(named, ctx.culture)));
                }
            }
            Ok(None) => {}
            Err(why) => return badge("red", format!("{label} unreadable: {why}")),
        }
    }
    let devin = vendor_cli_word(ctx.rec) == Some("devin");
    if devin && ctx.culture.hook_rows.as_ref().is_some_and(|rows| !rows.gives_devin_mcps()) {
        badge("green", "does not apply: this estate gives Devin seats no MCP server (seats.devin_mcp_servers names none)")
    } else if settings_missing && !any_present {
        badge("red", format!("no settings.json or mcp.json in config_home{}", assistant_suffix(false, ctx.culture)))
    } else if devin {
        // fleet writes Devin's MCP file itself (seats.devin_mcp_servers), so an empty one is not a settled fact.
        badge("yellow", format!("no MCP servers configured{}", assistant_suffix(false, ctx.culture)))
    } else {
        badge_standing(format!("no MCP servers configured{}", assistant_suffix(false, ctx.culture)))
    }
}

#[cfg(test)]
mod hub_cache_tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    static SEQ: AtomicU64 = AtomicU64::new(0);

    #[test]
    fn hub_snapshot_caches_settled_dir_and_invalidates_on_skill_add_or_remove() {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("fleet-hub-cache-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for name in ["alpha", "beta", "gamma"] {
            let d = root.join(name);
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join("SKILL.md"), "# skill\n").unwrap();
        }
        let _clk = fleetd_infra::time::advance_test_clock(Duration::from_secs(5));

        let (cold, hit0) = HubSnapshot::load_counted(&root);
        assert!(!hit0, "first load must populate cache");
        let cold_snap = cold.expect("hub snapshot");
        assert_eq!(cold_snap.names.len(), 3);

        let (warm, hit1) = HubSnapshot::load_counted(&root);
        assert!(hit1, "repeat load on unchanged settled hub must hit cache");
        assert_eq!(warm, Some(cold_snap.clone()));

        // Adding a skill directory changes hub mtime/ctime -> immediate invalidation.
        let delta = root.join("delta");
        fs::create_dir_all(&delta).unwrap();
        fs::write(delta.join("SKILL.md"), "# delta\n").unwrap();
        // Bump hub mtime forward in case coarse FS tick matched creation time.
        let (after_add, hit2) = HubSnapshot::load_counted(&root);
        assert!(!hit2, "adding a skill must miss the stale cache entry");
        let after_add_snap = after_add.expect("updated hub snapshot");
        assert_eq!(after_add_snap.names.len(), 4);
        assert!(after_add_snap.names.contains("delta"));

        fs::remove_dir_all(&delta).unwrap();
        let (after_rm, _) = HubSnapshot::load_counted(&root);
        assert_eq!(after_rm.expect("post-remove snapshot").names.len(), 3);

        let _ = fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod claude_json_held_tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn rchar() -> u64 {
        std::fs::read_to_string("/proc/thread-self/io")
            .expect("/proc/thread-self/io")
            .lines()
            .find_map(|l| l.strip_prefix("rchar:")?.trim().parse::<u64>().ok())
            .expect("rchar")
    }

    // danger: revert: without it the per-fill `.claude.json` re-read returns unseen — the fleetd-console-fill lever.
    #[test]
    fn claude_json_names_holds_an_unsettled_file_by_stamp() {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("fleet-demosb-claude-json-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(".claude.json");
        // ~256 KiB around two named servers: big enough that one whole-file read shows plainly in rchar.
        let doc = serde_json::json!({
            "mcpServers": {"alpha": {}, "beta": {}},
            "projects": {"/w": {"mcpServers": {"gamma": {}}}},
            "pad": "x".repeat(256 * 1024),
        });
        fs::write(&path, serde_json::to_vec(&doc).unwrap()).unwrap();
        let size = fs::metadata(&path).unwrap().len();
        assert!(size > 200 * 1024, "the fixture .claude.json is {size} B");

        // Seconds old: inside the racy window, unsettled — the state every live account home is in on a fill.
        let first = claude_json_names(&path, 8 << 20).unwrap().expect("names");
        assert!(first.get("mcpServers").and_then(Value::as_object).is_some_and(|m| m.len() == 2), "{first:?}");

        // Repeat calls on the unchanged file pay no read at all.
        let before = rchar();
        for _ in 0..5 {
            let again = claude_json_names(&path, 8 << 20).unwrap().expect("names");
            assert_eq!(again, first);
        }
        let held = rchar().saturating_sub(before);
        assert!(held < 32 * 1024, "repeat calls on an unchanged {size} B .claude.json read {held} B");

        // Control: a rewrite moves the stamp and is read again — real input, not a dead hold.
        let mut moved = doc.clone();
        moved["mcpServers"]["delta"] = serde_json::json!({});
        fs::write(&path, serde_json::to_vec(&moved).unwrap()).unwrap();
        let before = rchar();
        let names = claude_json_names(&path, 8 << 20).unwrap().expect("names");
        let reread = rchar().saturating_sub(before);
        assert!(reread > size / 2, "control: a rewritten {size} B .claude.json read only {reread} B");
        let servers = names.get("mcpServers").and_then(Value::as_object).expect("mcpServers");
        assert!(servers.contains_key("delta"), "{names:?}");

        let _ = fs::remove_dir_all(&dir);
    }
}
