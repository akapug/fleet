//! Authenticated native `fleet store *` command handler (`store.command` / `store.options` /
//! `store.learning`) over the server-owned store and registry (Gen3
//! `fleetd/hooks/store/commands.py` + `writecmd.py` + `learning.py`).

use crate::settings_catalog::SettingsCatalog;
use crate::settings_ops::SettingsEngine;
use crate::{registry_bindings, registry_read};
use crate::store_cmd_argv::{
    format_parse_error, header_end, is_writecmd_verb, parse_argv, take_skip, text_page, usage,
    verb_spec, writes as classify_argv_writes,
};
use crate::store_cmd_miss::cmd_miss;
use crate::{configs_cli, store_backup, store_coverage, store_noise, store_whispers};
use crate::store_cmd_read::{
    cmd_counts, cmd_events, cmd_gates_read, cmd_get, cmd_gloss_read, cmd_keywords_read, cmd_list,
    cmd_pinned, decorated, fmt_entry,
};
use crate::store_cmd_write::{
    cmd_add, cmd_doctor, cmd_gates_write, cmd_gloss_write, cmd_lifecycle, cmd_lint,
};
use crate::store_resolve::{rank_multi, Census, ScopeCounts};
use crate::store_scope;
use crate::{store_act, store_jit, store_retag};
use fleetd_infra::argv::{
    self, Arity, FlagSpec, Grammar, Positionals, Repeat, Terminator, UnknownOption,
};
use fleetd_infra::duty::{Call, Duty, Refusal, Writes, WORDS_OP};
use fleetd_infra::pyjson::PyJson;
use fleetd_infra::time::UtcTimestamp;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::fmt::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

const OP: &str = "store.command";
const OPTIONS: &str = "store.options";
const LEARNING: &str = "store.learning";
const REGISTRY_READ: &str = "registry.read";
const ROOTS_PATH: &str = "roots.path";
const ROOTS_PLAN: &str = "roots.plan";
/// `projectmap.read`'s out-of-scope sentence, verbatim (gen3 `projectmap.py:196-197`).
const OUTSIDE_BINDING: &str = "registry.read: the requested project is outside this identity's binding; use your own already-authorized session for that project";
/// gen3 `_authorize`'s missing-capability sentence, verbatim (`storage.py:723-725`).
const SESSION_OPEN_DETAIL: &str = "session.open needs the session.open capability, which this key does not hold; ask the project/repository administrator to perform it from their own already-authorized session or review this identity's scoped grant";
/// `storage.DEFAULT_LIMITS["max_identifier_bytes"]` / `["max_json_items"]`: this duty carries no store limits, so the
/// shipped defaults judge the caller's ids and capability count.
const ID_MAX_BYTES: usize = 256;
const MAX_JSON_ITEMS: usize = 4096;
const STDIN_WINDOW: &str = "argv.stdin_body_window_ms";
const READ_BUDGET: &str = "chat.read_budget_bytes";
const MISS_KIN_WORDS: &str = "store.miss_kin_words";

const ROUTE_DEFAULTS: &str = r#"{"keys":{
    "fleet.culture": {"type":"text", "default":"plain"},
    "argv.stdin_body_window_ms": {"type":"int", "default":200, "min":0, "max":60000},
    "chat.read_budget_bytes": {"type":"int", "default":10240, "min":256, "max":1048576},
    "store.miss_kin_words": {"type":"int", "default":5, "min":1, "max":50},
    "store.miss_transcript_tail_bytes": {"type":"int", "default":67108864, "min":1048576, "max":1073741824},
    "store.resolve_prompt_cap": {"type":"int", "default":4, "min":1, "max":64},
    "inject.fire_log_dir": {"type":"text", "default":"{global}/.state/whisper-fires"},
    "console.whispers_window_h": {"type":"int", "default":24, "min":1, "max":720}
}}"#;

const RESOLVE_CAP: usize = 4;
const NO_MATCH: &str = "fleet store resolve: no JIT match (salience law — generic-only matches never fire); try `fleet store get <id>` for direct lookup\n";
const USAGE: &str = "usage: fleet store resolve <text>   (or pipe prompt text on stdin)\n       fleet store resolve --act '<command>'   (what a tool call's door says)\n";

const RESOLVE_GRAMMAR: Grammar<'static> = Grammar {
    flags: &[FlagSpec {
        name: "--act",
        aliases: &[],
        arity: Arity::OptionalInline,
        repeat: Repeat::All,
    }],
    positionals: Positionals::Intermixed,
    unknown: UnknownOption::Keep,
    terminator: Terminator::DoubleDash,
};

pub struct ResolveDuty {
    state_root: PathBuf,
    front_state_root: Option<PathBuf>,
    settings: SettingsEngine,
    lens: store_scope::RegistryLens,
    /// The operator binding document's rows (gen3 `startbindings.load`), one per proved `(project_id, repo_id)`.
    bindings: Vec<registry_bindings::Binding>,
    /// The canonical two-source registry `registry.read` folds, composed with the bindings above.
    registry: Option<registry_read::Registry>,
    doctor: Option<StoreVerb>,
    /// The release tree whose `culture/` and `contrib/cultures/` a `fleet culture` read resolves (gen3
    /// `culturepaths.REPO`); None falls back to `products::running_release_root` (FLEET_RELEASE_ROOT, then /proc/self/exe).
    release_root: Option<PathBuf>,
    warmed: AtomicBool,
}

/// A `fleet store` verb another duty owns but this op carries: the client sends every `fleet store …` word as
/// `store.command`, so the front binds the owner's answer here. `fleet store doctor` is duty 13's (ledger row
/// `invocation:routes:fleet store doctor`). Takes the words after the verb; answers (stdout, stderr, rc).
pub type StoreVerb = std::sync::Arc<dyn Fn(&[&str]) -> (String, String, u8) + Send + Sync>;

impl ResolveDuty {
    /// `root` is the global store directory supplied by the front's composition,
    /// not the front's service/socket directory or anything from the request.
    pub fn new(root: &Path) -> Self {
        let mut catalog = SettingsCatalog::new();
        catalog
            .load_json_str("fleetd.json", ROUTE_DEFAULTS)
            .expect("shipped store route settings");
        catalog
            .load_json_str("door-notes.json", store_act::DEFAULTS)
            .expect("shipped act route settings");
        catalog
            .load_json_str("store-backup.json", store_backup::DEFAULTS)
            .expect("shipped store-backup route settings");
        catalog
            .load_json_str("configs.json", configs_cli::DEFAULTS)
            .expect("shipped configs route settings");
        let duty = Self {
            state_root: root.to_owned(),
            front_state_root: None,
            settings: SettingsEngine::new(root, catalog),
            lens: store_scope::RegistryLens::new(root),
            bindings: Vec::new(),
            registry: None,
            doctor: None,
            release_root: None,
            warmed: AtomicBool::new(false),
        };
        duty.warm_now();
        duty
    }

    /// Compose the operator registry binding document and the canonical registry pair (gen3 `__main__.build`:
    /// `startbindings.load(args.state_root)` into `compose(registry_bindings=...)`). The document is read once here,
    /// before the front listens; an invalid or ambiguous one refuses this start by gen3's own sentence. Absence is an
    /// empty input, never an inferred binding.
    ///
    /// `state_root` is the front's own state root (gen3 `args.state_root`), not the store's global dir: the document is
    /// a native state-root input beside the admin key. The registry sources keep following the store's global dir
    /// (`registry_paths`).
    pub fn with_operator_bindings(mut self, state_root: &Path) -> Result<Self, String> {
        let bindings = registry_bindings::load(state_root)?;
        let (registry_path, authored_path) =
            registry_bindings::registry_paths(state_root, &self.state_root);
        let registry = registry_read::Registry::new(&registry_path, &authored_path)?;
        self.front_state_root = Some(state_root.to_path_buf());
        self.bindings = bindings;
        self.registry = Some(registry);
        Ok(self)
    }

    /// The release-selected estate (gen3 `startbindings.estate`, `compose.py:782-788`): the one registry key whose
    /// physical directory is the estate home joins the Store's own `(project_id, repo_id)` (`scope`) to one binding.
    /// `registry` is the canonical pair `registry.read` folds.
    ///
    /// The operator document stays authoritative for every pair it names. A document row for the estate's own
    /// `(project_id, repo_id)` wins when it names the same key and directory (one binding, not two); a document row
    /// for that pair naming a different key or directory refuses rather than merging two authorities. The estate adds
    /// its row only while no document row names that pair — a store with per-project issued scopes alongside the
    /// estate's own pair is the live shape, and a document holding only other pairs must not leave the estate unbound.
    /// This is the consumer that turns the live front's `binding absent` into the estate's one row. Called on a duty
    /// built by `new` alone (no document read), it composes the registry from `state_root` itself.
    pub fn with_estate_binding(
        mut self,
        state_root: &Path,
        registry: &registry_read::Registry,
        scope: Option<(String, String)>,
        home: &Path,
    ) -> Result<Self, String> {
        let selected = registry_bindings::estate(registry, scope, home)?;
        // The estate's own physical location, taken once. Every comparison below is against this (never against the
        // estate row's path re-statted later); a location that will not stat is never a match.
        let selected_loc = registry_bindings::Binding::location(&selected.path);
        let same_loc = |path: &str| match (registry_bindings::Binding::location(path), selected_loc.as_ref()) {
            (Some(a), Some(b)) => a == *b,
            _ => false,
        };
        // Scan the WHOLE document set: no first/last match decides. A row for the estate's own pair and a row for
        // another pair on the estate's physical directory are both conflicts unless the one pair row is identical.
        let mut pair_rows: Vec<&registry_bindings::Binding> = Vec::new();
        for named in &self.bindings {
            if named.project_id == selected.project_id && named.repo_id == selected.repo_id {
                pair_rows.push(named);
            } else if same_loc(&named.path) {
                // A different project/repository already claims this physical directory: two identities on one
                // directory would alias each other's records (gen3 `startbindings.load`'s own sentence).
                return Err("use explicit registry bindings or the estate home, not both".to_string());
            }
        }
        if !pair_rows.is_empty() {
            // Exactly one row for the pair, naming the same key and the same directory: that one binding wins.
            let only = pair_rows.len() == 1;
            if only && pair_rows[0].key == selected.key && same_loc(&pair_rows[0].path) {
                return Ok(self);
            }
            return Err("use explicit registry bindings or the estate home, not both".to_string());
        }
        self.bindings.push(selected);
        // The registry the estate selected against is the one `registry.read` folds, whether the caller composed it
        // with `with_operator_bindings` already or only now. Rebuilding from the same paths keeps one pair.
        if self.registry.is_none() {
            let (registry_path, authored_path) =
                registry_bindings::registry_paths(state_root, &self.state_root);
            self.registry = Some(registry_read::Registry::new(&registry_path, &authored_path)?);
        }
        Ok(self)
    }

    /// The operator bindings this duty reads `registry.read` against (a snapshot): the estate's one row after
    /// [`with_estate_binding`], or whatever `with_operator_bindings` loaded.
    pub fn bindings(&self) -> &[registry_bindings::Binding] {
        &self.bindings
    }

    /// Synchronously pre-warm the store JIT lanes (global + populated sibling project stores)
    /// before the front binds its listening socket. Safe on an empty home.
    pub fn warm_now(&self) -> store_jit::WarmReport {
        let now = crate::time::now();
        let report = store_jit::warm_discovered(&self.state_root, now);
        self.warmed.store(true, Ordering::Release);
        report
    }

    /// Bind `fleet store doctor` to its owning duty's answer (duty 13).
    pub fn with_doctor(mut self, doctor: StoreVerb) -> Self {
        self.doctor = Some(doctor);
        self
    }

    /// The release tree a `fleet culture` read resolves `culture/` and `contrib/cultures/` from (gen3
    /// `culturepaths.REPO`). The front composes this from its own running exe (gen3's `own_release_root`), so a served
    /// culture resolves against the release actually running, not the test process's exe.
    pub fn with_release_root(mut self, root: Option<PathBuf>) -> Self {
        self.release_root = root;
        self
    }

    /// `store.learning`: gen3 `fleetd/hooks/store/learning.py::assess` with its
    /// construction-bound `task_get` reader. Gen3 binds that reader only through
    /// the `learning_scope` compose seam (`compose.py:871-873`), which production
    /// `fleetd.__main__.build` never passes — so the faithful production answer
    /// validates the `task` grammar exactly as `assess` does, then stops at the
    /// missing-reader refusal. Oracle at gen3 53b388d0ad62:
    /// `assess({}, t, task_get=None)` -> REFUSED canonical_task_id_required for
    /// every non-`task/<id>` value, REFUSED canonical_task_reader_unavailable
    /// for `task/<id>`.
    fn learning(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        let reason = match call.request.get("task").and_then(Value::as_str) {
            Some(t) if t.starts_with("task/") && t != "task/" => {
                "canonical_task_reader_unavailable"
            }
            _ => "canonical_task_id_required",
        };
        Ok(json!({"status": "REFUSED", "reason": reason}))
    }

    /// `registry.read` (gen3 `fleetd/projectmap.py::build`'s `read`): the caller's proved `(project_id, repo_id)`
    /// selects the operator bindings (`scoped`), an explicit key must be inside that scope, and the canonical registry
    /// must hold every scoped key at the binding's physical directory. A JSON null key is `request.get("key") is None`
    /// in gen3 — absent, not malformed.
    fn registry_read(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        let ctx = authorized(call)?;
        self.registry_answer(&ctx, call.request.get("key"))
    }

    /// The registry read over an already-proved caller. `root` shares it: gen3 `projectstate.read` calls the same
    /// `registry.read` handler before its own branch.
    fn registry_answer(&self, ctx: &Context, key: Option<&Value>) -> Result<Value, Refusal> {
        let wanted = match key.filter(|k| !k.is_null()) {
            None => None,
            Some(k) => match k.as_str().filter(|k| !k.is_empty()) {
                Some(k) => Some(k),
                None => return Err(Refusal::new("invalid_request")),
            },
        };
        let mut out = Map::new();
        for (key, record) in self.bound_records(ctx, wanted)? {
            out.insert(key, registry_read::to_json(&record));
        }
        Ok(json!({"state": "KNOWN", "projects": out}))
    }

    /// Internal composition port for land custody, after the front proves the pair. Unlike `registry.read`,
    /// the lander needs one physical repository, not a list of scoped registry records. None: no operator binding for the
    /// pair (the land service says what that caller may still read); Err: a binding that no longer reads.
    pub fn bound_land_root(&self, project_id: &str, repo_id: &str) -> Result<Option<PathBuf>, Refusal> {
        let ctx = Context { project_id: project_id.to_owned(), repo_id: Some(repo_id.to_owned()) };
        let changed = || Refusal::with("land_custody_state", "UNKNOWN: canonical land binding changed");
        let records = match self.bound_records(&ctx, None) {
            Ok(records) => records,
            Err(e) if e == binding_absent() => return Ok(None),
            Err(_) => return Err(changed()),
        };
        let [(_, record)] = records.as_slice() else { return Ok(None) };
        let path = record.get("path").and_then(PyJson::as_str).ok_or_else(changed)?;
        std::fs::canonicalize(path).map(Some).map_err(|_| changed())
    }

    fn bound_records(&self, ctx: &Context, wanted: Option<&str>) -> Result<Vec<(String, PyJson)>, Refusal> {
        let mut scoped: BTreeMap<&str, &registry_bindings::Binding> = BTreeMap::new();
        for binding in &self.bindings {
            if binding.project_id != ctx.project_id
                || Some(binding.repo_id.as_str()) != ctx.repo_id.as_deref()
                || wanted.is_some_and(|key| binding.key != key)
            {
                continue;
            }
            scoped.insert(binding.key.as_str(), binding);
        }
        if let Some(key) = wanted {
            if !scoped.contains_key(key) {
                return Err(Refusal::with("AUTH_DENIED", OUTSIDE_BINDING));
            }
        }
        // `registry is None or not scoped`.
        let Some(registry) = &self.registry else {
            return Err(binding_absent());
        };
        if scoped.is_empty() {
            return Err(binding_absent());
        }
        let unavailable = || Refusal::with("registry_unknown", "UNKNOWN: registry or binding unavailable");
        let keys: Vec<String> = scoped.keys().map(|key| (*key).to_owned()).collect();
        let projects = registry.records(&keys).map_err(|_| unavailable())?;
        for (key, record) in &projects {
            let bound = scoped.get(key.as_str()).ok_or_else(unavailable)?;
            if !bound.check(record) {
                return Err(unavailable());
            }
        }
        Ok(projects)
    }

    /// `roots.path` / `roots.plan` (gen3 `fleetd/projectstate.py::build`'s `read`): an explicit project key is
    /// demanded first (`invalid_request`), then the same `registry.read` handler runs and its refusal passes through
    /// unchanged. Production composes no adopted project root (`projectstate.build(roots=())`), so every bound project
    /// is `project_state_unknown` here, after the binding check — `rel` and the depth/inventory branches never run.
    fn roots(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        let key = match call.request.get("key").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            Some(key) => key,
            None => return Err(Refusal::with("invalid_request", "an explicit project key is required")),
        };
        let ctx = authorized(call)?;
        self.registry_answer(&ctx, Some(&Value::String(key.to_owned())))?;
        Err(Refusal::with("project_state_unknown", "UNKNOWN: bound project input unavailable"))
    }

    fn options(&self) -> Result<Value, Refusal> {
        let value = self
            .settings
            .get(STDIN_WINDOW, None, wall_time()?)
            .map_err(|_| Refusal::new("internal_error"))?
            .value;
        Ok(json!({"stdin_window_ms": value}))
    }

    fn int_setting(&self, key: &str, fallback: usize, now: f64) -> usize {
        self.settings
            .get(key, None, now)
            .ok()
            .and_then(|r| r.value.as_u64())
            .map(|n| n as usize)
            .unwrap_or(fallback)
    }
}

/// gen3 `storage._context`'s caller half: the ids and scopes an attested identity row carries, reduced to what this
/// read asks.
struct Context {
    project_id: String,
    repo_id: Option<String>,
}

/// `registry.read`'s and `roots.*`'s authorization (gen3 `Store._context`, then `_authorize("session.open")` inside the
/// read's own transaction, `storage.py:700-755`): the attested row's shape, then the live recheck.
///
/// The row is what the front attested when the key proved itself on this connection, a copy taken before this call:
/// never the authority. The roster rechecks it against the identity store in this call ([`Roster::authorize`]), so a
/// key revoked, a session ended, an incarnation retired or a team moved since the proof is `AUTH_DENIED` here, before
/// the binding scope is read.
///
/// [`Roster::authorize`]: fleetd_infra::duty::Roster::authorize
fn authorized(call: &Call<'_>) -> Result<Context, Refusal> {
    let caller = call.caller.unwrap_or(&Value::Null);
    let ctx = context(caller)?;
    call.roster.authorize(caller, "session.open")?;
    Ok(ctx)
}

/// gen3 `Store._context` and `has_capability`'s shape law over the attested row: required members, no unknown member,
/// ids in `_ID`, capabilities a list of ids, `session.open` among them, with gen3's own refusals. It reads the row only;
/// [`authorized`] rechecks what the row claims against the store. `harness` is the one member a gen5 row carries that a
/// gen3 context does not: it names the seat record's harness and is never authority.
fn context(caller: &Value) -> Result<Context, Refusal> {
    const REQUIRED: [&str; 5] = ["principal_id", "project_id", "repo_id", "session_id", "capabilities"];
    const OPTIONAL: [&str; 7] = [
        "team_id",
        "incarnation_id",
        "seat_id",
        "name",
        "public_key_hex",
        "native_joined",
        "harness",
    ];
    let Some(row) = caller.as_object() else {
        return Err(Refusal::new("AUTH_DENIED"));
    };
    if REQUIRED.iter().any(|key| !row.contains_key(*key))
        || row
            .keys()
            .any(|key| !REQUIRED.contains(&key.as_str()) && !OPTIONAL.contains(&key.as_str()))
    {
        return Err(Refusal::new("AUTH_DENIED"));
    }
    if row.get("native_joined").is_some_and(|v| !v.is_boolean()) {
        return Err(Refusal::new("AUTH_DENIED"));
    }
    // `_id` on every required id but capabilities; `repo_id` may be None, and only None.
    let id = |key: &str| -> Result<&str, Refusal> {
        match row.get(key) {
            Some(Value::String(text)) if id_is_valid(text) => Ok(text),
            _ => Err(Refusal::new("INVALID_INPUT")),
        }
    };
    let _principal = id("principal_id")?;
    let project_id = id("project_id")?.to_owned();
    let _session = id("session_id")?;
    let repo_id = match row.get("repo_id") {
        Some(Value::Null) => None,
        Some(Value::String(text)) if id_is_valid(text) => Some(text.clone()),
        _ => return Err(Refusal::new("INVALID_INPUT")),
    };
    let Some(Value::Array(caps)) = row.get("capabilities") else {
        return Err(Refusal::new("AUTH_DENIED"));
    };
    if caps.len() > MAX_JSON_ITEMS {
        return Err(Refusal::new("AUTH_DENIED"));
    }
    let mut session_open = false;
    for cap in caps {
        let Some(text) = cap.as_str().filter(|cap| id_is_valid(cap)) else {
            return Err(Refusal::new("INVALID_INPUT"));
        };
        session_open |= text == "session.open";
    }
    if !session_open {
        return Err(Refusal::with("AUTH_DENIED", SESSION_OPEN_DETAIL));
    }
    Ok(Context { project_id, repo_id })
}

/// `storage._ID`: `[A-Za-z0-9][A-Za-z0-9_.:/-]*` over ASCII, at most `max_identifier_bytes`.
fn id_is_valid(value: &str) -> bool {
    let bytes = value.as_bytes();
    let Some((first, rest)) = bytes.split_first() else {
        return false;
    };
    bytes.len() <= ID_MAX_BYTES
        && first.is_ascii_alphanumeric()
        && rest.iter().all(|b| {
            b.is_ascii_alphanumeric() || matches!(*b, b'_' | b'.' | b':' | b'/' | b'-')
        })
}

fn binding_absent() -> Refusal {
    Refusal::with("registry_unknown", "UNKNOWN: binding absent")
}

fn classify_writes(request: &Map<String, Value>) -> bool {
    let Some(args) = request.get("args").and_then(Value::as_array) else {
        return false;
    };
    let Some(words) = args.iter().map(Value::as_str).collect::<Option<Vec<_>>>() else {
        return false;
    };
    classify_argv_writes(&words)
}

/// `cli.run` write classifier for duty-11 verbs (`configs edit|restore` write unless help or
/// `--dry-run`; `store backup` is read-only — gen3 `fleetd/seats/ops.py` `WRITES`/`writes`).
fn classify_cli_writes(request: &Map<String, Value>) -> bool {
    let Some(words) = fleetd_infra::duty::words(request) else {
        return false;
    };
    if argv::asks_help(&words) || words.iter().any(|w| w == "--dry-run") {
        return false;
    }
    matches!(
        (words.first().map(String::as_str), words.get(1).map(String::as_str)),
        (Some("configs"), Some("edit" | "restore"))
    )
}

/// The actor a store write records: the seat the caller's key proves, by name (gen3 fleetd/hooks/store/ops.py
/// `caller.bind_seat(context.get("name") if context.get("seat_id") else None)`), else none.
fn caller_actor(call: &Call<'_>) -> String {
    call.seat().unwrap_or("").to_string()
}

impl Duty for ResolveDuty {
    fn number(&self) -> u8 {
        11
    }

    fn ops(&self) -> &[&'static str] {
        &[OP, OPTIONS, LEARNING, REGISTRY_READ, ROOTS_PATH, ROOTS_PLAN]
    }

    fn verbs(&self) -> &[&'static str] {
        &["configs edit", "configs restore", "store backup", "culture", "inject"]
    }

    fn call(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        if call.caller.is_none() {
            return Err(Refusal::new("authentication_required"));
        }
        match call.op {
            OPTIONS => return self.options(),
            LEARNING => return self.learning(call),
            REGISTRY_READ => return self.registry_read(call),
            ROOTS_PATH | ROOTS_PLAN => return self.roots(call),
            WORDS_OP => return self.cli_run(call),
            OP => {}
            _ => return Err(Refusal::new("unsupported_operation")),
        }
        let request = call.request;
        let invalid = || Refusal::new("invalid_store_command");
        let args = request
            .get("args")
            .and_then(Value::as_array)
            .ok_or_else(invalid)?;
        let args = args
            .iter()
            .map(Value::as_str)
            .collect::<Option<Vec<_>>>()
            .ok_or_else(invalid)?;
        if request.get("cwd").is_some_and(|v| !v.is_string())
            || request.get("stdin").is_some_and(|v| !v.is_string())
            || request.get("whole").is_some_and(|v| !v.is_boolean())
        {
            return Err(invalid());
        }
        if let (Some(("doctor", rest)), Some(doctor)) = (args.split_first().map(|(verb, rest)| (*verb, rest)), &self.doctor) {
            let (stdout, stderr, rc) = doctor(rest);
            return Ok(answer(&stdout, &stderr, rc));
        }
        let cwd = request.get("cwd").and_then(Value::as_str).unwrap_or("");
        let stdin = request.get("stdin").and_then(Value::as_str).unwrap_or("");
        let whole = request
            .get("whole")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let actor = caller_actor(call);
        self.dispatch(&args, cwd, stdin, whole, &actor)
    }

    fn writes(&self, op: &str) -> Option<Writes> {
        match op {
            OP => Some(classify_writes as Writes),
            WORDS_OP => Some(classify_cli_writes as Writes),
            _ => None,
        }
    }

    fn warm(&self) -> bool {
        self.warmed.load(Ordering::Acquire)
    }
}

impl ResolveDuty {
    fn cli_run(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        let words = call.words();
        let cwd = call.request.get("cwd").and_then(Value::as_str);
        let now = wall_time()?;
        match (
            words.first().map(String::as_str),
            words.get(1).map(String::as_str),
        ) {
            (Some("store"), Some("backup")) => {
                let rest: Vec<&str> = words[2..].iter().map(String::as_str).collect();
                Ok(store_backup::serve(&self.state_root, &self.settings, &rest, cwd, now).to_value())
            }
            (Some("configs"), _) => Ok(configs_cli::serve(
                &self.state_root,
                self.front_state_root.as_deref(),
                &self.settings,
                &words,
                cwd,
                call.stdin(),
                now,
            )
            .to_value()),
            (Some("culture"), _) => Ok(crate::cultureverb::serve(
                &self.state_root,
                self.release_root.as_deref(),
                &words[1..],
                cwd,
            )),
            (Some("inject"), _) => Ok(self.inject_cli(&words, call.stdin(), now)),
            _ => Err(Refusal::new("unsupported_operation")),
        }
    }

    /// `fleet inject` (gen3 `fleetd/injectverb.py:32` `serve`): the per-turn context for some text. The grammar is gen3's
    /// exactly (USAGE, KNOWN, VALUED, the cut flags refused by name, inline text else stdin, `--hook-json` over a hook
    /// payload). The prose is gen5's budgeter (`crate::inject::build_inject`): the store JIT hits for the text, budgeted
    /// to `inject.frontier_prose_max_tokens` (200) and `inject.max_bytes` (1600), gated by `inject.enabled` and a
    /// sub-32B local model. A plain call answers the prose lines; `--json` the census; `--hook-json` the hook envelope;
    /// `--explain` names what the budgeter spent (gen3's `_explain` is not yet ported, so it answers the budget summary).
    fn inject_cli(&self, words: &[String], stdin: Option<&str>, now: f64) -> Value {
        const USAGE: &str =
            "usage: fleet inject [TEXT] [--project P] [--json] [--explain] [--hook-json]  (TEXT or stdin)";
        const KNOWN: [&str; 4] = ["--project", "--json", "--explain", "--hook-json"];
        const VALUED: [&str; 1] = ["--project"];
        const CUT_FLAGS: [&str; 12] = [
            "--lane-report",
            "--compare-report",
            "--moment-report",
            "--days",
            "--replay",
            "--gold",
            "--labels",
            "--limit",
            "--recorded",
            "--out",
            "--init-ledger",
            "--min-fires",
        ];
        const CUT_WHY: &str = "cut 11-07: no call in the 14 days measured";

        let args = &words[1..];

        if argv::asks_help(args) {
            return json!({"lines": [USAGE], "notes": [], "rc": 0});
        }
        let mut project: Option<String> = None;
        let mut inline: Option<String> = None;
        let mut hook_json = false;
        let mut as_json = false;
        let mut explain = false;
        let mut i = 0;
        while i < args.len() {
            let a = &args[i];
            if CUT_FLAGS.contains(&a.as_str()) {
                return json!({"lines": [], "notes": [format!("fleet inject: {a} is {CUT_WHY}")], "rc": 2});
            }
            if VALUED.contains(&a.as_str()) {
                match args.get(i + 1) {
                    Some(v) if !v.starts_with('-') => {
                        if a == "--project" && project.is_none() {
                            project = Some(v.clone());
                        }
                        i += 2;
                        continue;
                    }
                    _ => {
                        return json!({"lines": [], "notes": [format!("fleet inject: {a} needs a value")], "rc": 2});
                    }
                }
            }
            if a.starts_with('-') {
                if !KNOWN.contains(&a.as_str()) {
                    return json!({"lines": [], "notes": [format!("fleet inject: unknown arg '{a}' ({});", &USAGE["usage: ".len()..])], "rc": 2});
                }
                match a.as_str() {
                    "--hook-json" => hook_json = true,
                    "--json" => as_json = true,
                    "--explain" => explain = true,
                    _ => {}
                }
            } else if inline.is_none() {
                inline = Some(a.clone());
            }
            i += 1;
        }

        let stdin = stdin.unwrap_or("");

        // The text: a hook payload under --hook-json, else an inline non-flag word, else stdin (gen3 `_turn`). The
        // project is the hook payload's cwd-derived project (gen5 reads it by cwd alone, as `store resolve` does; gen3's
        // session-fallback seat-project read is not built here), so the session is not read.
        let (text, hook_cwd) = if hook_json {
            let parsed: Value = match serde_json::from_str::<Value>(stdin) {
                Ok(v) => v,
                // A garbled hook payload injects nothing, rc 0, never blocks (gen3 `serve`).
                Err(_) => return json!({"lines": [], "notes": [], "rc": 0}),
            };
            let prompt = parsed.get("prompt").and_then(Value::as_str).unwrap_or("");
            let cwd = parsed.get("cwd").and_then(Value::as_str).filter(|s| !s.is_empty());
            (prompt.to_string(), cwd.map(str::to_string))
        } else {
            (inline.unwrap_or_else(|| stdin.to_string()), None)
        };

        // The project: --project, else a hook payload's cwd-derived project (gen3 `prompt.project_of`), else none.
        let project = project.or_else(|| {
            hook_cwd.as_deref().and_then(|cwd| self.lens.project_for_cwd(cwd).ok().flatten())
        });

        let result = crate::inject::build_inject(&crate::inject::InjectRequest {
            state_root: &self.state_root,
            project: project.as_deref(),
            prompt: &text,
            model_family: "",
            model_params_b: None,
            is_local_model: false,
            arrival: crate::inject::ArrivalKind::UserPrompt,
            max_bytes_override: None,
            now,
        });

        if hook_json {
            // gen3 `--hook-json` answers `prompt.body`'s hook envelope as the call's lines; gen5's counterpart is
            // `InjectResult::hook_json`, serialized as the one line the hook consumer reads.
            return json!({"lines": [result.hook_json().to_string()], "notes": [], "rc": 0});
        }
        if explain {
            // gen3 `--explain` walks the JIT probe scores; gen5's `_explain` is not yet ported, so this names the budget.
            let mut lines = vec![format!(
                "inject: {} tokens, {} bytes across {} admitted, {} dropped",
                result.tokens,
                result.bytes,
                result.admitted_ids.len(),
                result.dropped_ids.len()
            )];
            if let Some(gate) = &result.gate_blocked {
                lines.push(format!("gate: {gate}"));
            }
            if !result.admitted_ids.is_empty() {
                lines.push(format!("admitted: {}", result.admitted_ids.join(", ")));
            }
            if !result.dropped_ids.is_empty() {
                lines.push(format!("dropped: {}", result.dropped_ids.join(", ")));
            }
            return json!({"lines": lines, "notes": [], "rc": 0});
        }
        if as_json {
            return json!({"lines": [result.hook_json().to_string()], "notes": [], "rc": 0});
        }
        let lines: Vec<String> = if result.prose.is_empty() {
            Vec::new()
        } else {
            result.prose.split('\n').map(str::to_string).collect()
        };
        json!({"lines": lines, "notes": [], "rc": 0})
    }

    fn dispatch(
        &self,
        raw_args: &[&str],
        cwd: &str,
        stdin: &str,
        whole: bool,
        actor: &str,
    ) -> Result<Value, Refusal> {
        let Some((&cmd, rest_initial)) = raw_args.split_first() else {
            return Ok(answer("", "fleet store: unknown native store verb\n", 2));
        };
        if matches!(cmd, "--help" | "-h") && rest_initial.is_empty() {
            return Ok(answer("usage: fleet store <verb> [--help]\n  verbs: add, backup, confirm, counts, coverage, demote, doctor, events, evidence, gates, get, gloss, keywords, lint, list, miss, noise, pin, pinned, practice, reject, rescope, resolve, retire, retract, revise, supersede, warrant, whispers, xrev-clear\n", "", 0));
        }
        let paged = matches!(cmd, "list" | "events");
        let (skip, after_skip) = if paged {
            match take_skip(rest_initial) {
                Ok(v) => v,
                Err(bad) => return Ok(answer("", &format!("fleet store {cmd}: {bad}\n"), 2)),
            }
        } else {
            (0usize, rest_initial.to_vec())
        };

        let mut tail = after_skip.clone();
        let hdr_end = header_end(cmd, &tail);
        let mut proj_positions = tail[..hdr_end]
            .iter()
            .enumerate()
            .filter(|(_, w)| **w == "--project");
        let explicit = if let Some((at, _)) = proj_positions.next() {
            if proj_positions.next().is_some() {
                return Ok(answer(
                    "",
                    "fleet store: --project may appear only once\n",
                    2,
                ));
            }
            let Some(&name) = tail.get(at + 1) else {
                return Ok(answer("", "fleet store: --project needs a name\n", 2));
            };
            if !store_scope::valid_project(name) {
                return Ok(answer(
                    "",
                    "fleet store: --project needs a registry name, never a path or malformed field\n",
                    2,
                ));
            }
            tail.drain(at..at + 2);
            Some(name)
        } else {
            None
        };

        if cmd == "resolve" {
            return self.resolve(&tail, explicit, stdin, cwd);
        }

        // `fleet store backup` is gen3's seats-ops verb: RAW words after the verb, no flag
        // grammar, its own usage text — it must run before the generic --help/verb_spec arms.
        if cmd == "backup" {
            let now = wall_time()?;
            let (out, err, rc) =
                store_backup::cmd_backup(&self.state_root, &self.settings, &tail, Some(cwd), now);
            return Ok(answer(&out, &err, rc));
        }

        let now = wall_time()?;
        let selected = match explicit {
            Some(name) => Some(name.to_owned()),
            None if cmd != "add" => self.lens.project_for_cwd(cwd)?,
            None => None,
        };
        let project = selected.as_deref();
        let scope_err = if explicit.is_none() && cmd != "add" {
            if let Some(proj) = project {
                let lane = store_jit::lane(&self.state_root, Some(proj), now);
                scope_notice(proj, &lane.scope_counts)
            } else {
                String::new()
            }
        } else {
            String::new()
        };

        if cmd == "add" {
            let (out, err, rc) = cmd_add(&self.state_root, &tail, project, actor, now);
            return Ok(answer(&out, &format!("{scope_err}{err}"), rc));
        }

        if verb_spec(cmd).is_none() {
            return Ok(answer(
                "",
                &format!("{scope_err}fleet store: unknown native store verb\n"),
                2,
            ));
        }

        if matches!(tail.as_slice(), ["--help" | "-h"]) {
            let text = usage(cmd).unwrap_or_default();
            return Ok(answer(&format!("{text}\n"), &scope_err, 0));
        }

        if cmd == "gloss" {
            let end = header_end("gloss", &tail);
            if !tail.is_empty()
                && tail[..end]
                    .iter()
                    .any(|f| matches!(*f, "--set" | "--clear"))
            {
                let (out, err, rc) = cmd_gloss_write(&self.state_root, &tail, project, now);
                return Ok(answer(&out, &format!("{scope_err}{err}"), rc));
            }
        }

        let ns = match parse_argv(cmd, &tail) {
            Ok(ns) => ns,
            Err(perr) => {
                return Ok(answer(
                    "",
                    &format!("{scope_err}{}", format_parse_error(cmd, &perr)),
                    2,
                ));
            }
        };

        let (mut out, err, rc) = if is_writecmd_verb(cmd) {
            cmd_lifecycle(&self.state_root, cmd, &ns, project, actor, now)
        } else {
            match cmd {
                "get" => cmd_get(&self.state_root, &ns, project, now),
                "list" => cmd_list(&self.state_root, &ns, project, now),
                "pinned" => cmd_pinned(&self.state_root, &ns, project, now),
                "counts" => cmd_counts(&self.state_root, project, now),
                "events" => cmd_events(&self.state_root, &ns),
                "lint" => cmd_lint(&self.state_root, project, now),
                "doctor" => cmd_doctor(&self.state_root, project, ns.has("--fix")),
                "miss" => {
                    let floor = self.int_setting(MISS_KIN_WORDS, 5, now);
                    cmd_miss(
                        &self.state_root,
                        &self.settings,
                        &ns,
                        project,
                        actor,
                        cwd,
                        floor,
                        now,
                    )
                }
                "keywords" => store_retag::keywords(&self.state_root, &tail, project, actor, now)
                    .unwrap_or_else(|| cmd_keywords_read(&self.state_root, &ns, project, now)),
                "gates" => {
                    if !ns.pos.is_empty()
                        && ["--add", "--remove", "--set"].iter().any(|f| ns.has(f))
                    {
                        cmd_gates_write(&self.state_root, &ns, project, now)
                    } else {
                        cmd_gates_read(&self.state_root, &ns, project, now)
                    }
                }
                "gloss" => cmd_gloss_read(&self.state_root, &ns, project, now),
                "noise" => {
                    let (out, rc) =
                        store_noise::cmd_noise(&self.state_root, &self.settings, &ns, project, now);
                    (out, String::new(), rc)
                }
                "whispers" => store_whispers::cmd_whispers(
                    &self.state_root,
                    &self.settings,
                    &ns,
                    now,
                ),
                "coverage" => store_coverage::cmd_coverage(
                    &self.state_root,
                    &self.settings,
                    &self.lens,
                    &ns,
                    project,
                    now,
                ),
                _ => (
                    String::new(),
                    "fleet store: unknown native store verb\n".to_string(),
                    2,
                ),
            }
        };

        if paged && !whole && rc == 0 {
            if skip > 0 {
                let kept: Vec<&str> = out.split_inclusive('\n').skip(skip).collect();
                out = kept.concat();
            }
            let budget = self.int_setting(READ_BUDGET, 10240, now);
            out = text_page(&out, budget, |k| {
                let mut parts = vec![format!("fleet store {cmd}")];
                for a in &after_skip {
                    parts.push((*a).to_string());
                }
                parts.push("--skip".to_string());
                parts.push((skip + k).to_string());
                parts.join(" ")
            });
        }

        Ok(answer(&out, &format!("{scope_err}{err}"), rc))
    }

    fn resolve(
        &self,
        tail: &[&str],
        explicit: Option<&str>,
        stdin: &str,
        cwd: &str,
    ) -> Result<Value, Refusal> {
        if matches!(tail, ["--help" | "-h"]) {
            return Ok(answer(
                "usage: fleet store resolve <text...> [--act] [--project P]\n",
                "",
                0,
            ));
        }
        let parsed =
            argv::parse(RESOLVE_GRAMMAR, tail).map_err(|_| Refusal::new("internal_error"))?;
        let mut acts = parsed.effective("--act");
        let act = acts.next();
        if let Some(act) = act {
            if let Some(value) = &act.value {
                return Ok(argument_error(if value.text.is_empty() {
                    "--act= needs a value after the equals"
                } else {
                    "--act takes no value"
                }));
            }
            if acts.next().is_some() {
                return Ok(argument_error("--act may appear only once"));
            }
        }
        let text = parsed
            .remaining
            .iter()
            .map(|word| word.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        let from_args = !text.trim().is_empty();
        let text = if from_args { text.trim() } else { stdin };
        if text.trim().is_empty() {
            return Ok(answer("", USAGE, 2));
        }
        let selected = match explicit {
            Some(name) => Some(name.to_owned()),
            None => self.lens.project_for_cwd(cwd)?,
        };
        let project = selected.as_deref();
        let now = wall_time()?;
        let lane = store_jit::lane(&self.state_root, project, now);
        let stderr = project
            .filter(|_| explicit.is_none())
            .map(|project| scope_notice(project, &lane.scope_counts))
            .unwrap_or_default();
        if act.is_some() {
            return match store_act::explain(text, &lane, project, &self.settings, now)
                .map_err(|_| Refusal::new("internal_error"))?
            {
                Some(stdout) => Ok(answer(&stdout, &stderr, 0)),
                None => Ok(answer(
                    "",
                    &format!("{stderr}fleet store resolve --act: shell syntax is unresolved; no route judgment was made\n"),
                    2,
                )),
            };
        }
        let census = Census::load(&self.state_root);
        let multi = rank_multi(&self.state_root);
        let hits = lane.resolve(text, &census, multi, RESOLVE_CAP);
        let mut stdout = String::new();
        for (entry, _) in &hits {
            writeln!(stdout, "{}", fmt_entry(entry)).map_err(|_| Refusal::new("internal_error"))?;
        }
        for entry in lane.withdrawn_matches(text) {
            let id = &entry.id;
            let stamp = decorated(&entry.display.retracted_ts, " (", ")");
            writeln!(
                stdout,
                "  [retracted] {id} — the owner withdrew this premise{stamp}; not answered. `fleet store get {id}` reads why."
            )
            .map_err(|_| Refusal::new("internal_error"))?;
        }
        if hits.is_empty() && from_args {
            let inventory = project.map(|_| store_jit::lane(&self.state_root, None, now));
            let held = inventory
                .as_ref()
                .map(|lane| lane.resolve(text, &census, multi, RESOLVE_CAP))
                .unwrap_or_default();
            if let Some(project) = project.filter(|_| !held.is_empty()) {
                let n = held.len();
                writeln!(
                    stdout,
                    "fleet store resolve: nothing admitted to project '{project}'; {n} match{} held to another project's lens:",
                    if n == 1 { "" } else { "es" }
                )
                .map_err(|_| Refusal::new("internal_error"))?;
                for (entry, _) in held {
                    let owner = entry.project_owner();
                    writeln!(
                        stdout,
                        "  {}:{} (about {owner}) — `fleet store resolve --project {owner} ...` reads it",
                        entry.entry_type, entry.id
                    )
                    .map_err(|_| Refusal::new("internal_error"))?;
                }
            } else {
                stdout.push_str(NO_MATCH);
            }
        }
        Ok(answer(&stdout, &stderr, 0))
    }
}

fn wall_time() -> Result<f64, Refusal> {
    UtcTimestamp::now()
        .map(UtcTimestamp::as_unix_f64)
        .ok_or_else(|| Refusal::new("internal_error"))
}

fn scope_notice(project: &str, counts: &ScopeCounts) -> String {
    let ScopeCounts {
        shared,
        own,
        held,
        derived,
    } = *counts;
    if own + held + derived == 0 {
        return String::new();
    }
    let base = if own == 0 {
        format!(
            "it holds no rules of its own here, so this reads the {shared} global rule{}",
            plural(shared)
        )
    } else {
        format!(
            "this reads its {own} own rule{} and {shared} global one{}",
            plural(own),
            plural(shared)
        )
    };
    let held = held + derived;
    let held = if held != 0 {
        format!(", and {held} held to another project")
    } else {
        String::new()
    };
    format!("fleet store: scoping to project '{project}' (from cwd; pass --project to override): {base}{held}\n")
}

fn plural(n: usize) -> &'static str {
    if n == 1 {
        ""
    } else {
        "s"
    }
}

fn argument_error(reason: &str) -> Value {
    answer(
        "",
        &format!("fleet store resolve: {reason}. It takes: --act\n"),
        2,
    )
}

fn answer(stdout: &str, stderr: &str, rc: u8) -> Value {
    json!({"stdout": stdout, "stderr": stderr, "rc": rc, "moved": true})
}