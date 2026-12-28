//! Call scalars, memoized fact host, path/shell readers, per-fact byte caps,
//! and live fact readers covering all 44 hosted TypeScript rules.

pub mod capacity_hubcost;
pub mod file_write;
mod attribution_clean;
pub mod git;
mod git_attribution;
pub mod lane_spawn;
pub mod lane_stop;
pub mod mcp_call;
mod reply_cache;
pub mod path_log;
pub(crate) mod memory;
pub mod mood;
pub(crate) mod owed_by;
pub mod refocus_goal;
pub(crate) mod ownerwords;
pub mod saiddone;
pub mod seat;
pub mod state_claim;
mod unlanded;
mod workplace;

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::UNIX_EPOCH;

use fleetd_infra::time::UtcTimestamp;
use fleetd_store::settings::products::Resolved;
use serde_json::{Map, Value};

use crate::door_store::DoorStoreWarmService;
use crate::host::{FactHost, Json};
use crate::shellread::{self, Read as ShellRead, ShellReadConfig};
use crate::{Event, Object};
pub(crate) use fleetd_infra::json::truthy;

pub use attribution_clean::census as attribution_clean_census;
pub use fleetd_infra::shell::is_py_space;

/// Built-in fact names answered directly by [`CallFactHost::read_uncached`].
pub const BUILTIN_FACT_NAMES: &[&str] = &[
    "payload",
    "env",
    "setting",
    "shell.parse",
    "shell.read",
    "shell.python",
    "path.realpath",
    "path.stat",
    "path.read",
    "path.sha256",
    "path.entries",
    "path.listdir",
    "path.walk",
    "friction.bypass_prefix",
];


/// Python truthiness of a JSON value (`payload.get(key) or default`).
/// The scalars of one hook call, resolved once before any rule runs.
#[derive(Debug, Clone, PartialEq)]
pub struct Scalars {
    pub event: Value,
    pub tool: Value,
    pub command: Option<String>,
    pub cwd: Option<String>,
    pub seat: Option<String>,
    pub target: Option<String>,
}

impl Scalars {
    /// The scalars of one served call: its payload's, with the seat its caller's key proves (crate::Bound, set once by
    /// the duty from fleetd_infra Call::seat), never a seat the payload names. The chain and every fact host read these.
    pub fn of_call(call: &crate::Call) -> Self {
        Self::from_payload_with_seat(call.event(), call.payload(), call.bound().map(|b| b.seat.as_str()))
    }

    /// Extract scalars from the canonical event, payload, and explicitly authenticated seat.
    pub fn from_payload_with_seat(event: Event, payload: &Object, seat: Option<&str>) -> Self {
        let command = payload
            .get("tool_input")
            .and_then(|input| input.get("command"))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);

        let event_val = match payload.get("hook_event_name") {
            Some(value) if truthy(value) => value.clone(),
            _ => Value::String(event.as_str().to_string()),
        };

        let tool = match payload.get("tool_name") {
            Some(value) if truthy(value) => value.clone(),
            _ if command.as_deref().is_some_and(|c| !c.is_empty()) => {
                Value::String("Bash".to_string())
            }
            _ => Value::Null,
        };

        let cwd = payload
            .get("cwd")
            .and_then(Value::as_str)
            .filter(|c| c.starts_with('/'))
            .map(ToOwned::to_owned);

        let target = if matches!(tool.as_str(), Some("NotebookEdit")) {
            payload
                .get("tool_input")
                .and_then(|input| input.get("notebook_path"))
                .and_then(Value::as_str)
                .filter(|p| !p.is_empty())
                .map(ToOwned::to_owned)
        } else if tool.as_str().is_some_and(|t| t.starts_with(crate::facts::mcp_call::PREFIX)) {
            // An MCP tool's arguments are its server's own schema: its file is any one of the keys a server names
            // (`path`, `file_path`, ...), read once here and reused by the rule.
            payload
                .get("tool_input")
                .and_then(crate::facts::mcp_call::named_path)
        } else {
            payload
                .get("tool_input")
                .and_then(|input| input.get("file_path"))
                .and_then(Value::as_str)
                .filter(|p| !p.is_empty())
                .map(ToOwned::to_owned)
        };

        Self {
            event: event_val,
            tool,
            command,
            cwd,
            seat: seat.map(ToOwned::to_owned),
            target,
        }
    }

    /// Character (code-point) count of `command`, or `None` when absent.
    pub fn command_chars(&self) -> Option<usize> {
        self.command.as_deref().map(|c| c.chars().count())
    }

    /// Every scalar except `command` (passed separately to `prelude.js` `scalars(header, command)`).
    pub fn header_json(&self) -> Value {
        let opt_str = |v: &Option<String>| {
            v.as_deref()
                .map_or(Value::Null, |s| Value::String(s.to_string()))
        };
        let mut map = Map::new();
        map.insert("event".into(), self.event.clone());
        map.insert("tool".into(), self.tool.clone());
        map.insert(
            "command_chars".into(),
            self.command_chars()
                .map_or(Value::Null, |n| Value::Number((n as u64).into())),
        );
        map.insert("cwd".into(), opt_str(&self.cwd));
        map.insert("seat".into(), opt_str(&self.seat));
        map.insert("target".into(), opt_str(&self.target));
        Value::Object(map)
    }
}

#[derive(Debug, Clone)]
pub struct FactCaps {
    pub default_json_bytes: usize,
    pub per_fact_json_bytes: BTreeMap<String, usize>,
    pub path_read_max_bytes: u64,
    pub shell_read: ShellReadConfig,
}

impl Default for FactCaps {
    fn default() -> Self {
        let per_fact: &[(&str, usize)] = &[
            ("setting", 64 << 10), ("path.stat", 1 << 10), ("path.read", 1 << 20), ("path.sha256", 256), ("lanes.unlanded", 1 << 20), ("lanes.content_landed", 256 << 10), ("path.entries", 64),
            ("path.listdir", 2 << 20), ("path.walk", 4 << 20), ("shell.parse", 4 << 20), ("shell.read", 4 << 20), ("env", 8 << 10),
            ("payload", 1 << 20), ("git.calls", 256 << 10), ("git.head", 4 << 10), ("git.push_words", 256 << 10),
            ("git.worktree", 1 << 10), ("git.stash_top", 8 << 10), ("git.common_dir", 4 << 10), ("git.remote_slugs", 16 << 10), ("git.push_to", 16 << 10),
            ("git.checked_out_ref", 4 << 10), ("git.clean_ff", 4 << 10), ("public.known", 256 << 10), ("shared.top", 4 << 10), ("shared.opted_in", 1 << 10), ("shared.followed", 4 << 10), ("shared.tracked", 4 << 10),
            ("git.ignored", 1 << 10), ("git.tracked", 1 << 10), ("claims.state", 1 << 20), ("git.rev_parse", 4 << 10), ("git.published_tips", 256 << 10),
            ("git.other_remote_tips", 256 << 10), ("git.scan_commits", 64 << 10), ("git.path_log", 64 << 10), ("stop.context", 256 << 10), ("stop.turn_owner", 64), ("chat.inbox", 64 << 10),
            ("chat.beacon", 16 << 10),
            ("stop.reply_data", 256 << 10), ("seat.of", 1 << 10),
            ("seat.chat_name", 1 << 10), ("seat.chat_session", 1 << 10), ("sessionstart.answer", 8 << 10), ("compaction.carry", 64 << 10),
            ("directives.scope_note", 4 << 10), ("directives.prompt_lines", 16 << 10), ("ownerask.prompt_lines", 4 << 10),
            ("interrupts.take", 32 << 10), ("lane.rows", 64 << 10), ("lane.dirty", 16 << 10), ("hosts.sends", 16 << 10),
            ("store.gloss", 8 << 10), ("state.session", 32 << 10), ("owedasks.due", 256 << 10),
            ("owedasks.reviews", 256 << 10), ("owedasks.invites", 256 << 10), ("chatdelivery.entry", 16 << 10), ("chatdelivery.heads", 1 << 10),
            ("chatdelivery.rest", 1 << 10), ("saecho.pending", 1 << 10), ("chatdelivery.helper_line", 1 << 10), ("door.store_routes", 64 << 10), ("door.store_entries", 64 << 10),
            ("door.said", 4 << 10), ("door.unread_routes", 4 << 10), ("door.sensor_admit", 4 << 10), ("fab.node", 1 << 10),
            ("subagents.resumes", 1 << 10), ("subagents.full", 1 << 10), ("subagents.live", 8 << 10), ("subagent_cap.qualification", 16 << 10), ("subagent_cap.limit", 4 << 10),
            ("familylanes.share", 4 << 10), ("capacity.sendable", 16 << 10), ("friction.bypass_prefix", 1 << 10), ("friction.passes", 4 << 10), ("clock.owner_tomorrow", 1 << 10), ("clock.time", 64),
            ("saiddone.turn", 8 << 20), ("saiddone.state", 1 << 20), ("saiddone.clock_due_at", 64), ("proxy.qualified_width_bound", 64),
            ("transcript.inside", 1 << 10), ("transcript.model", 4 << 10), ("pkill.matches_empty", 1 << 10), ("pkill.euid", 64),
            ("pkill.reach", 64), ("ownerwords.find", 16 << 10), ("ownerwords.nearest", 16 << 10), ("ownerwords.asked", 16 << 10), ("ownerwords.names", 4 << 10), ("quote.key", 64),
            ("angles.named", 1 << 10), ("pane.tables", 16 << 10), ("pane.target", 4 << 20), ("pane.agent", 1 << 10),
            ("pane.composer", 64 << 10), ("pane.present", 4 << 10), ("pane.custody", 64), ("caller.cwd", 4 << 10), ("caller.lineage", 1 << 10), ("disk.held", 4 << 10), ("git.lock_held", 1 << 10),
            ("skill.automatic", 64), ("beacon.stopped", 16 << 10), ("beacon.wake_state", 16 << 10),
            ("hubcost.unit_main_pids", 16 << 10), ("hubcost.release_daemons", 4 << 10), ("hubcost.script_spawns", 4 << 20),
            ("hubcost.unit_glob", 16 << 10),
            ("shell.python", 4 << 20), ("width.room", 1 << 10),
        ];
        Self {
            default_json_bytes: 64 << 10,
            per_fact_json_bytes: per_fact.iter().map(|(n, c)| ((*n).to_string(), *c)).collect(),
            path_read_max_bytes: 768 << 10,
            shell_read: ShellReadConfig::default(),
        }
    }
}

impl FactCaps {
    pub fn cap_for(&self, fact: &str) -> usize {
        self.per_fact_json_bytes
            .get(fact)
            .copied()
            .unwrap_or(self.default_json_bytes)
    }
}

type WaiterMemoKey = (PathBuf, String);
type WaiterMemoVal = Result<Option<(i32, u64)>, (std::io::ErrorKind, String)>;

/// Shared read-only context for one hook call's live fact readers.
pub struct LiveFactContext {
    pub global_dir: PathBuf,
    pub state_root: PathBuf,
    pub scalars: Scalars,
    pub payload: crate::payload::Payload,
    pub environ: BTreeMap<String, String>,
    pub settings: Arc<BTreeMap<String, Value>>,
    pub caps: Arc<FactCaps>,
    pub now_epoch: f64,
    pub door_store: Option<Arc<DoorStoreWarmService>>,
    /// Optional git binary override for in-process callers (`None` runs `git` on PATH).
    pub git_bin: Option<PathBuf>,
    /// The chat store the chat duty serves, when the front wired it in ([`crate::chatdelivery`]).
    chat_dir: Option<PathBuf>,
    /// A SessionStart's caller as the duty read it, and the front's seam (`crate::sessionstart`); none: no key, no seat.
    session_start: Option<(Arc<crate::sessionstart::Caller>, Option<crate::sessionstart::SessionStartSeams>)>,
    /// The daemon's HOME for the seen ledger, distinct from the calling process's HOME in `environ`.
    session_start_home: Option<String>,
    /// A live Stop's reads record: the Stop facts tap what they answer into it ([`crate::settle::stopreads`]).
    pub(crate) stop_reads: Option<Arc<crate::settle::stopreads::ReadsRec>>,
    /// The call's staged after-work ([`crate::Call`]): a reader that must write once the answer has left puts it here.
    pub(crate) staged: Option<Arc<std::sync::Mutex<Vec<crate::effects::ValidatedEffect>>>>,
    /// The binding the front proved for the call's key ([`crate::Call`]).
    pub(crate) bound: Option<crate::Bound>,
    /// The hook call's remaining wall deadline from the duty, when bounded.
    pub(crate) deadline: Option<std::time::Instant>,
    /// When the call's first `state.read` began: every read of one act shares its budget from here (facts/state_claim.rs).
    pub(crate) state_read_first: std::sync::Mutex<Option<std::time::Instant>>,
    /// The hook client's kernel-attested pid ([`crate::Call`]), the `caller.lineage` fact's root; none: an empty tree.
    pub(crate) caller_pid: Option<i32>,
    /// Whether the answer may change what the call runs ([`crate::adapters::may_change_input`]).
    pub(crate) may_change_input: bool,
    /// The host's store-backed pinned lane ([`crate::pinnedlane::PinnedSource`]), which the power-compact rules
    /// restore reads; none (tests, an unwired host): the restore is empty.
    pub(crate) lane: Option<Arc<crate::pinnedlane::PinnedSource>>,
    pub(crate) fallback_root: Arc<OnceLock<PathBuf>>,
    /// Duty 8's shared resident task fold (`ChainConfig::tasks`), set by `HooksDuty::with_friction_tasks`.
    pub(crate) tasks: Arc<OnceLock<Arc<fleetd_tasks::Tasks>>>,
    /// Per-call memo of `beacon.stopped` so `beacon.wake_state` can verify the `beacon-stopped` latch
    /// without re-reading `.stopped.json`.
    pub(crate) beacon_stopped_cache: std::sync::Mutex<Option<(String, Value)>>,
    /// Per-call memo of `live_waiter` so `chat.inbox` and `chat.beacon` inside one Stop share one `/proc` walk.
    pub(crate) waiter_cache: std::sync::Mutex<HashMap<WaiterMemoKey, WaiterMemoVal>>,
    /// Per-call stat-validated memo of parsed git configs (including unsettled configs) so multiple rungs
    /// inside one hook call (`shared.top`, `git.remote_slugs`, `git.push_to`, `git.ignored`, `lane.lease_record`)
    /// read `.git/config` once without caching unsettled files across calls.
    pub(in crate::facts) git_configs: std::sync::Mutex<HashMap<PathBuf, (fleetd_infra::filecache::FileStamp, Arc<git::CachedGitConfig>)>>,
    /// Per-call memo of `sessionstart.answer` so `compaction.carry` reuses the answer already built by `session-start`.
    pub(crate) sessionstart_answer: OnceLock<Value>,
    /// The credit `git.scan_commits` read in this call, which a later scan that cannot run answers with.
    pub(crate) credit_read: git_attribution::CreditRead,
    shell_cache: OnceLock<Result<ShellRead, String>>,
    handed: OnceLock<crate::payload::Payload>,
}

impl LiveFactContext {
    /// The payload another duty's facts are handed: the call's own, and the seat it speaks for (`_fleet_seat`: the proved one,
    /// else the one its session or environment names, as `seat.of`), whose lanes the census counts past the calling
    /// session's. Made at the first such fact and shared by the rest.
    pub(crate) fn handed_payload(&self) -> &Value {
        self.handed
            .get_or_init(|| {
                let mut payload = self.payload.clone();
                if let Some(seat) = seat::resolved_seat(self) {
                    payload.insert("_fleet_seat".into(), Value::String(seat));
                }
                payload
            })
            .value()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new(
        global_dir: PathBuf,
        state_root: PathBuf,
        scalars: Scalars,
        payload: impl Into<crate::payload::Payload>,
        environ: BTreeMap<String, String>,
        settings: impl Into<Arc<BTreeMap<String, Value>>>,
        caps: impl Into<Arc<FactCaps>>,
        door_store: Option<Arc<DoorStoreWarmService>>,
    ) -> Self {
        let now_epoch = UtcTimestamp::now()
            .map(UtcTimestamp::as_unix_f64)
            .unwrap_or(0.0);
        Self {
            global_dir,
            state_root,
            scalars,
            payload: payload.into(),
            environ,
            settings: settings.into(),
            caps: caps.into(),
            now_epoch,
            door_store,
            git_bin: None,
            chat_dir: None,
            session_start: None,
            session_start_home: None,
            stop_reads: None,
            staged: None,
            bound: None,
            deadline: None,
            state_read_first: std::sync::Mutex::new(None),
            caller_pid: None,
            may_change_input: true,
            lane: None,
            fallback_root: Arc::new(OnceLock::new()),
            tasks: Arc::new(OnceLock::new()),
            beacon_stopped_cache: std::sync::Mutex::new(None),
            waiter_cache: std::sync::Mutex::new(HashMap::new()),
            git_configs: std::sync::Mutex::new(HashMap::new()),
            sessionstart_answer: OnceLock::new(),
            credit_read: git_attribution::CreditRead::default(),
            shell_cache: OnceLock::new(),
            handed: OnceLock::new(),
        }
    }

    /// Read the chat store at `chat_dir` (the chat duty's), where one is wired in.
    pub fn with_chat_dir(mut self, chat_dir: Option<PathBuf>) -> Self {
        self.chat_dir = chat_dir;
        self
    }

    /// Record what the Stop facts answer into `rec`, where the call carries one.
    pub(crate) fn with_stop_reads(mut self, rec: Option<Arc<crate::settle::stopreads::ReadsRec>>) -> Self {
        self.stop_reads = rec;
        self
    }

    /// Stage after-work into the call's `staged` list.
    pub fn with_staged(mut self, staged: Arc<std::sync::Mutex<Vec<crate::effects::ValidatedEffect>>>) -> Self {
        self.staged = Some(staged);
        self
    }

    /// Read the call's proved binding.
    pub(crate) fn with_caller(mut self, bound: Option<crate::Bound>) -> Self {
        self.bound = bound;
        self
    }

    /// Bound fact reads that wait on external I/O to the call's remaining deadline.
    pub(crate) fn with_deadline(mut self, deadline: Option<std::time::Instant>) -> Self { self.deadline = deadline; self }

    /// The hook client's pid, the root of `caller.lineage`.
    pub fn with_caller_pid(mut self, pid: Option<i32>) -> Self { self.caller_pid = pid; self }

    /// The host's pinned lane, for the power-compact rules restore (`compaction.carry`).
    pub(crate) fn with_lane(mut self, lane: Option<Arc<crate::pinnedlane::PinnedSource>>) -> Self {
        self.lane = lane;
        self
    }

    /// The front's bound state root holder, for the fold fallback's rules file.
    pub(crate) fn with_fallback_root(mut self, root: Arc<OnceLock<PathBuf>>) -> Self {
        self.fallback_root = root;
        self
    }

    /// Duty 8's shared resident task fold, avoiding cold `Record::open` reads over `follow.jsonl`.
    pub fn with_tasks(mut self, tasks: Arc<OnceLock<Arc<fleetd_tasks::Tasks>>>) -> Self {
        self.tasks = tasks;
        self
    }

    /// Answer `sessionstart.answer` for `caller` through `seam`, where the duty read one.
    pub fn with_session_start(
        mut self,
        caller: Option<Arc<crate::sessionstart::Caller>>,
        seam: Option<crate::sessionstart::SessionStartSeams>,
        daemon_home: Option<&str>,
    ) -> Self {
        self.session_start = caller.map(|c| (c, seam));
        self.session_start_home = self.session_start.as_ref().and(daemon_home).map(str::to_owned);
        self
    }

    pub(crate) fn session_start(&self) -> (Option<&crate::sessionstart::Caller>, Option<&crate::sessionstart::SessionStartSeams>) {
        match &self.session_start {
            Some((caller, seam)) => (Some(caller.as_ref()), seam.as_ref()),
            None => (None, None),
        }
    }

    pub fn shell_read(&self) -> Result<&ShellRead, String> {
        self.shell_cache.get_or_init(|| self.read_shell(false)).as_ref().map_err(Clone::clone)
    }

    /// The call's command read anew; `dirs_on_disk` as in [`ShellReadConfig`].
    pub(crate) fn read_shell(&self, dirs_on_disk: bool) -> Result<ShellRead, String> {
        let text = self.scalars.command.as_deref().unwrap_or("");
        let known: BTreeMap<String, String> = ["HOME", "XDG_CONFIG_HOME", "GH_CONFIG_DIR", "CDPATH", "TMPDIR"]
            .into_iter()
            .filter_map(|key| {
                self.environ
                    .get(key)
                    .filter(|v| !v.is_empty())
                    .map(|v| (key.to_string(), v.clone()))
            })
            .collect();
        shellread::read_with_config(
            text,
            self.scalars.cwd.as_deref(),
            &known,
            ShellReadConfig { dirs_on_disk, ..self.caps.shell_read },
        )
        .map_err(|over| over.to_string())
    }

    pub fn chat_dir(&self) -> PathBuf {
        call_chat_dir(&self.environ, self.chat_dir.as_deref(), &self.settings, &self.global_dir)
    }

    /// The front's state root once the duty binds it, else this host's own state root. The seat register lives under
    /// the front's; the hook engine's own root is its claims journal.
    pub(crate) fn front_state_root(&self) -> &Path {
        self.fallback_root.get().map(PathBuf::as_path).unwrap_or(&self.state_root)
    }

    /// The caller's fab home (fleetd_infra::fabhome over its environ), else the global dir when it names none.
    pub fn fab_home(&self) -> PathBuf {
        fleetd_infra::fabhome::fab_home_in(&|k| self.environ.get(k).cloned()).unwrap_or_else(|| self.global_dir.clone())
    }

    pub fn session_id(&self) -> Option<&str> {
        self.payload
            .get("session_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    }

    pub fn sidechain_agent(&self) -> Option<&str> {
        self.payload
            .get("agent_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }
}

pub fn hooks_catalog() -> &'static fleetd_store::settings::catalog::Catalog {
    use fleetd_store::settings::catalog::Catalog;
    static CATALOG: OnceLock<Catalog> = OnceLock::new();
    CATALOG.get_or_init(|| Catalog::shipped_merged_arcs().0.as_ref().clone())
}

pub fn catalog_default(key: &str) -> Option<&'static Value> {
    use std::collections::BTreeMap;
    use std::sync::OnceLock;
    static DEFAULTS: OnceLock<BTreeMap<String, Value>> = OnceLock::new();
    let defaults = DEFAULTS.get_or_init(|| {
        let cat = hooks_catalog();
        let mut out = BTreeMap::new();
        for (key, entry) in &cat.keys {
            if let Some(def) = entry.get("default") {
                out.insert(key.clone(), fleetd_store::settings::val::to_serde(def));
            }
        }
        out
    });
    let canon = hooks_catalog().resolve_key(key)?;
    defaults.get(canon)
}

/// Load effective hook settings for `global_dir` through `fleetd-store`'s `settings::products::Product`: [`hooks_catalog`]'s defaults
/// (plus any `<global_dir>/defaults.d` keys), then the culture, `<global_dir>/settings.json` and project overrides, each
/// read against the key's own type.
pub fn load_effective_settings(global_dir: &std::path::Path) -> BTreeMap<String, Value> {
    load_effective_settings_in_release(global_dir, None)
}

/// [`load_effective_settings`] with an explicit running release root (for `HooksDuty::open_in_release`).
pub fn load_effective_settings_in_release(
    global_dir: &std::path::Path,
    release_root: Option<&std::path::Path>,
) -> BTreeMap<String, Value> {
    load_effective_settings_values_at(global_dir, release_root, settings_now())
}

/// [`load_effective_settings`] but keeps each key's resolved layer. A value-only read cannot tell an effective
/// override from the catalog's own default: the engine answers the catalog default as a present `Default` layer, so
/// an unset key looks supplied. Readers that size something from an override (the rulehost pool, chains.rs) use
/// this and keep the default only when no layer above it supplied a value.
pub fn load_effective_settings_resolved(global_dir: &std::path::Path) -> BTreeMap<String, Resolved> {
    load_effective_settings_resolved_in_release(global_dir, None)
}

/// [`load_effective_settings_resolved`] with an explicit running release root.
pub fn load_effective_settings_resolved_in_release(
    global_dir: &std::path::Path,
    release_root: Option<&std::path::Path>,
) -> BTreeMap<String, Resolved> {
    load_effective_settings_resolved_at(global_dir, release_root, settings_now())
}

use fleetd_infra::time::now_epoch as settings_now;

fn load_effective_settings_resolved_at(
    global_dir: &std::path::Path,
    release_root: Option<&std::path::Path>,
    now: f64,
) -> BTreeMap<String, Resolved> {
    use fleetd_store::settings::catalog::Catalog;
    use fleetd_store::settings::products::Product;

    let mut cat = hooks_catalog().clone();
    let defaults_dir = global_dir.join("defaults.d");
    if defaults_dir.is_dir() {
        if let Ok(extra) = Catalog::from_dir(&defaults_dir) {
            cat.merge_from(&extra);
        }
    }
    let mut cat = hooks_catalog().clone();
    let defaults_dir = global_dir.join("defaults.d");
    if defaults_dir.is_dir() {
        if let Ok(extra) = Catalog::from_dir(&defaults_dir) {
            cat.merge_from(&extra);
        }
    }
    let product = Product::fleet(global_dir, None, std::sync::Arc::new(cat.clone())).with_release_root(release_root);
    let mut resolved = product.resolved_all(None, now);
    if let Some(root) = release_root {
        let name = cat.default_of("fleet.culture").and_then(|v| v.as_str()).unwrap_or("plain").to_owned();
        // The named root holds no culture of its own: ask it, and no other's. What the running release's culture
        // answered is taken back to the shipped default, the one layer a root of its own is entitled to.
        if !root.join("culture").is_dir() {
            let carried_by_culture: Vec<(String, Resolved)> = resolved
                .iter()
                .filter(|(_, row)| row.layer == fleetd_store::settings::products::Layer::Culture)
                .map(|(k, row)| (k.clone(), row.clone()))
                .collect();
            for (key, row) in carried_by_culture {
                let canon = cat.resolve_key(&key).unwrap_or(key.as_str()).to_owned();
                let shipped = cat.default_of(&canon).cloned();
                resolved.insert(
                    key,
                    Resolved {
                        value: shipped.map(|s| fleetd_store::settings::val::to_serde(&s)).unwrap_or(Value::Null),
                        layer: fleetd_store::settings::products::Layer::Default,
                        source: format!("default (the release named {name} holds no culture of its own)"),
                        until: None,
                        key: row.key.clone(),
                    },
                );
            }
        }
    }
    resolved
}

/// The value-only view of [`load_effective_settings_resolved_at`]: the map every pre-layer reader used.
fn load_effective_settings_values_at(
    global_dir: &std::path::Path,
    release_root: Option<&std::path::Path>,
    now: f64,
) -> BTreeMap<String, Value> {
    load_effective_settings_resolved_at(global_dir, release_root, now)
        .into_iter()
        .map(|(k, resolved)| (k, resolved.value))
        .collect()
}

/// Left as its own shape on purpose: the `Absent` variant memoizes a settings file that does not
/// exist (which the canonical `FileStamp`, a present-file stat, cannot express), and the non-unix
/// arm falls back to `mtime` alone.
#[derive(Debug, PartialEq, Eq)]
enum FileStamp {
    Absent,
    Present {
        dev: u64,
        ino: u64,
        len: u64,
        mtime_sec: i64,
        mtime_nsec: i64,
        ctime_sec: i64,
        ctime_nsec: i64,
    },
}

fn file_stamp(path: &std::path::Path) -> Option<FileStamp> {
    let m = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some(FileStamp::Absent),
        Err(_) => return None,
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(FileStamp::Present {
            dev: m.dev(),
            ino: m.ino(),
            len: m.len(),
            mtime_sec: m.mtime(),
            mtime_nsec: m.mtime_nsec(),
            ctime_sec: m.ctime(),
            ctime_nsec: m.ctime_nsec(),
        })
    }
    #[cfg(not(unix))]
    {
        let t = m.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?;
        Some(FileStamp::Present {
            dev: 0,
            ino: 0,
            len: m.len(),
            mtime_sec: t.as_secs() as i64,
            mtime_nsec: t.subsec_nanos() as i64,
            ctime_sec: 0,
            ctime_nsec: 0,
        })
    }
}

struct LiveSettingsState {
    stamp: Option<FileStamp>,
    next_expiry: Option<f64>,
    map: Arc<BTreeMap<String, Value>>,
}

/// Live-invalidating cache of effective hook settings for `FactBase` and `ProductionRuleHost`.
///
/// One `stat()` of `<global_dir>/settings.json` per hook call: unchanged returns `Arc::clone` with
/// zero JSON parsing or map copying; any `fleet settings set|unset|reset` (or timed override expiry)
/// reloads effective settings on the very next hook call for every rule setting. Synthetic in-memory
/// `ChainConfig.settings` used by tests without a `settings.json` on disk stays untouched while
/// `settings.json` remains absent.
pub(crate) struct LiveSettings {
    global_dir: PathBuf,
    release_root: Option<PathBuf>,
    state: std::sync::Mutex<LiveSettingsState>,
}

impl LiveSettings {
    pub(crate) fn new(
        global_dir: PathBuf,
        release_root: Option<PathBuf>,
        initial: BTreeMap<String, Value>,
    ) -> Self {
        // An injected map is useful without a file, but it cannot be paired with a file stamp:
        // the file or its effective values could have changed since the caller built that map.
        let stamp = file_stamp(&global_dir.join("settings.json"))
            .filter(|s| *s == FileStamp::Absent);
        Self {
            global_dir,
            release_root,
            state: std::sync::Mutex::new(LiveSettingsState {
                stamp,
                next_expiry: None,
                map: Arc::new(initial),
            }),
        }
    }

    pub(crate) fn current(&self) -> Arc<BTreeMap<String, Value>> {
        self.current_with_clock(settings_now)
    }

    fn current_with_clock(&self, clock: impl FnOnce() -> f64) -> Arc<BTreeMap<String, Value>> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let path = self.global_dir.join("settings.json");
        let stamp = file_stamp(&path);
        let now = clock();
        let expired = guard.next_expiry.is_some_and(|exp| now >= exp);
        if stamp.is_some() && stamp == guard.stamp && !expired {
            return Arc::clone(&guard.map);
        }

        // Resolve and schedule at the same instant, including on the first disk-backed read.
        let fresh = Arc::new(load_effective_settings_values_at(
            &self.global_dir,
            self.release_root.as_deref(),
            now,
        ));
        let expiry = match &stamp {
            Some(FileStamp::Absent) => Some(None),
            Some(FileStamp::Present { .. }) => fleetd_infra::fs::read_regular(&path)
                .ok()
                .and_then(|bytes| serde_json::from_slice(&bytes).ok())
                .map(|doc| fleetd_store::settings::timed::next_change(&doc, now)),
            None => None,
        };
        // The engine and deadline parser read separately. Never cache a mixed snapshot or one
        // whose deadlines could not be read; the next call tries again.
        if let Some(next_expiry) = expiry.filter(|_| file_stamp(&path) == stamp) {
            *guard = LiveSettingsState {
                stamp,
                next_expiry,
                map: Arc::clone(&fresh),
            };
        } else {
            guard.stamp = None;
        }
        fresh
    }
}

#[cfg(test)]
mod heap_test {
    use crate::census_row::{of, within};
    use fleetd_infra::heap::{Reading, Skip};
    use std::time::Duration;

    #[test]
    fn cache_census_retries_only_transient_lock_contention() {
        let cache = std::sync::Mutex::new(1usize);
        let mut held = Some(cache.lock().unwrap());
        let read = || Reading::new("fixture", "cache", "test").read(&cache, |r, n| r.entries(*n));
        let mut calls = 0;
        let got = of("fixture", || {
            calls += 1;
            let row = read();
            drop(held.take());
            vec![row]
        });
        assert_eq!(got.entries, 1, "{got:?}");
        assert_eq!(calls, 2);

        let _held = cache.lock().unwrap();
        let stuck = within(Duration::ZERO, "fixture", || vec![read()]);
        assert_eq!(stuck.skipped.as_deref(), Some(Skip::Busy.said()));
        for row in [Reading::default(), Reading::default().skipped(Skip::OverBudget)] {
            let expected = row.skipped.clone();
            let mut once = Some(row);
            let got = of("", || vec![once.take().expect("must not retry")]);
            assert_eq!(got.skipped, expected);
            assert_eq!(got.entries, 0);
        }
    }
}

#[cfg(test)]
mod live_settings_tests {
    use super::*;
    use serde_json::json;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    // A door note's display width, not a policy or access decision.
    const WIDTH: &str = "door.line_bytes";

    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!(
                "hooks-settings-cache-{}-{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed),
            ));
            fs::create_dir(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn timed_display_width_expires_in_the_cache_without_a_write() {
        for (until, at) in [(json!(100.25), 100.25), (json!("1970-01-01T00:01:40Z"), 100.0)] {
            let dir = Scratch::new();
            let path = dir.0.join("settings.json");
            let doc = json!({
                (WIDTH): 300,
                "_settings_until": {
                    (WIDTH): {"value": 300, "until": until, "prior": 200, "prior_present": true}
                }
            });
            fs::write(&path, doc.to_string()).unwrap();
            let before = at - 0.5;
            let seed = load_effective_settings_values_at(&dir.0, None, before);
            assert_eq!(seed.get(WIDTH), Some(&json!(300)));
            let cache = LiveSettings::new(dir.0.clone(), None, seed.clone());
            let stamp = file_stamp(&path);

            let active = cache.current_with_clock(|| before);
            assert_eq!(active.get(WIDTH), Some(&json!(300)));
            assert!(Arc::ptr_eq(&active, &cache.current_with_clock(|| at - 0.25)));

            let lapsed = cache.current_with_clock(|| at);
            assert_eq!(lapsed.get(WIDTH), Some(&json!(200)));
            assert!(!Arc::ptr_eq(&active, &lapsed));
            assert!(Arc::ptr_eq(&lapsed, &cache.current_with_clock(|| at + 0.5)));
            assert_eq!(file_stamp(&path), stamp);

            // A map resolved before expiration cannot seed a disk-backed cache at/after it.
            let cold = LiveSettings::new(dir.0.clone(), None, seed);
            assert_eq!(cold.current_with_clock(|| at).get(WIDTH), Some(&json!(200)));
        }
    }

    /// Every timed shape the cold reader (fleetd-store `settings::products::Product`) resolves must also schedule the warm cache's
    /// refill: a sidecar dose (numeric and ISO deadline, prior restored or removed), and the legacy inline wrapper
    /// `{"value": V, "until"|"until_epoch": T}` that the settings engine's inline timed wrappers still honor. Swept across every
    /// deadline with no file write, the cache answers what a cold read at the same instant answers.
    #[test]
    fn the_cache_answers_the_cold_reader_at_every_deadline_of_every_timed_shape() {
        const LINES: &str = "map.budget_lines";
        let docs = [
            json!({(WIDTH): {"value": 300, "until": 100.0}}),
            json!({(WIDTH): {"value": 300, "until_epoch": 100.0, "until": "1970-01-01T00:03:20Z"}}),
            json!({
                (WIDTH): 300,
                (LINES): 77,
                "_settings_until": {
                    (WIDTH): {"value": 300, "until": "1970-01-01T00:01:40Z", "prior": 200, "prior_present": true},
                    (LINES): {"value": 77, "until": 50.0, "prior": null, "prior_present": false}
                }
            }),
            json!({
                (LINES): {"value": 77, "until": 50.0},
                (WIDTH): 300,
                "_settings_until": {(WIDTH): {"value": 300, "until": 100.0, "was": 200}}
            }),
        ];
        for doc in docs {
            let dir = Scratch::new();
            fs::write(dir.0.join("settings.json"), doc.to_string()).unwrap();
            let cache = LiveSettings::new(dir.0.clone(), None, BTreeMap::new());
            assert_eq!(cache.current_with_clock(|| 10.0).get(WIDTH), Some(&json!(300)), "{doc}: the dose is live first");
            for t in [10.0, 49.5, 50.0, 60.0, 99.5, 100.0, 150.0, 200.0, 250.0] {
                let cold = load_effective_settings_values_at(&dir.0, None, t);
                for key in [WIDTH, LINES] {
                    assert_eq!(cache.current_with_clock(|| t).get(key), cold.get(key), "{doc}: {key} at {t}");
                }
            }
        }
    }

    #[test]
    fn absent_settings_keep_the_injected_map_until_a_file_appears() {
        let dir = Scratch::new();
        let cache = LiveSettings::new(dir.0.clone(), None, BTreeMap::from([(WIDTH.into(), json!(300))]));
        let injected = cache.current_with_clock(|| 10.0);
        assert_eq!(injected.get(WIDTH), Some(&json!(300)));
        assert!(Arc::ptr_eq(&injected, &cache.current_with_clock(|| 11.0)));

        fs::write(dir.0.join("settings.json"), json!({(WIDTH): 200}).to_string()).unwrap();
        assert_eq!(cache.current_with_clock(|| 12.0).get(WIDTH), Some(&json!(200)));
    }

    #[test]
    fn a_file_replaced_during_reload_is_not_cached_under_either_stamp() {
        let dir = Scratch::new();
        let path = dir.0.join("settings.json");
        let replacement = dir.0.join("next.json");
        fs::write(&path, json!({(WIDTH): 300}).to_string()).unwrap();
        fs::write(&replacement, json!({(WIDTH): 200}).to_string()).unwrap();
        let cache = LiveSettings::new(dir.0.clone(), None, BTreeMap::new());

        let racing = cache.current_with_clock(|| {
            fs::rename(&replacement, &path).unwrap();
            10.0
        });
        assert!(cache.state.lock().unwrap().stamp.is_none());
        let stable = cache.current_with_clock(|| 11.0);
        assert!(!Arc::ptr_eq(&racing, &stable));
        assert_eq!(stable.get(WIDTH), Some(&json!(200)));
        assert!(Arc::ptr_eq(&stable, &cache.current_with_clock(|| 12.0)));
    }
}

/// Read and decode a JSON file if it exists; returns `Ok(None)` on ENOENT. The bytes come through the resident
/// stat-keyed [`fleetd_infra::filecache`] (the gate-2 read-rate cure): an unchanged settled state file's repeat fact
/// reads move 0 bytes, a moved stamp re-reads. `u64::MAX` keeps `read_regular`'s unbounded read — a file past the
/// cache's item bound still answers, it is simply never held.
pub(crate) fn read_json_opt(path: &std::path::Path) -> Result<Option<Value>, String> {
    let bytes = match fleetd_infra::filecache::read_bounded(path, u64::MAX) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    fleetd_infra::json::decode::<Value>(&bytes)
        .map(Some)
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// Why a declared-fact ask was rejected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AskError {
    Undeclared(String),
    Unresolved(String),
}

impl std::fmt::Display for AskError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Undeclared(why) | Self::Unresolved(why) => write!(f, "{why}"),
        }
    }
}

/// Custom fact reader callback.
pub type FactReader = Box<dyn Fn(&Value) -> Result<Value, String> + Send + Sync>;

/// A live fact reader: answers one fact name over the call's [`LiveFactContext`].
pub(crate) type LiveReader = fn(&LiveFactContext, &Value) -> Result<Value, String>;

/// A fact another duty answers from its own resident state, wired in by the composition (fleetd-front `duties_at`): the
/// spawn door's `subagent_cap.*`, `familylanes.share` and the live census `subagents.live` are duty 10's (fleetd-planner
/// `Planner::facts`). Called with the fact's args and the call's payload. Answered over this crate's own reader of the
/// same name, so a host the composition did not wire still answers.
pub type ExternalFact = Arc<dyn Fn(&Value, &Value) -> Result<Value, String> + Send + Sync>;

fn live_reader(name: &str) -> Option<LiveReader> {
    static TABLE: OnceLock<HashMap<&'static str, LiveReader>> = OnceLock::new();
    TABLE
        .get_or_init(|| {
            [git::READERS, seat::READERS, lane_stop::READERS, lane_spawn::READERS, file_write::READERS, capacity_hubcost::READERS, state_claim::READERS, memory::READERS, ownerwords::READERS, unlanded::READERS, workplace::READERS]
                .into_iter()
                .flatten()
                .copied()
                .collect()
        })
        .get(name)
        .copied()
}

/// What every hook call's fact host shares, made once when the rules load: the call adds only its own payload, words
/// and binding ([`Self::host_for`]).
pub(crate) struct FactBase {
    pub(crate) global_dir: PathBuf,
    pub(crate) state_root: PathBuf,
    pub(crate) settings: Arc<LiveSettings>,
    pub(crate) caps: Arc<FactCaps>,
    /// The daemon's own words: a call that carries none of its caller's reads these.
    pub(crate) environ: BTreeMap<String, String>,
    pub(crate) chat_dir: Option<PathBuf>,
    pub(crate) session_start: Option<crate::sessionstart::SessionStartSeams>,
    pub(crate) door_store: Arc<DoorStoreWarmService>,
    pub(crate) external: Vec<(String, ExternalFact)>,
    /// The host's pinned lane, shared with the chain so `compaction.carry`'s rules restore reads the same fenced rows.
    pub(crate) lane: Option<Arc<crate::pinnedlane::PinnedSource>>,
    /// The front's bound state root holder (`ChainConfig::fallback_root`), set by `at_state_root`.
    pub(crate) fallback_root: Arc<OnceLock<PathBuf>>,
    /// Duty 8's shared resident task fold holder (`ChainConfig::tasks`), set by `with_friction_tasks`.
    pub(crate) tasks: Arc<OnceLock<Arc<fleetd_tasks::Tasks>>>,
    pub(crate) git_bin: Option<PathBuf>,
}

impl FactBase {
    /// The fact host of one hook call, made once per call and read by every rule and settle pack it runs.
    pub(crate) fn host_for(&self, call: &crate::Call) -> CallFactHost {
        let mut ctx = LiveFactContext::new(
            self.global_dir.clone(),
            self.state_root.clone(),
            Scalars::of_call(call),
            call.rule_payload(),
            call.peer_environ().unwrap_or(&self.environ).clone(),
            self.settings.current(),
            Arc::clone(&self.caps),
            Some(Arc::clone(&self.door_store)),
        )
        .with_chat_dir(self.chat_dir.clone())
        .with_session_start(call.session_caller().cloned(), self.session_start.clone(), self.environ.get("HOME").map(String::as_str))
        .with_stop_reads(call.stop_reads().cloned())
        .with_staged(Arc::clone(call.staged()))
        .with_caller(call.bound().cloned())
        .with_deadline(call.deadline())
        .with_caller_pid(call.caller_pid())
        .with_lane(self.lane.clone())
        .with_fallback_root(Arc::clone(&self.fallback_root))
        .with_tasks(Arc::clone(&self.tasks));
        ctx.git_bin = self.git_bin.clone();
        ctx.may_change_input = crate::adapters::may_change_input(call.adapter(), &ctx.environ, call.payload());
        if let Some(at) = call.asked_at() {
            ctx.now_epoch = at;
        }
        let ctx = Arc::new(ctx);
        let mut host = CallFactHost::with_live_readers(Arc::clone(&ctx));
        // Another duty's fact reads the call's payload too (the census: its session's transcript), when it is asked.
        for (name, read) in &self.external {
            let (read, ctx) = (Arc::clone(read), Arc::clone(&ctx));
            let cap_fact = matches!(name.as_str(), "subagent_cap.qualification" | "subagent_cap.limit" | "familylanes.share")
                .then(|| name.clone());
            host.register_reader(name.as_str(), Box::new(move |args: &Value| {
                let out = read(args, ctx.handed_payload())?;
                if let Some(fact) = &cap_fact {
                    let now = fleetd_infra::time::UtcTimestamp::now().map(fleetd_infra::time::UtcTimestamp::as_unix_f64).unwrap_or(0.0);
                    capacity_hubcost::record_cap_fact(&ctx.global_dir, &ctx.settings, fact, args, &out, now);
                }
                Ok(out)
            }));
        }
        host
    }
}

/// Memoized per-call fact host enforcing per-fact JSON byte caps and declared-fact checks. It holds the call's context
/// and reads a fact only when a rule asks it: a registered reader (another duty's fact, a test's stand-in), then the
/// live readers' table, then the built-ins.
pub struct CallFactHost {
    ctx: Arc<LiveFactContext>,
    /// Whether the live readers ([`live_reader`]) answer here.
    live: bool,
    custom: BTreeMap<String, FactReader>,
    memo: HashMap<(String, String), Result<Value, String>>,
}

impl CallFactHost {
    pub fn new(
        scalars: Scalars,
        payload: impl Into<crate::payload::Payload>,
        environ: BTreeMap<String, String>,
        settings: impl Into<Arc<BTreeMap<String, Value>>>,
        caps: impl Into<Arc<FactCaps>>,
    ) -> Self {
        let ctx = LiveFactContext::new(PathBuf::new(), PathBuf::new(), scalars, payload, environ, settings, caps, None);
        Self::over(Arc::new(ctx), false)
    }

    /// Construct a [`CallFactHost`] answering every live Rust fact reader needed by all TS rules.
    pub fn with_live_readers(ctx: Arc<LiveFactContext>) -> Self {
        Self::over(ctx, true)
    }

    fn over(ctx: Arc<LiveFactContext>, live: bool) -> Self {
        Self {
            ctx,
            live,
            custom: BTreeMap::new(),
            memo: HashMap::new(),
        }
    }

    pub fn register_reader(&mut self, name: impl Into<String>, reader: FactReader) {
        self.custom.insert(name.into(), reader);
    }

    /// True if `name` is answered by a built-in, a registered or a live reader.
    pub fn knows(&self, name: &str) -> bool {
        self.custom.contains_key(name)
            || (self.live && live_reader(name).is_some())
            || BUILTIN_FACT_NAMES.contains(&name)
    }


    /// Check whether `declared` permits asking `(name, args)`.
    pub fn is_declared(declared: &[String], name: &str, args: &Value) -> bool {
        if declared.iter().any(|entry| entry == name) {
            return true;
        }
        if let Some(key) = args.as_str() {
            let qualified = format!("{name}:{key}");
            if declared.iter().any(|entry| entry == &qualified) {
                return true;
            }
        }
        false
    }

    /// Ask a fact with declared-fact enforcement, memoization, and per-fact JSON byte cap checks.
    pub fn ask(
        &mut self,
        declared: &[String],
        name: &str,
        args: &Value,
    ) -> Result<Value, AskError> {
        if !Self::is_declared(declared, name, args) {
            return Err(AskError::Undeclared(format!(
                "rule asked undeclared fact {name:?}"
            )));
        }
        self.read(name, args).map_err(AskError::Unresolved)
    }

    fn read_uncached(&self, name: &str, args: &Value) -> Result<Value, String> {
        if let Some(reader) = self.custom.get(name) {
            return reader(args);
        }
        if let Some(read) = live_reader(name).filter(|_| self.live) {
            return read(&self.ctx, args);
        }
        let ctx = &*self.ctx;
        match name {
            "payload" => {
                let key = args
                    .as_str()
                    .ok_or_else(|| "payload fact wants a string key".to_string())?;
                let field = ctx.payload.get(key).unwrap_or(&Value::Null);
                Ok(match ctx.payload.get("tool_name").and_then(Value::as_str) {
                    Some(tool) if key == "tool_input" && crate::hosted::EDIT_TOOLS.contains(&tool) => {
                        write_input_fact(tool, field, ctx.caps.cap_for("payload"))
                    }
                    _ => field.clone(),
                })
            }
            "env" => {
                let key = args
                    .as_str()
                    .ok_or_else(|| "env fact wants a string key".to_string())?;
                crate::peerenv::asked(key, ctx.caller_pid);
                Ok(ctx
                    .environ
                    .get(key)
                    .map_or(Value::Null, |v| Value::String(v.clone())))
            }
            "setting" => {
                let key = args
                    .as_str()
                    .ok_or_else(|| "setting fact wants a string key".to_string())?;
                ctx.settings
                    .get(key)
                    .cloned()
                    .ok_or_else(|| format!("unknown setting {key:?}"))
            }
            "shell.parse" => {
                let data = ctx
                    .settings
                    .get("shell_parse.data_literal_bytes")
                    .and_then(Value::as_u64)
                    .map(|n| n as usize)
                    .unwrap_or(shellread::DATA_LITERAL_BYTES_DEFAULT);
                ctx.shell_read()?
                    .to_json_with_loops_data_within(ctx.caps.cap_for("shell.parse"), data)
                    .map_err(|over| over.to_string())
            }
            "shell.read" => {
                let obj = args
                    .as_object()
                    .ok_or_else(|| "shell.read wants {text, cwd}".to_string())?;
                let text = obj
                    .get("text")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "shell.read.text must be a string".to_string())?;
                let cwd = obj.get("cwd").and_then(Value::as_str);
                let mut env = BTreeMap::new();
                if let Some(home) = obj.get("home").and_then(Value::as_str) {
                    env.insert("HOME".to_string(), home.to_string());
                }
                // Not the body's to expand, only a sign that its relative cds may land elsewhere.
                if let Some(cdpath) = ctx.environ.get("CDPATH") {
                    env.insert("CDPATH".to_string(), cdpath.clone());
                }
                let parsed = shellread::read_with_config(text, cwd, &env, ctx.caps.shell_read)
                    .map_err(|over| over.to_string())?;
                let cap = ctx.caps.cap_for("shell.read");
                match obj.get("projection").and_then(Value::as_str) {
                    Some("script") => parsed.script_commands_json_within(cap, cwd),
                    Some("commands") => parsed.commands_json_within(cap),
                    _ => parsed.to_json_with_loops_within(cap),
                }
                .map_err(|over| over.to_string())
            }
            "path.realpath" => read_realpath(args),
            "shell.python" => {
                // The commands a Python body spawns, read as a shell text would be (`py_spawns.rs`, the scanner
                // hub-cost already runs): an MCP tool that hands code to a runner is judged by what it runs.
                let obj = args
                    .as_object()
                    .ok_or_else(|| "shell.python wants {code, cwd, home}".to_string())?;
                let code = obj
                    .get("code")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "shell.python.code must be a string".to_string())?;
                let cwd = match obj.get("cwd") {
                    Some(Value::Null) => None,
                    Some(Value::String(s)) => Some(s.as_str()),
                    _ => Some("/"),
                };
                let home = obj
                    .get("home")
                    .and_then(Value::as_str)
                    .or_else(|| ctx.environ.get("HOME").map(String::as_str))
                    .unwrap_or("");
                let cap = ctx.caps.cap_for("shell.python");
                match shellread::py_spawns::spawned_commands(code, cwd, home, cap) {
                    Some(commands) => Ok(Value::Array(
                        commands
                            .iter()
                            .map(|c| {
                                let mut val = c.to_json();
                                if let Some(obj) = val.as_object_mut() {
                                    if let Some(ref cd) = c.cwd_unknown_cd {
                                        obj.insert("cwd_unknown_cd".into(), Value::String(cd.clone()));
                                    }
                                    if c.cwd_unknown_may_stay {
                                        obj.insert("cwd_unknown_may_stay".into(), Value::Bool(true));
                                    }
                                }
                                val
                            })
                            .collect(),
                    )),
                    None => Ok(Value::Null),
                }
            }
            "path.stat" => read_stat(args),
            "path.read" => read_text_with_settings(args, ctx.caps.path_read_max_bytes, &ctx.settings),
            "path.sha256" => read_sha256(args),
            "path.entries" => read_entries(args),
            "path.listdir" => read_listdir(args),
            "path.walk" => read_walk(args),
            "friction.bypass_prefix" => Ok(Value::String(
                ctx.settings.get("friction.bypass_prefix").and_then(Value::as_str).unwrap_or("bypass:").to_string(),
            )),
            _ => Err(format!("no reader registered for fact {name:?}")),
        }
    }
}

/// A fact whose answers passed their byte cap since this process started. The rule that asked got no answer, so its guard
/// judged nothing on those calls.
#[derive(Clone, Debug, PartialEq)]
pub struct OverCap {
    pub fact: String,
    pub times: u64,
    pub last_bytes: usize,
    pub cap: usize,
    pub last_at: f64,
}

/// Keyed by fact name, of which the rules declare a fixed set.
static OVER_CAP: Mutex<BTreeMap<String, OverCap>> = Mutex::new(BTreeMap::new());
/// Daily latch for one-shot keeper DMs on guard fact cap overflows: `(global_dir, rule_id, fact, utc_day)`.
static OVER_CAP_TOLD: Mutex<std::collections::BTreeSet<(PathBuf, String, String, i64)>> =
    Mutex::new(std::collections::BTreeSet::new());

pub(crate) fn note_over_cap(fact: &str, bytes: usize, cap: usize, at: f64) {
    let mut held = OVER_CAP.lock().unwrap_or_else(|e| e.into_inner());
    let row = held.entry(fact.to_owned())
        .or_insert_with(|| OverCap { fact: fact.to_owned(), times: 0, last_bytes: 0, cap, last_at: at });
    (row.times, row.last_bytes, row.cap, row.last_at) = (row.times + 1, bytes, cap, at);
}

/// Extract `(fact_name, bytes, cap)` from a `CallFactHost::read` cap-exceeded error string.
pub(crate) fn parse_exceeds_cap(why: &str) -> Option<(String, usize, usize)> {
    let idx = why.rfind("fact ")?;
    let tail = &why[idx + "fact ".len()..];
    let (fact, rest) = tail.split_once(": answer (")?;
    let (bytes_s, rest) = rest.split_once(" bytes) exceeds cap (")?;
    let cap_s = rest.split(')').next()?;
    let bytes = bytes_s.trim().parse::<usize>().ok()?;
    let cap = cap_s.trim().parse::<usize>().ok()?;
    (!fact.trim().is_empty()).then(|| (fact.trim().to_owned(), bytes, cap))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn notify_guard_over_cap(
    global_dir: &Path,
    front_state_root: &Path,
    chat_dir: &Path,
    settings: &BTreeMap<String, Value>,
    now_epoch: f64,
    rule_id: &str,
    fact_name: &str,
    bytes: usize,
    cap: usize,
    bounded: bool,
) {
    if global_dir.as_os_str().is_empty() || rule_id.is_empty() || fact_name.is_empty() {
        return;
    }
    let day = (now_epoch.floor() as i64).div_euclid(86_400);
    let latch_key = (global_dir.to_path_buf(), rule_id.to_owned(), fact_name.to_owned(), day);
    if OVER_CAP_TOLD.lock().unwrap_or_else(|e| e.into_inner()).contains(&latch_key) {
        return;
    }
    let seats_root = if front_state_root.join("seats").is_dir() {
        front_state_root.to_path_buf()
    } else if global_dir.join("fleetd-front/seats").is_dir() {
        global_dir.join("fleetd-front")
    } else {
        front_state_root.to_path_buf()
    };
    let rule_file = format!("rules/{}.ts", rule_id.replace('-', "_"));
    let asks: Vec<&str> = if rule_id == "hub-cost" {
        vec![
            rule_id,
            rule_file.as_str(),
            "rust/crates/fleetd-hooks/src/hubcost/book.rs",
            "rust/crates/fleetd-hooks/src/facts/capacity_hubcost.rs",
            "rust/crates/fleetd-hooks",
        ]
    } else {
        vec![rule_id, rule_file.as_str(), "rust/crates/fleetd-hooks"]
    };
    let realms = fleetd_seats::realms::Realms {
        global: global_dir,
        state_root: &seats_root,
        chat_dir: Some(chat_dir),
        setting: &|k| settings.get(k).cloned(),
        now: now_epoch,
    };
    let (Some(keeper), _) = realms.told(asks, None) else { return };
    let store = fleetd_chat::store::resolve_chat_store(global_dir, Some((chat_dir, &seats_root)));
    let seed = fleetd_chat::agreement::load_machine_seed(&store).ok().flatten();
    let dm = fleetd_chat::store::dm_room(&keeper);
    let lane = store.resolve_dm_target(&dm).unwrap_or(dm);
    let mode = if bounded {
        "bounded to heaviest entries so the guard stayed settled"
    } else {
        "guard unsettled on this call (agent note silenced)"
    };
    let body = format!(
        "[guard-cap] {rule_id}: {fact_name} answer ({bytes} B) exceeded cap ({cap} B); {mode}. Check the book bound and per-shape cells."
    );
    let addressed = fleetd_chat::store::address_dm_text(&keeper, &body);
    let key = format!("guard-over-cap/{rule_id}/{fact_name}/{day}");
    match fleetd_chat::post::machine_row(&store, &lane, "incident-watch", &addressed, seed.as_ref(), Some(&key)) {
        Ok(_) | Err(fleetd_chat::error::ChatError::KeyReused(_)) => {
            OVER_CAP_TOLD.lock().unwrap_or_else(|e| e.into_inner()).insert(latch_key);
        }
        Err(_) => {}
    }
}

/// Every fact that passed its cap since this process started: the stack look's `guard facts over their cap` item.
pub fn over_cap() -> Vec<OverCap> {
    OVER_CAP.lock().unwrap_or_else(|e| e.into_inner()).values().cloned().collect()
}

impl FactHost for CallFactHost {
    fn read(&mut self, name: &str, args: &Json) -> Result<Json, String> {
        let key_args = serde_json::to_string(args)
            .map_err(|err| format!("fact {name}: invalid args: {err}"))?;
        let cache_key = (name.to_string(), key_args);
        if let Some(hit) = self.memo.get(&cache_key) {
            return hit.clone();
        }
        let result = self.read_uncached(name, args).and_then(|value| {
            let cap = self.ctx.caps.cap_for(name);
            let encoded_len = value_len(&value);
            if encoded_len > cap {
                if name == "path.read" {
                    return Ok(serde_json::json!({ "error": "too_large" }));
                }
                note_over_cap(name, encoded_len, cap, self.ctx.now_epoch);
                return Err(format!(
                    "fact {name}: answer ({encoded_len} bytes) exceeds cap ({cap})",
                ));
            }
            Ok(value)
        });
        // The payload is in memory already: a copy kept beside it would cost every big call its text once more.
        if name != "payload" {
            self.memo.insert(cache_key, result.clone());
        }
        result
    }
}

/// The JSON bytes of a cut content's head: room for a note's frontmatter and the quotes near its top, while every
/// rule that parses the `tool_input` stays inside its wall.
const CUT_HEAD_BYTES: usize = 64 << 10;

/// The JSON bytes a plain field of a cut `tool_input` (a path, a flag) may take.
const PLAIN_FIELD_BYTES: usize = 4 << 10;

/// The edits of one MultiEdit a rule is handed whole: a row costs a rule more than its bytes do (release, the 50 ms wall of
/// `hooks.rulehost.wall_budget_us`: 12,500 rows of 38 bytes ran file-write past it, a 1 MiB text never did).
const EDIT_ROWS: usize = 2048;

/// A write tool's `tool_input`, small enough for the `payload` cap whatever its size: an unanswered PreToolUse runs, so
/// no write may go unanswered because it is big. Under the cap (and [`EDIT_ROWS`]) it is the input as given, less the
/// names below that belong to the host. Past it, the tool's own fields stay (any other is dropped) and its texts are cut
/// to heads of [`CUT_HEAD_BYTES`] in all:
fn write_input_fact(tool: &str, value: &Value, cap: usize) -> Value {
    let Value::Object(tin) = value else { return value.clone() };
    let text = match tool {
        "Write" => Some("content"),
        "NotebookEdit" => Some("new_source"),
        _ => None,
    };
    let [cut, bytes, lines] = ["cut", "bytes", "lines"].map(|mark| format!("{}_{mark}", text.unwrap_or("edits")));
    if [&cut, &bytes, &lines].into_iter().any(|name| tin.contains_key(name)) {
        let own = tin.iter().filter(|(k, _)| ![&cut, &bytes, &lines].contains(k)).map(|(k, v)| (k.clone(), v.clone())).collect();
        return write_input_fact(tool, &Value::Object(own), cap);
    }
    let many = tin.get("edits").and_then(Value::as_array).is_some_and(|rows| rows.len() > EDIT_ROWS);
    if !many && value_len(value) <= cap {
        return value.clone();
    }
    let mut room = CUT_HEAD_BYTES.min(cap / 4);
    let mut out = plain_fields(tin, &["file_path", "notebook_path"]);
    if let Some(name) = text {
        let whole = match tin.get(name) {
            Some(Value::String(whole)) => whole,
            other => {
                out.extend(other.map(|other| (name.to_string(), plain_field(other))));
                return Value::Object(out);
            }
        };
        let head = text_head(whole, &mut room);
        if head.len() < whole.len() {
            let count = whole.matches('\n').count() + usize::from(!whole.ends_with('\n'));
            out.insert(bytes, serde_json::json!(whole.len()));
            out.insert(lines, serde_json::json!(count));
            out.insert(cut, Value::Bool(true));
        }
        out.insert(name.into(), Value::String(head.to_string()));
        return Value::Object(out);
    }
    let rows: &[Value] = match tin.get("edits") {
        Some(Value::Array(rows)) if tool == "MultiEdit" => rows,
        other => {
            out.extend(other.filter(|_| tool == "MultiEdit").map(|other| ("edits".to_string(), plain_field(other))));
            &[]
        }
    };
    let (mut whole, mut is_cut) = (0usize, false);
    if tool == "Edit" {
        out.extend(edit_head(tin, &mut room, &mut whole, &mut is_cut));
    } else {
        let mut kept = Vec::new();
        let mut left = 2 * room;
        for row in rows {
            let row = match row {
                Value::Object(row) => Value::Object(edit_head(row, &mut room, &mut whole, &mut is_cut)),
                other => plain_field(other),
            };
            let size = value_len(&row);
            if size > left || kept.len() == EDIT_ROWS {
                // No row after one left out is kept: the rows that stand are the call's first.
                (left, is_cut) = (0, true);
            } else {
                left -= size;
                kept.push(row);
            }
        }
        if !kept.is_empty() || is_cut {
            out.insert("edits".into(), Value::Array(kept));
        }
    }
    if is_cut {
        out.insert(bytes, serde_json::json!(whole));
        out.insert(cut, Value::Bool(true));
    }
    Value::Object(out)
}

/// One edit of a `tool_input` past the cap: its flag, and its two texts cut to what `room` has left. Their whole size is
/// added to `whole`.
fn edit_head(row: &Map<String, Value>, room: &mut usize, whole: &mut usize, is_cut: &mut bool) -> Map<String, Value> {
    let mut out = plain_fields(row, &["replace_all"]);
    for name in ["old_string", "new_string"] {
        let kept = match row.get(name) {
            Some(Value::String(text)) => {
                let head = text_head(text, room);
                *whole += text.len();
                *is_cut |= head.len() < text.len();
                Value::String(head.to_string())
            }
            Some(other) => plain_field(other),
            None => continue,
        };
        out.insert(name.into(), kept);
    }
    out
}

fn plain_fields(tin: &Map<String, Value>, names: &[&str]) -> Map<String, Value> {
    names.iter().filter_map(|name| Some(((*name).to_string(), plain_field(tin.get(*name)?)))).collect()
}

/// A field no rule reads as a text. One past [`PLAIN_FIELD_BYTES`] is no path and no flag: what is left of it is as true
/// as it was.
fn plain_field(value: &Value) -> Value {
    if value_len(value) <= PLAIN_FIELD_BYTES {
        return value.clone();
    }
    match value {
        Value::String(text) => Value::String(text_head(text, &mut { PLAIN_FIELD_BYTES }).to_string()),
        _ => Value::Bool(true),
    }
}

/// The head of `text` that `room` has space for, taken from it.
fn text_head<'t>(text: &'t str, room: &mut usize) -> &'t str {
    let head = &text[..json_head(text, *room)];
    *room -= head.chars().map(escaped_len).sum::<usize>().min(*room);
    head
}

/// The bytes of `value` as JSON, counted as it is written and kept nowhere. `<Value as Display>::fmt` stays compiled in
/// `serde_json` (opt-level 3 even in dev/test builds).
fn value_len(value: &Value) -> usize {
    struct Count(usize);
    impl std::fmt::Write for Count {
        fn write_str(&mut self, part: &str) -> std::fmt::Result {
            self.0 += part.len();
            Ok(())
        }
    }
    let mut count = Count(0);
    std::fmt::Write::write_fmt(&mut count, format_args!("{value}")).map_or(usize::MAX, |()| count.0)
}

/// The bytes serde_json's string escape writes for `c`.
fn escaped_len(c: char) -> usize {
    match c {
        '"' | '\\' | '\u{8}' | '\u{c}' | '\n' | '\r' | '\t' => 2,
        c if (c as u32) < 0x20 => 6,
        c => c.len_utf8(),
    }
}

/// The byte length of the longest head of `text` whose JSON string escape (serde_json's) is at most `budget` bytes.
fn json_head(text: &str, budget: usize) -> usize {
    let mut used = 0usize;
    for (at, c) in text.char_indices() {
        let n = escaped_len(c);
        if used + n > budget {
            return at;
        }
        used += n;
    }
    text.len()
}

// ---- path fact readers -------------------------------------------------------------------------

fn errno_name(err: &std::io::Error) -> String {
    match err.raw_os_error() {
        Some(1) => "EPERM".into(),
        Some(2) => "ENOENT".into(),
        Some(5) => "EIO".into(),
        Some(13) => "EACCES".into(),
        Some(20) => "ENOTDIR".into(),
        Some(21) => "EISDIR".into(),
        Some(36) => "ENAMETOOLONG".into(),
        Some(40) => "ELOOP".into(),
        Some(n) => format!("E{n}"),
        None => "EINVAL".into(),
    }
}

fn checked_abs<'a>(fact: &str, path: &'a str) -> Result<&'a str, String> {
    if !path.starts_with('/') {
        return Err(format!("{fact} wants an absolute path, not {path:?}"));
    }
    if path.contains('\0') {
        return Err(format!("{fact}: a path with a NUL in it"));
    }
    Ok(path)
}

/// Non-strict `posixpath.realpath(filename, strict=False)` resolving existing symlinks and keeping
/// any missing tail as spelled.
pub fn realpath(filename: &str) -> Result<String, String> {
    let filename = checked_abs("path.realpath", filename)?;
    let mut rest: Vec<Option<String>> = filename
        .split('/')
        .rev()
        .map(|part| Some(part.to_string()))
        .collect();
    let mut part_count = rest.len();
    let mut path = String::from("/");
    let mut seen: HashMap<String, Option<String>> = HashMap::new();
    while part_count > 0 {
        let name = match rest.pop().expect("part_count counts the stack") {
            None => {
                let link = rest
                    .pop()
                    .flatten()
                    .expect("a link marker sits on its link");
                seen.insert(link, Some(path.clone()));
                continue;
            }
            Some(name) => name,
        };
        part_count -= 1;
        if name.is_empty() || name == "." {
            continue;
        }
        if name == ".." {
            path = match path.rfind('/') {
                Some(0) | None => "/".to_string(),
                Some(at) => path[..at].to_string(),
            };
            continue;
        }
        let newpath = if path == "/" {
            format!("/{name}")
        } else {
            format!("{path}/{name}")
        };
        let meta = match std::fs::symlink_metadata(&newpath) {
            Ok(meta) => meta,
            Err(_) => {
                path = newpath;
                continue;
            }
        };
        if !meta.file_type().is_symlink() {
            path = newpath;
            continue;
        }
        if let Some(cached) = seen.get(&newpath) {
            path = cached.clone().unwrap_or(newpath);
            continue;
        }
        let target = match std::fs::read_link(&newpath) {
            Ok(target) => target
                .into_os_string()
                .into_string()
                .map_err(|_| format!("path.realpath: {newpath}'s target is not UTF-8"))?,
            Err(_) => {
                path = newpath;
                continue;
            }
        };
        if target.starts_with('/') {
            path = "/".to_string();
        }
        seen.insert(newpath.clone(), None);
        rest.push(Some(newpath));
        rest.push(None);
        let parts: Vec<Option<String>> = target
            .split('/')
            .rev()
            .map(|part| Some(part.to_string()))
            .collect();
        part_count += parts.len();
        rest.extend(parts);
    }
    Ok(path)
}

pub fn read_realpath(args: &Value) -> Result<Value, String> {
    let path = args
        .as_str()
        .ok_or_else(|| "path.realpath wants one path string".to_string())?;
    Ok(Value::String(realpath(path)?))
}

pub fn read_stat(args: &Value) -> Result<Value, String> {
    let (path, follow) = match args {
        Value::String(path) => (checked_abs("path.stat", path)?, false),
        Value::Object(map) => {
            let path = map
                .get("path")
                .and_then(Value::as_str)
                .ok_or_else(|| "path.stat wants {path, follow}".to_string())?;
            let follow = map
                .get("follow")
                .and_then(Value::as_bool)
                .ok_or_else(|| "path.stat wants {path, follow}".to_string())?;
            (checked_abs("path.stat", path)?, follow)
        }
        _ => return Err("path.stat wants a path, or {path, follow}".to_string()),
    };
    let got = if follow {
        std::fs::metadata(path)
    } else {
        std::fs::symlink_metadata(path)
    };
    let mut map = Map::new();
    match got {
        Ok(meta) => {
            let kind = if meta.file_type().is_symlink() {
                "symlink"
            } else if meta.is_dir() {
                "dir"
            } else if meta.is_file() {
                "file"
            } else {
                "other"
            };
            let mtime_ns = meta
                .modified()
                .ok()
                .and_then(|at| at.duration_since(UNIX_EPOCH).ok())
                .map_or(Value::Null, |since| {
                    Value::Number((since.as_nanos() as u64).into())
                });
            map.insert("exists".into(), Value::Bool(true));
            map.insert("kind".into(), Value::String(kind.to_string()));
            map.insert("size".into(), Value::Number(meta.len().into()));
            map.insert("mtime_ns".into(), mtime_ns);
            map.insert("nlink".into(), Value::Number(std::os::unix::fs::MetadataExt::nlink(&meta).into()));
            map.insert("error".into(), Value::Null);
        }
        Err(err) => {
            map.insert("exists".into(), Value::Bool(false));
            map.insert("kind".into(), Value::Null);
            map.insert("size".into(), Value::Null);
            map.insert("mtime_ns".into(), Value::Null);
            map.insert("nlink".into(), Value::Null);
            map.insert("error".into(), Value::String(errno_name(&err)));
        }
    }
    Ok(Value::Object(map))
}

const DEFAULT_SCRIPT_CACHE_ENTRIES: usize = 256;
const MIN_SCRIPT_CACHE_ENTRIES: usize = 1;
const MAX_SCRIPT_CACHE_ENTRIES: usize = 65_536;

struct CachedScriptText {
    stamp: fleetd_infra::filecache::FileStamp,
    text: Arc<str>,
    bytes: usize,
}

#[derive(Default)]
struct ScriptTextCache {
    entries: HashMap<PathBuf, (u64, CachedScriptText)>,
    order: VecDeque<(u64, PathBuf)>,
    seq: u64,
}

impl ScriptTextCache {
    fn get(&self, path: &Path, stamp: fleetd_infra::filecache::FileStamp, max_bytes: u64) -> Option<(Arc<str>, usize)> {
        let (_, entry) = self.entries.get(path)?;
        if entry.stamp == stamp && entry.bytes as u64 <= max_bytes {
            Some((Arc::clone(&entry.text), entry.bytes))
        } else {
            None
        }
    }

    fn insert(&mut self, path: PathBuf, entry: CachedScriptText, max_entries: usize) {
        self.seq = self.seq.wrapping_add(1);
        let s = self.seq;
        self.entries.insert(path.clone(), (s, entry));
        self.order.push_back((s, path));
        self.trim(max_entries);
    }

    fn remove(&mut self, path: &Path) {
        self.entries.remove(path);
    }

    fn trim(&mut self, max_entries: usize) {
        while self.entries.len() > max_entries {
            let Some((s, k)) = self.order.pop_front() else {
                self.entries.clear();
                break;
            };
            if self.entries.get(&k).is_some_and(|(cur, _)| *cur == s) {
                self.entries.remove(&k);
            }
        }
        let compact_bar = max_entries.saturating_mul(4).max(64);
        if self.order.len() > compact_bar {
            let entries = &self.entries;
            self.order.retain(|(s, k)| entries.get(k).is_some_and(|(cur, _)| *cur == *s));
        }
    }
}

static SCRIPT_TEXT_CACHE: OnceLock<Mutex<ScriptTextCache>> = OnceLock::new();

fn script_text_cache() -> &'static Mutex<ScriptTextCache> {
    SCRIPT_TEXT_CACHE.get_or_init(|| Mutex::new(ScriptTextCache::default()))
}

fn script_cache_entries(settings: &BTreeMap<String, Value>) -> usize {
    settings
        .get("hub_cost.script_cache_entries")
        .or_else(|| catalog_default("hub_cost.script_cache_entries"))
        .and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_i64().and_then(|n| u64::try_from(n).ok()))
                .or_else(|| v.as_f64().filter(|f| f.is_finite() && *f >= 0.0).map(|f| f as u64))
        })
        .map(|n| (n as usize).clamp(MIN_SCRIPT_CACHE_ENTRIES, MAX_SCRIPT_CACHE_ENTRIES))
        .unwrap_or(DEFAULT_SCRIPT_CACHE_ENTRIES)
}

/// `path.read`: a bare path reads strict UTF-8 (`{text}`, or `{error: "decode"}`), as `open(path, encoding="utf-8")`,
/// its bytes held by the resident stat-keyed [`fleetd_infra::filecache`] so an unchanged settled file's repeat reads
/// across calls and rungs move 0 bytes; `{path, lossy: true}` reads the bytes and decodes them as Python's
/// `data.decode("utf-8", "replace")` does (each maximal invalid subpart one U+FFFD, `String::from_utf8_lossy`),
/// answering `{text, bytes}` with the raw byte length, backed by the resident-wide stat-keyed script text cache
/// bounded by `hub_cost.script_cache_entries`.
pub fn read_text(args: &Value, max_bytes: u64) -> Result<Value, String> {
    read_text_with_cache_cap(args, max_bytes, DEFAULT_SCRIPT_CACHE_ENTRIES)
}

fn read_text_with_settings(
    args: &Value,
    max_bytes: u64,
    settings: &BTreeMap<String, Value>,
) -> Result<Value, String> {
    let cap = script_cache_entries(settings);
    read_text_with_cache_cap(args, max_bytes, cap)
}

/// The `path.read` error word for a [`fleetd_infra::filecache::read_bounded`] refusal: its over-bound `InvalidData`
/// is the fact's own `too_large`, a non-file keeps the open path's EISDIR/EINVAL split, and the rest name the errno.
fn filecache_read_error(target: &Path, err: &std::io::Error) -> String {
    match err.kind() {
        std::io::ErrorKind::InvalidData => "too_large".to_owned(),
        std::io::ErrorKind::InvalidInput
            if std::fs::symlink_metadata(target).is_ok_and(|m| m.is_dir()) =>
        {
            "EISDIR".to_owned()
        }
        _ => errno_name(err),
    }
}

fn read_text_with_cache_cap(
    args: &Value,
    max_bytes: u64,
    cache_entries: usize,
) -> Result<Value, String> {
    const WANT: &str = "path.read wants one path string, or {path, lossy}";
    let (path, lossy) = match args {
        Value::String(path) => (path.as_str(), false),
        Value::Object(obj) => (
            obj.get("path").and_then(Value::as_str).ok_or_else(|| WANT.to_string())?,
            obj.get("lossy").and_then(Value::as_bool).unwrap_or(false),
        ),
        _ => return Err(WANT.to_string()),
    };
    let path = checked_abs("path.read", path)?;
    let target = match fleetd_infra::fs::shared_target(Path::new(path)) {
        Ok(target) => target,
        Err(err) => return Ok(serde_json::json!({ "error": errno_name(&err) })),
    };
    if !lossy {
        // Strict reads answer through the resident stat-keyed filecache (the gate-2 read-rate cure): an
        // unchanged settled file's repeat reads across calls and rungs move 0 bytes, a moved stamp re-reads.
        let bytes = match fleetd_infra::filecache::read_bounded(&target, max_bytes) {
            Ok(bytes) => bytes,
            Err(err) => return Ok(serde_json::json!({ "error": filecache_read_error(&target, &err) })),
        };
        return match std::str::from_utf8(&bytes) {
            Ok(text) => Ok(serde_json::json!({ "text": text })),
            Err(_) => Ok(serde_json::json!({ "error": "decode" })),
        };
    }
    let before_stamp = fleetd_infra::filecache::FileStamp::of_file(&target);
    if let Some(stamp) = before_stamp {
        if stamp.len <= max_bytes {
            let mut cache = script_text_cache().lock().unwrap_or_else(|e| e.into_inner());
            cache.trim(cache_entries);
            if let Some((text, bytes)) = cache.get(&target, stamp, max_bytes) {
                return Ok(serde_json::json!({ "text": text.as_ref(), "bytes": bytes }));
            }
        } else {
            script_text_cache().lock().unwrap_or_else(|e| e.into_inner()).remove(&target);
        }
    } else {
        script_text_cache().lock().unwrap_or_else(|e| e.into_inner()).remove(&target);
    }
    let mut file = match fleetd_infra::fs::open_no_follow(
        &target,
        std::fs::OpenOptions::new().read(true),
        true,
    ) {
        Ok(file) => file,
        Err(err) => return Ok(serde_json::json!({ "error": errno_name(&err) })),
    };
    let meta = match file.metadata() {
        Ok(meta) => meta,
        Err(err) => return Ok(serde_json::json!({ "error": errno_name(&err) })),
    };
    if !meta.is_file() {
        let code = if meta.is_dir() { "EISDIR" } else { "EINVAL" };
        return Ok(serde_json::json!({ "error": code }));
    }
    let size = meta.len();
    if size > max_bytes {
        return Ok(serde_json::json!({ "error": "too_large" }));
    }
    let mut bytes = Vec::with_capacity(size as usize);
    if let Err(err) = file.by_ref().take(max_bytes.saturating_add(1)).read_to_end(&mut bytes) {
        return Ok(serde_json::json!({ "error": errno_name(&err) }));
    }
    if bytes.len() as u64 > max_bytes {
        return Ok(serde_json::json!({ "error": "too_large" }));
    }
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let byte_len = bytes.len();
    let fd_stamp = meta.is_file().then(|| fleetd_infra::filecache::FileStamp::from_meta(&meta));
    let after_stamp = fleetd_infra::filecache::FileStamp::of_file(&target);
    if let Some(stamp) = before_stamp.filter(|b| fd_stamp == Some(*b) && after_stamp == Some(*b)) {
        let mut cache = script_text_cache().lock().unwrap_or_else(|e| e.into_inner());
        cache.insert(
            target,
            CachedScriptText {
                stamp,
                text: Arc::from(text.as_str()),
                bytes: byte_len,
            },
            cache_entries,
        );
    }
    Ok(serde_json::json!({ "text": text, "bytes": byte_len }))
}

/// Stream SHA-256 of one regular file (bounded at 2 GiB so binary release artifacts hash safely without reading into RAM).
/// Callers pass a canonicalized path (`path.realpath`), so opening with `O_NOFOLLOW` via `fleetd_infra::fs::open_no_follow`
/// eliminates symlink/TOCTOU races while checking `is_file()` on the opened descriptor.
pub fn read_sha256(args: &Value) -> Result<Value, String> {
    const MAX_HASH_BYTES: u64 = 2 << 30;
    let raw = args
        .as_str()
        .ok_or_else(|| "path.sha256 wants one path string".to_string())?;
    let path = checked_abs("path.sha256", raw)?;
    let mut file = match fleetd_infra::fs::open_no_follow(
        Path::new(path),
        std::fs::OpenOptions::new().read(true),
        false,
    ) {
        Ok(f) => f,
        Err(err) => return Ok(serde_json::json!({ "error": errno_name(&err) })),
    };
    let meta = match file.metadata() {
        Ok(m) => m,
        Err(err) => return Ok(serde_json::json!({ "error": errno_name(&err) })),
    };
    if !meta.is_file() {
        return Ok(serde_json::json!({ "error": "not_regular" }));
    }
    if meta.len() > MAX_HASH_BYTES {
        return Ok(serde_json::json!({ "error": "too_large" }));
    }
    let mut hasher = fleetd_infra::crypto::Sha256Running::new();
    let mut buf = vec![0u8; 256 * 1024];
    let mut total: u64 = 0;
    loop {
        let n = match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(err) => return Ok(serde_json::json!({ "error": errno_name(&err) })),
        };
        total = total.saturating_add(n as u64);
        if total > MAX_HASH_BYTES {
            return Ok(serde_json::json!({ "error": "too_large" }));
        }
        hasher.update(&buf[..n]);
    }
    Ok(serde_json::json!({ "sha256": hasher.hexdigest() }))
}

pub fn read_entries(args: &Value) -> Result<Value, String> {
    let path = args
        .as_str()
        .ok_or_else(|| "path.entries wants one path string".to_string())?;
    let path = checked_abs("path.entries", path)?;
    match std::fs::read_dir(path) {
        Ok(iter) => {
            let mut count = 0u64;
            for entry in iter {
                if entry.is_err() {
                    return Ok(Value::Null);
                }
                count += 1;
            }
            Ok(Value::Number(count.into()))
        }
        Err(_) => Ok(Value::Null),
    }
}

pub fn read_listdir(args: &Value) -> Result<Value, String> {
    let obj = args
        .as_object()
        .ok_or_else(|| "path.listdir wants {path, cap}".to_string())?;
    let path = obj
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| "path.listdir.path must be a string".to_string())?;
    let path = checked_abs("path.listdir", path)?;
    let cap = obj
        .get("cap")
        .and_then(Value::as_u64)
        .ok_or_else(|| "path.listdir.cap must be a non-negative integer".to_string())?
        as usize;
    let iter = match std::fs::read_dir(path) {
        Ok(iter) => iter,
        Err(_) => {
            return Ok(serde_json::json!({
                "ok": false,
                "overflow": false,
                "read": 0,
            }));
        }
    };
    let mut names = Vec::new();
    let mut read = 0usize;
    for entry in iter {
        let Ok(entry) = entry else {
            return Ok(serde_json::json!({
                "ok": false,
                "overflow": false,
                "read": read,
            }));
        };
        read += 1;
        if read > cap {
            return Ok(serde_json::json!({
                "ok": false,
                "overflow": true,
                "read": read,
            }));
        }
        names.push(Value::String(
            entry.file_name().to_string_lossy().into_owned(),
        ));
    }
    Ok(serde_json::json!({
        "ok": true,
        "names": names,
        "read": read,
    }))
}

const WALK_MAX_CAP: usize = 20_000;
// Fail closed first.
const WALK_MAX_BYTES: usize = 32 << 10;

fn read_walk(args: &Value) -> Result<Value, String> {
    use std::collections::HashSet;
    use std::os::unix::fs::MetadataExt;
    let obj = args.as_object().ok_or_else(|| "path.walk wants {path, follow, cap}".to_string())?;
    let path = obj.get("path").and_then(Value::as_str).ok_or_else(|| "path.walk wants {path, follow, cap}".to_string())?;
    let root = checked_abs("path.walk", path)?;
    let follow = obj.get("follow").and_then(Value::as_bool).ok_or_else(|| "path.walk wants {path, follow, cap}".to_string())?;
    let cap = obj.get("cap").and_then(Value::as_i64).ok_or_else(|| "path.walk wants {path, follow, cap}".to_string())?.clamp(0, WALK_MAX_CAP as i64) as usize;
    let fold = |list: Option<&Value>| -> HashSet<String> {
        list.and_then(Value::as_array)
            .map(|rows| rows.iter().filter_map(|v| v.as_str().map(|s| s.to_ascii_lowercase())).collect())
            .unwrap_or_default()
    };
    let names = fold(obj.get("names"));
    let markers = fold(obj.get("markers"));
    // `max_bytes` (hub_cost.walk_max_bytes): also sum the sizes of the regular files the walk passes, an lstat each (a
    // stat through links under `follow`), and overflow past it; the answer then carries `bytes`. Without it no file
    // is stat'ed and the answer is unchanged.
    let max_bytes = match obj.get("max_bytes") {
        None | Some(Value::Null) => None,
        Some(v) => Some(v.as_u64().ok_or_else(|| "path.walk max_bytes wants a non-negative integer".to_string())?),
    };
    let max_depth = match obj.get("max_depth") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            usize::try_from(v.as_u64().ok_or_else(|| "path.walk max_depth wants a non-negative integer".to_string())?)
                .unwrap_or(usize::MAX),
        ),
    };
    let mut total_bytes: u64 = 0;
    let filter = obj.get("names").is_some() || obj.get("markers").is_some();
    let fail = |overflow: bool| Ok(serde_json::json!({ "ok": false, "overflow": overflow }));
    if max_depth == Some(0) {
        if cap == 0 { return fail(true); }
        let mut answer = if max_bytes.is_some() {
            serde_json::json!({ "ok": true, "rels": [], "bytes": 0u64 })
        } else {
            serde_json::json!({ "ok": true, "rels": [] })
        };
        if obj.get("entries").and_then(Value::as_bool) == Some(true) {
            answer["entries"] = serde_json::json!(1usize);
        }
        return Ok(answer);
    }
    let mut visited: HashSet<(u64, u64)> = HashSet::new();
    if follow {
        let Ok(meta) = std::fs::metadata(root) else { return fail(false); };
        visited.insert((meta.dev(), meta.ino()));
    }
    let mut stack = vec![(PathBuf::from(root), String::new(), 0usize)];
    let mut rels = Vec::new();
    let mut bytes = 0usize;
    let mut visits = 0usize;
    while let Some((dir, prefix, depth)) = stack.pop() {
        let Ok(listing) = std::fs::read_dir(&dir) else { return fail(false); };
        let mut entries = Vec::new();
        for entry in listing {
            let Ok(entry) = entry else { return fail(false); };
            // Bound the measurement itself: don't stat, collect and sort an entire wide directory before refusing.
            if visits >= cap { return fail(true); }
            visits += 1;
            let Ok(name) = entry.file_name().into_string() else { return fail(false); };
            let full = entry.path();
            let is_dir = if let Some(limit) = max_bytes {
                let meta = if follow { std::fs::metadata(&full) } else { entry.metadata() };
                let meta = match meta {
                    Ok(meta) => meta,
                    // Already counted the directory entry. A missing target has no bytes; other errors hide its size.
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(_) => return fail(false),
                };
                if meta.is_file() {
                    total_bytes = total_bytes.saturating_add(meta.len());
                    if total_bytes > limit { return fail(true); }
                }
                meta.is_dir()
            } else if follow {
                std::fs::metadata(&full).map(|m| m.is_dir()).unwrap_or(false)
            } else {
                entry.file_type().map(|t| t.is_dir()).unwrap_or(false)
            };
            entries.push((name, full, is_dir));
        }
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        let mut subdirs = Vec::new();
        for (name, full, is_dir) in entries {
            let rel = if prefix.is_empty() { name.clone() } else { format!("{prefix}/{name}") };
            let mut emit = true;
            if filter {
                let base = name.to_ascii_lowercase();
                let marked = markers.contains(&base) || rel.split('/').any(|part| markers.contains(&part.to_ascii_lowercase()));
                emit = names.contains(&base) || marked;
            }
            if emit {
                bytes = bytes.saturating_add(rel.len() + 4);
                rels.push(Value::String(rel.clone()));
                if rels.len() > cap || bytes > WALK_MAX_BYTES { return fail(true); }
            }
            if is_dir && max_depth.is_none_or(|limit| depth + 1 < limit) {
                if follow {
                    let Ok(meta) = std::fs::metadata(&full) else { return fail(false); };
                    if !visited.insert((meta.dev(), meta.ino())) { return fail(true); }
                }
                subdirs.push((full, rel, depth + 1));
            }
        }
        for sub in subdirs.into_iter().rev() { stack.push(sub); }
    }
    let mut answer = if max_bytes.is_some() {
        serde_json::json!({ "ok": true, "rels": rels, "bytes": total_bytes })
    } else {
        serde_json::json!({ "ok": true, "rels": rels })
    };
    // `entries: true` (rules/hub_cost.ts measuredWalk): the answer also carries the entries the walk visited, so a call's
    // roots can share one hub_cost.walk_max_entries budget.
    if obj.get("entries").and_then(Value::as_bool) == Some(true) {
        answer["entries"] = serde_json::json!(visits);
    }
    Ok(answer)
}

pub(crate) fn call_chat_dir(
    environ: &BTreeMap<String, String>,
    wired: Option<&std::path::Path>,
    settings: &BTreeMap<String, Value>,
    global_dir: &std::path::Path,
) -> PathBuf {
    if let Some(dir) = environ.get("FLEET_CHAT_DIR").filter(|s| !s.is_empty()) {
        return PathBuf::from(dir);
    }
    if let Some(dir) = wired {
        return dir.to_path_buf();
    }
    let rel = settings
        .get("fleetd.chat_dir")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| fleetd_chat::store::chat_dir_setting(global_dir));
    let root = environ
        .get("FLEETD_STATE_ROOT")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("FLEETD_STATE_ROOT")
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
                .filter(|p| p.starts_with(global_dir))
        });
    let state_root = root.unwrap_or_else(|| fleetd_chat::store::resolve_store_paths(global_dir, None).1);
    state_root.join(rel)
}

#[cfg(test)]
mod failopen_wave4_tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn measured_walk_counts_a_dangling_link_but_not_its_absent_target() {
        let dir = std::env::temp_dir().join(format!("walk-dangling-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        symlink(dir.join("missing"), dir.join("link")).unwrap();
        std::fs::write(dir.join("file"), b"abc").unwrap();
        let walk = |cap| read_walk(&serde_json::json!({"path":dir, "follow":true, "names":[], "cap":cap, "max_bytes":3}));
        let exact = walk(2);
        let over = walk(1);
        std::fs::remove_dir_all(dir).unwrap();
        assert_eq!(exact.unwrap(), serde_json::json!({"ok":true, "rels":[], "bytes":3}));
        assert_eq!(over.unwrap(), serde_json::json!({"ok":false, "overflow":true}));
    }

    #[test]
    fn measured_walk_stops_before_decoding_the_first_over_budget_entry() {
        use std::os::unix::ffi::OsStrExt;
        let dir = std::env::temp_dir().join(format!("walk-budget-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        // A single non-UTF8 name distinguishes overflow at read_dir from decoding the whole directory first.
        std::fs::write(dir.join(std::ffi::OsStr::from_bytes(b"\xff")), b"x").unwrap();
        let result = read_walk(&serde_json::json!({"path":dir, "follow":false, "names":[], "cap":0, "max_bytes":10}));
        std::fs::remove_dir_all(dir).unwrap();
        assert_eq!(result.unwrap(), serde_json::json!({"ok":false, "overflow":true}));
    }

    #[test]
    fn read_json_opt_refuses_symlink_and_dangling_symlink() {
        let dir = std::env::temp_dir().join(format!("failopen-w4-facts-json-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let decoy = dir.join("decoy.json");
        std::fs::write(&decoy, serde_json::to_vec(&serde_json::json!({"ok": true})).unwrap()).unwrap();
        let sym = dir.join("doc.json");
        symlink(&decoy, &sym).unwrap();
        assert!(
            read_json_opt(&sym).is_err(),
            "read_json_opt must refuse symlinked JSON file"
        );

        let dangling = dir.join("dangling.json");
        symlink(dir.join("missing.json"), &dangling).unwrap();
        assert!(
            read_json_opt(&dangling).is_err(),
            "read_json_opt must refuse dangling symlink instead of returning Ok(None)"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_json_opt_serves_settled_unchanged_files_from_filecache() {
        fn rchar() -> u64 {
            let raw = std::fs::read_to_string("/proc/thread-self/io").expect("read /proc/thread-self/io");
            raw.lines()
                .find_map(|l| l.strip_prefix("rchar:")?.trim().parse::<u64>().ok())
                .expect("rchar line")
        }
        let dir = std::env::temp_dir().join(format!(
            "factcache-json-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.subsec_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("state.json");
        // ~192 KiB of JSON: big enough that ten uncached reads are unambiguous rchar.
        let doc = serde_json::json!({"seat": "seat-a", "pad": "x".repeat(192 * 1024)});
        std::fs::write(&path, serde_json::to_vec(&doc).unwrap()).unwrap();
        let _clk = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(3));

        assert_eq!(read_json_opt(&path).unwrap(), Some(doc.clone()));
        let b0 = rchar();
        for _ in 0..10 {
            assert_eq!(read_json_opt(&path).unwrap(), Some(doc.clone()));
        }
        let steady = rchar().saturating_sub(b0);
        eprintln!("10x steady read_json_opt (~192 KiB, same thread): rchar={steady} B");
        assert!(
            steady < 16_384,
            "10 steady read_json_opt calls read {steady} B (expected < 16 KiB vs ~1.9 MiB uncached)"
        );

        // A rewrite moves the stamp: the next call reads the new doc at once.
        let grown = serde_json::json!({"seat": "seat-a", "pad": "x".repeat(192 * 1024), "more": true});
        std::fs::write(&path, serde_json::to_vec(&grown).unwrap()).unwrap();
        assert_eq!(read_json_opt(&path).unwrap(), Some(grown));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_text_rejects_directory_and_symlink_to_dir_before_size_cap() {
        let dir = std::env::temp_dir().join(format!("failopen-w4-facts-text-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let sub = dir.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        let link = dir.join("sub-link");
        symlink(&sub, &link).unwrap();

        let dir_res = read_text(&serde_json::json!(sub.to_str().unwrap()), 0).unwrap();
        assert_ne!(
            dir_res["error"],
            serde_json::json!("too_large"),
            "directory must be refused as non-regular before max_bytes check: {dir_res}"
        );
        let link_res = read_text(&serde_json::json!(link.to_str().unwrap()), 0).unwrap();
        assert_ne!(
            link_res["error"],
            serde_json::json!("too_large"),
            "symlink to directory must be refused as non-regular before max_bytes check: {link_res}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
