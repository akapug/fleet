//! Duty 1's own handlers, served through the same seam as every duty crate's (fleetd_infra::duty), and the
//! registration every duty goes through: each op a duty claims must be a handler row of its own number in the route
//! table, each verb a CLI ledger row of its own number, no op or verb has two duties, and every op that writes by
//! request has its duty's classifier. A plugged duty touches no router code; the composition is `crate::duties`.

use crate::heap::HeapCensus;
use crate::meter::Meter;
use crate::routes::{Kind, Table};
use crate::words::{self, Verbs};
use fleetd_infra::duty::{Call, CliAnswer, Duty, Refusal, Writes, WORDS_OP};
use fleetd_infra::heap::{read_process_memory, PROC_SELF_STATUS};
use fleetd_store::settings::{products::Product, shipmode};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

/// The handlers the front answers itself.
pub const FRONT_OPS: [&str; 2] = ["ops.stats", "session.whoami"];
const FRONT_VERBS: [&str; 27] = [
    "capabilities", "capsule", "claude-changes", "cmd", "costprobe", "fixedtext", "fleet", "harness", "index", "launch", "loop",
    "models", "now", "proc", "projects", "search", "shared-ff", "ship", "throughput", "transcript", "tuning", "undo", "utilization", "who",
    "slice-limits", "w0 validate", "w0 dry-round",
];

/// `cli.run` words no CLI ledger row holds, as gen3's verb table answers them (fleetd/seats/ops.py `table`'s `run`,
/// its last two answers): the bare call is the usage, any other word is not served here; both exit 2 and write nothing.
/// Gen3 reached it on every front: the Python front's `cli.run`, and the Rust front's bridge to fleetd/cliverb.py.
/// At the ledger pin b0f0e5a8: fleetd/seats/ops.py:1344 (no words) and :1371 (`%r` of the first word), rc 2 from
/// fleetd/seats/verbs.py:106 `refused`.
fn unrouted_words(words: &[String]) -> CliAnswer {
    match words.first() {
        None => CliAnswer::refuse(2, "usage: fleet <verb> [args]".into()),
        Some(word) => CliAnswer::refuse(
            2,
            format!(
                "fleet: {} is not served here",
                crate::settings::py_str(word)
            ),
        ),
    }
}

/// Duty 1's answer to `cli.run` words no CLI ledger row holds: in every registry, never one of the duties a front
/// composes (it claims no op or verb, runs nothing of its own, and writes nothing).
struct UnheldWords;

impl Duty for UnheldWords {
    fn number(&self) -> u8 {
        1
    }

    fn ops(&self) -> &[&'static str] {
        &[]
    }

    fn call(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        Ok(unrouted_words(&call.words()).to_value())
    }

    fn writes(&self, _op: &str) -> Option<Writes> {
        Some(never_writes)
    }
}

fn never_writes(_request: &Map<String, Value>) -> bool {
    false
}

/// `shared-ff` writes only with --apply; `utilization run` writes (its ring row and overflow state) unless
/// --dry-run; `ship` writes only as `ship mode set` (fleetd_store::settings::shipmode::writes); `launch` as a start does
/// (fleetd_seats::start_writes); `now` as `now capture` (crate::now::writes); `models` as a lifecycle, proposal or tree
/// write (fleetd_store::settings::models::writes); `throughput` as `throughput expect`; `projects` as `add`, `state` or
/// `repoint` with --apply; `who`, `fleet`, `tuning`, `costprobe`, `transcript`, `search`, `fixedtext`, `loop` and
/// `claude-changes` never write.
fn front_words_write(request: &Map<String, Value>) -> bool {
    let words: Vec<&str> = request
        .get("words")
        .and_then(Value::as_array)
        .map(|w| w.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    match words.first() {
        Some(&"slice-limits" | &"w0") => false,
        Some(&"utilization") => words.get(1) == Some(&"run") && !words.contains(&"--dry-run"),
        Some(&"ship") => shipmode::writes(&words.iter().map(|w| w.to_string()).collect::<Vec<_>>()),
        Some(&"launch") => fleetd_seats::start_writes(&words[1..]),
        Some(&"now") => crate::now::writes(&words),
        Some(&"models") => fleetd_store::settings::models::writes(&words[1..]),
        Some(&"throughput") => fleetd_hooks::throughput::writes(&words[1..]),
        // `projects add|state|repoint` write only with --apply (fleetd_store::registry_write); every other word reads.
        Some(&"projects") => words.contains(&"--apply"),
        Some(&"harness") => crate::harness::writes(&words[1..]),
        Some(&"undo") => crate::undo::writes(&words[1..]),
        Some(&"who" | &"fleet" | &"tuning" | &"costprobe" | &"transcript" | &"search" | &"capabilities" | &"fixedtext" | &"loop" | &"claude-changes" | &"capsule" | &"cmd" | &"proc") => false,
        _ => words.contains(&"--apply"),
    }
}

pub struct FrontDuty {
    pub meter: Arc<Meter>,
    pub heap: Arc<HeapCensus>,
    global: PathBuf,
    state_root: PathBuf,
    /// The chat store's directory: `fleet fixedtext` and `fleet loop` read its roster.
    chat_dir: PathBuf,
    /// The release the front runs from: `fleet claude-changes` reads its writer modules, routes and shim.
    release_root: Option<PathBuf>,
    /// The transcript folds `fleet loop` holds across calls (gen3 `Folds`, `loop.cache_max` at once).
    loops: Arc<crate::contextloop::LoopMount>,
    sharedff: Arc<crate::sharedff::SharedFfPass>,
    proxy_ticker: Option<crate::proxyusage::ProxyUsageTicker>,
    trim_ticker: Option<crate::heap::TrimTicker>,
    /// The fleet settings product `fleet ship mode` reads and writes, composed on its first call (the shipped catalog).
    fleet_settings: OnceLock<Option<Product>>,
    /// Duty 2's seat domain for the verbs whose ledger rows name duty 1 but whose body is the seats': `fleet who` (the
    /// census and register) and `fleet launch` (the in-place start). Built by the composition's own builder
    /// (crate::seats_duty), so a start here has the seams duty 2's has (proxy config, default grants, the fact settings).
    seats: Arc<fleetd_seats::SeatsDuty>,
}

impl FrontDuty {
    pub(crate) fn new(
        meter: Arc<Meter>,
        heap: Arc<HeapCensus>,
        global: &Path,
        state_root: &Path,
        release_root: Option<PathBuf>,
        chat_dir: &Path,
    ) -> FrontDuty {
        let sharedff = Arc::new(crate::sharedff::SharedFfPass::new(global.to_path_buf(), release_root.clone()));
        let proxy_meter = Arc::new(crate::proxyusage::ProxyUsageMeter::new(
            global.to_path_buf(),
            state_root.to_path_buf(),
        ));
        let proxy_ticker = Some(crate::proxyusage::ProxyUsageTicker::start(
            proxy_meter,
            global.to_path_buf(),
        ));
        let loops = Arc::new(crate::contextloop::LoopMount::new());
        register_loops(&heap, &loops);
        FrontDuty {
            meter,
            heap,
            global: global.to_path_buf(),
            state_root: state_root.to_path_buf(),
            chat_dir: chat_dir.to_path_buf(),
            loops,
            release_root,
            sharedff,
            proxy_ticker,
            trim_ticker: Some(crate::heap::TrimTicker::start(global.to_path_buf())),
            fleet_settings: OnceLock::new(),
            seats: Arc::new(crate::seats_duty(global, state_root, chat_dir)),
        }
    }

    /// `fleet ship mode [set]` (fleetd_store::settings::shipmode, gen3 fleetd/seats/ops.py `ship`) over the fleet settings
    /// product and the composition's two registry sources (fleetd_store::registry_bindings::registry_paths).
    fn ship(&self, args: &[String], caller: Option<&Value>) -> CliAnswer {
        let product = self.fleet_settings.get_or_init(|| fleetd_store::SettingsDuty::new(&self.global).fold().get("fleet").cloned());
        let Some(product) = product.as_ref() else {
            return CliAnswer::refuse(1, "fleet ship mode: no settings products are composed with this fleetd; nothing read".into());
        };
        let (projection, authored) = fleetd_store::registry_bindings::registry_paths(&self.state_root, &self.global);
        shipmode::serve_caller(args, product, &projection, &authored, caller)
    }

    /// `fleet models` (fleetd_store::settings::models, gen3 fleetd/seats/ops.py `models`) over the same fleet settings product
    /// `fleet ship mode` writes, each write admitted per key as the caller's authority.
    fn models(&self, args: &[String], caller: Option<&Value>) -> CliAnswer {
        let product = self.fleet_settings.get_or_init(|| fleetd_store::SettingsDuty::new(&self.global).fold().get("fleet").cloned());
        let Some(product) = product.as_ref() else {
            return CliAnswer::refuse(1, "fleet models: no settings products are composed with this fleetd; nothing read".into());
        };
        fleetd_store::settings::models::serve_caller(args, product, caller)
    }

    /// `fleet utilization` (crate::utilization), its routing page posted from `fab-alarm` through duty 9's writer over the
    /// front's chat store, signed when the front has a machine key (gen3 ops.py's poster).
    fn utilization(&self, args: &[String]) -> fleetd_infra::duty::CliAnswer {
        let (global, root) = (self.global.clone(), self.state_root.clone());
        let poster = move |text: &str, room: &str| -> bool {
            let Ok(settings) = crate::settings::Settings::load(&global) else { return false };
            let store = fleetd_chat::ChatStore::new(root.join(&settings.chat_dir), &root).with_settings_root(&global);
            let seed = fleetd_chat::agreement::load_machine_seed(&store).ok().flatten();
            fleetd_chat::post::machine_row(&store, room, crate::utilization::SENDER, text, seed.as_ref(), None)
                .is_ok_and(|row| row.id.is_some_and(|id| !id.is_empty()))
        };
        crate::utilization::serve(&self.global, args, Some(&poster))
    }

    fn stats(&self) -> Value {
        let mut report = self.meter.report();
        let mem = read_process_memory();
        let arena = fleetd_infra::alloc::arena_stats();
        if let Some(obj) = report.as_object_mut() {
            obj.insert(
                "memory".into(),
                json!({
                    "source": PROC_SELF_STATUS,
                    "vm_hwm_bytes": mem.vm_hwm_bytes,
                    "rss_anon_bytes": mem.rss_anon_bytes,
                    "threads": mem.threads,
                    "arena_bytes": arena.map(|a| a.arena_bytes),
                    "arena_in_use_bytes": arena.map(|a| a.in_use_bytes),
                    "arena_free_bytes": arena.map(|a| a.free_bytes),
                    "mmap_bytes": arena.map(|a| a.mmap_bytes),
                    "trim_count": fleetd_infra::alloc::trim_count(),
                    "trim": self.trim_ticker.as_ref().map_or(Value::Null, |t| t.report()),
                }),
            );
            obj.insert("heap_census".into(), json!(self.heap.snapshot()));
            obj.insert("heap_census_latest".into(), self.heap.latest().unwrap_or(Value::Null));
            obj.insert("orca".into(), fleetd_seats::host::orca::spawn_report());
        }
        report
    }
}

impl Duty for FrontDuty {
    fn number(&self) -> u8 {
        1
    }

    fn ops(&self) -> &[&'static str] {
        &FRONT_OPS
    }

    fn verbs(&self) -> &[&'static str] {
        &FRONT_VERBS
    }

    /// `fleet launch` serves duty 2's in-place start here; ask for the same narrow peer-env read as `fleet seat launch`.
    /// The server performs the existing same-uid kernel read; no peer read still means UNKNOWN, never an empty map.
    fn caller_env(&self, request: &Map<String, Value>) -> &'static [&'static str] {
        let words = fleetd_infra::duty::words(request).unwrap_or_default();
        match words.first().map(String::as_str) {
            Some("launch") => self.seats.caller_env(request),
            Some("capabilities") => &crate::capabilities::CALLER_ENV,
            Some("fixedtext") => &crate::fixedtext::CALLER_ENV,
            Some("harness") => &crate::harness::CALLER_ENV,
            _ => &[],
        }
    }
    fn caller_env_filter(&self, request: &Map<String, Value>) -> fleetd_infra::duty::CallerEnv {
        let words = fleetd_infra::duty::words(request).unwrap_or_default();
        if words.first().map(String::as_str) == Some("launch") { self.seats.caller_env_filter(request) }
        else { fleetd_infra::duty::CallerEnv::exact(self.caller_env(request)) }
    }

    fn call(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        match (call.op, call.caller) {
            ("ops.stats", _) => Ok(self.stats()),
            ("session.whoami", Some(caller)) => whoami(caller, call),
            (WORDS_OP, _) => {
                let words = call.words();
                if words.first().map(String::as_str) == Some("utilization") {
                    return Ok(self.utilization(&words[1..]).to_value());
                }
                if words.first().map(String::as_str) == Some("ship") {
                    return Ok(self.ship(&words[1..], call.caller).to_value());
                }
                if words.first().map(String::as_str) == Some("projects") {
                    let by = call.caller_text("name").unwrap_or("");
                    return crate::projects::answer(&self.state_root, &self.global, &words, call.request.get("cwd").and_then(Value::as_str), by);
                }
                // `fleet who` and `fleet fleet` (gen3 fleetd/seats/verbs.py `census_rows`, `composition`): the census read lives in
                // fleetd-seats; the front serves the verbs (their ledger rows name duty 1) and returns the answer unchanged.
                if words.first().map(String::as_str) == Some("who") {
                    return Ok(self.seats.who(&words[1..]).to_value());
                }
                if words.first().map(String::as_str) == Some("fleet") {
                    return Ok(self.seats.fleet(&words[1..]).to_value());
                }
                // The verbs whose body is another crate's pass or gen3's consolidation text (crate::verbs).
                let rest = words.get(1..).unwrap_or_default();
                match words.first().map(String::as_str) {
                    Some("slice-limits") => return Ok(crate::verbs::slice_limits(rest).to_value()),
                    Some("w0") => return Ok(crate::verbs::w0(rest).to_value()),
                    Some("tuning") => {
                        let (_, fab_home) = fleetd_gates::land::duty::homes(&self.global);
                        return Ok(crate::verbs::tuning(&self.global, &fab_home, rest).to_value());
                    }
                    Some("costprobe") => return Ok(crate::verbs::costprobe(rest).to_value()),
                    Some("models") => return Ok(self.models(rest, call.caller).to_value()),
                    // `fleet throughput` (gen3 fleetd/throughputverbs.py): the launched-job reflex over this front's state root.
                    Some("throughput") => {
                        let now = fleetd_infra::time::UtcTimestamp::now().map_or(0.0, fleetd_infra::time::UtcTimestamp::as_unix_f64);
                        return Ok(fleetd_hooks::throughput::serve(&self.state_root, rest, now).to_value());
                    }
                    // `fleet capabilities` (gen3 fleetd/capabilityverb.py): the probe reads the caller's own PATH and flags.
                    Some("capabilities") => {
                        let env: std::collections::BTreeMap<String, String> = call.request.get("env").and_then(Value::as_object)
                            .map(|m| m.iter().filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned()))).collect()).unwrap_or_default();
                        return Ok(crate::capabilities::serve(rest, &env).to_value());
                    }
                    // `fleet fixedtext` (gen3 fleetd/fixedtext.py): the caller's homes, as the front read them, over the roster.
                    Some("fixedtext") => {
                        let env: Option<std::collections::BTreeMap<String, String>> = call.request.get("env").and_then(Value::as_object)
                            .map(|m| m.iter().filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned()))).collect());
                        return Ok(crate::fixedtext::serve(&self.chat_dir, &self.state_root, env.as_ref(), rest).to_value());
                    }
                    // `fleet claude-changes` (gen3 fleetd/claudewrites.py): every change fleet makes in a Claude home here.
                    Some("claude-changes") => {
                        return Ok(crate::claudewrites::serve(&self.global, &self.state_root, self.release_root.as_deref(), rest).to_value());
                    }
                    // `fleet loop` (gen3 fleetd/contextloop.py): one seat's context loop from its own transcript.
                    Some("loop") => {
                        let estate = crate::contextloop::LoopEstate {
                            fleet_global: self.global.clone(),
                            state_root: self.state_root.clone(),
                            chat_dir: Some(self.chat_dir.clone()),
                            folds: Arc::clone(&self.loops),
                        };
                        return Ok(crate::contextloop::answer(&estate, rest).to_value());
                    }
                    // `fleet index cap` (gen3 fleetd/indexcap.py): the MEMORY.md budget actuator.
                    Some("index") => return Ok(crate::indexcap::answer(&self.global, rest).to_value()),
                    // `fleet capsule` (gen3 fleetd/sessions/verbs.py `capsule_verb`): a session's era on HEAD.
                    Some("capsule") => return Ok(crate::capsule::serve(&self.global, &self.state_root, rest).to_value()),
                    // `fleet cmd` (gen3 fleetd/sessions/verbs.py `cmd_verb`): the pasteable resume line.
                    Some("cmd") => return Ok(crate::cmd::serve(&self.global, &self.state_root, rest).to_value()),
                    // `fleet proc env` (gen3 fleetd/seats/verbs.py `proc_env`): allowlisted environment values of a pid.
                    Some("proc") => return Ok(crate::proc::serve(&self.global, &self.state_root, rest).to_value()),
                    // `fleet harness` (gen3 fleetd/harness.py): the metaharness probe and the pane/worktree custody reads.
                    Some("harness") => {
                        let env = call.request.get("env").and_then(Value::as_object);
                        let stdin = call.request.get("stdin").and_then(Value::as_str);
                        let session = call.request.get("session").and_then(Value::as_str);
                        return Ok(crate::harness::serve(
                            &self.global,
                            &self.state_root,
                            call.caller,
                            session,
                            stdin,
                            env,
                            rest,
                        )
                        .to_value());
                    }
                    // `fleet undo` (gen3 fleetd/actuator_verbs.py): the owner's undo door over three receipt books.
                    Some("undo") => {
                        return Ok(crate::undo::serve(&self.global, &self.state_root, call.caller, rest).to_value())
                    }
                    Some("transcript") => return Ok(crate::verbs::transcript(rest).to_value()),
                    Some("search") => return Ok(crate::verbs::search(rest).to_value()),
                    // `fleet launch` (gen3 verbs.py `launch_spec`): the seats' start, refusing under its own name.
                    Some("launch") => return self.seats.launch(call, &words),
                    Some("now") => {
                        let caller = call.caller_text("name");
                        return Ok(crate::now::answer(&self.global, &self.state_root, call.request, caller, rest).to_value());
                    }
                    _ => {}
                }
                if words.first().map(String::as_str) != Some("shared-ff") {
                    return Err(Refusal::new("unsupported_operation"));
                }
                // The restore grant names a seat by name: the seat the caller's key proves (Call::seat).
                Ok(self.sharedff.answer(&words[1..], call.seat()).to_value())
            }
            _ => Err(Refusal::new("unsupported_operation")),
        }
    }

    /// `ops.stats` and `session.whoami` never write; `cli.run` (`shared-ff`) writes only with `--apply`.
    fn writes(&self, op: &str) -> Option<Writes> {
        (op == WORDS_OP).then_some(front_words_write as Writes)
    }

    fn stop(&self) {
        if let Some(ticker) = &self.proxy_ticker {
            ticker.stop();
        }
        if let Some(ticker) = &self.trim_ticker {
            ticker.stop();
        }
    }
}

/// `fleet loop`'s resident folds in the heap census (Weak, so the census holds no fold alive): the readers running behind
/// an answer, each held fold's message ids (`loop.cache_max` folds of at most IDS_KEEP each) and hook texts (TEXT_KEEP
/// each), and the exact-floor index a call builds and drops before it answers (never resident: 0 between calls).
/// One census row of `fleet loop`'s folds: (owner, source field, bound, which count of [`LoopMount::census_counts`]).
type LoopField = (&'static str, &'static str, &'static str, fn((usize, usize, usize, usize)) -> usize);

fn register_loops(heap: &HeapCensus, loops: &Arc<crate::contextloop::LoopMount>) {
    use fleetd_infra::heap::Reading;
    let fields: [LoopField; 6] = [
        ("loop.runners", "contextloop.rs:LoopMount::runners", "one per transcript a read is folding", |c| c.0),
        ("loop.fold.ids", "contextloop.rs:Fold::ids", "IDS_KEEP per held fold, loop.cache_max folds", |c| c.1),
        ("loop.fold.id_at", "contextloop.rs:Fold::id_at", "IDS_KEEP per held fold, loop.cache_max folds", |c| c.2),
        ("loop.fold.ups", "contextloop.rs:Fold::ups", "TEXT_KEEP per held fold, loop.cache_max folds", |c| c.3),
        ("loop.exact.counts", "contextloop.rs:Exact::counts", "per call, dropped before its answer", |_| 0),
        ("loop.exact.counted", "contextloop.rs:Exact::counted", "per call, dropped before its answer", |_| 0),
    ];
    for (owner, field, kind, pick) in fields {
        let weak = Arc::downgrade(loops);
        heap.register(move || {
            let mut reading = Reading::new(owner, field, kind);
            reading.entries = weak.upgrade().map_or(0, |l| pick(l.census_counts()));
            reading
        });
    }
}

/// `session.whoami`: the proved caller, echoed (gen3 fleetd/sessionops.py): identity, never tenancy. Each optional
/// member only when attested; `env_seat` is the caller's own claim, echoed. A claim that is not a string (null reads as
/// absent) is unreadable.
fn whoami(caller: &Value, call: &Call<'_>) -> Result<Value, Refusal> {
    let mut data = json!({"principal_id": caller["principal_id"]});
    for (out, from) in [
        ("name", "name"),
        ("seat", "seat_id"),
        ("session_id", "session_id"),
        ("harness", "harness"),
    ] {
        if let Some(v) = caller.get(from).filter(|v| v.is_string()) {
            data[out] = v.clone();
        }
    }
    match call.request.get("env_seat") {
        None | Some(Value::Null) => {}
        Some(Value::String(seat)) => data["env_seat"] = Value::from(seat.as_str()),
        Some(_) => {
            return Err(Refusal::with(
                "invalid_request",
                "session.whoami env_seat must be a string",
            ));
        }
    }
    Ok(data)
}

/// A duty as the router holds it for one op or verb: the duty, and its classifier when the op writes by request.
#[derive(Clone)]
pub struct Served {
    pub duty: Arc<dyn Duty>,
    pub writes: Option<Writes>,
}

impl Served {
    /// Whether this request writes, for a route the table marks `writes_by_request`. Registration gave every such op a
    /// classifier, so a missing one never reads as a read.
    pub fn writes(&self, request: &Map<String, Value>) -> bool {
        self.writes.is_none_or(|classify| classify(request))
    }
}

/// What the duties answer: each op, each `cli.run` verb, duty 1's own answer to words no row holds, and the duties
/// themselves (to stop them).
pub struct Registry {
    pub ops: HashMap<String, Served>,
    pub verbs: HashMap<String, Served>,
    pub front: Served,
    pub ledger: Verbs,
    pub duties: Vec<Arc<dyn Duty>>,
}

/// A `cli.run` call the words router cannot hand to a duty: the reason, its detail, and the duty the verb's row names.
pub struct Unrouted {
    pub refusal: Refusal,
    pub duty: Option<u8>,
}

/// Gen3's Go client (`go/client/cmd/fleet/route.go:206-207`) sends single-word `landmeter` and `landlease`
/// over `cli.run`, while the CLI ledger holds `land meter` and `land lease` under duty 4. Normalize those two
/// spellings for routing so both the patched kept client and unpatched gen3 clients reach `LandDuty`.
fn canonical_cli_words(words: &[String]) -> std::borrow::Cow<'_, [String]> {
    let sub = match words.first().map(String::as_str) {
        Some("landlease") => "lease",
        Some("landmeter") => "meter",
        _ => return std::borrow::Cow::Borrowed(words),
    };
    let mut out = Vec::with_capacity(words.len() + 1);
    out.push("land".to_owned());
    out.push(sub.to_owned());
    out.extend_from_slice(&words[1..]);
    std::borrow::Cow::Owned(out)
}

impl Registry {
    /// The one words router: the duty the longest CLI ledger verb the words begin with names answers them, if it is
    /// plugged and claims a verb they begin with, else `not_implemented` naming that duty; nothing ran. Words no row
    /// holds, and no words, are duty 1's own: the front answers them as gen3's verb table does (`unrouted_words`).
    pub fn route_words(&self, request: &Map<String, Value>) -> Result<&Served, Unrouted> {
        // gen3 fleetd/seats/ops.py `cli_run`, its two checks in order and their details (run at gen3, fab
        // job_36ac3dbd7b454d677e07efce): words a list of strings (empty is the usage, below); cwd, session and stdin
        // absent, null or strings.
        let invalid = |detail: &str| Unrouted {
            refusal: Refusal::with("invalid_request", detail),
            duty: None,
        };
        let words = match request.get("words") {
            Some(Value::Array(words)) => words
                .iter()
                .map(|w| w.as_str().map(str::to_owned))
                .collect::<Option<Vec<String>>>(),
            _ => None,
        }
        .ok_or_else(|| invalid("cli.run needs its words"))?;
        if ["cwd", "session", "stdin"]
            .iter()
            .any(|k| !request.get(*k).is_none_or(|v| v.is_null() || v.is_string()))
        {
            return Err(invalid("cwd, session and stdin are strings"));
        }
        let routed = canonical_cli_words(&words);
        let Some((verb, owner)) = self.ledger.owner(&routed) else {
            return Ok(&self.front);
        };
        let served = self
            .verbs
            .iter()
            .filter(|(claimed, served)| {
                served.duty.number() == owner && words::begins(&routed, claimed)
            })
            .max_by_key(|(claimed, _)| claimed.len())
            .map(|(_, served)| served);
        served.ok_or_else(|| Unrouted {
            refusal: unbuilt(&verb, owner),
            duty: Some(owner),
        })
    }

    /// Tell every duty the front serves (`Duty::serving`).
    pub fn serving(&self) {
        for duty in &self.duties {
            duty.serving();
        }
    }

    pub(crate) fn closing(&self, deadline: std::time::Instant) {
        for duty in &self.duties {
            duty.closing(deadline);
        }
    }

    /// Stop every duty that runs something of its own.
    pub fn stop(&self) {
        for duty in &self.duties {
            duty.stop();
        }
    }
}

/// The router's answer to a verb whose ledger row names a duty that does not serve it: `not_implemented`, naming the
/// verb, its duty and that duty's name, and why when the duty says (duty 14's [`fleetd_actuators::UNSERVED`]); nothing ran.
/// A duty that claims a noun but builds only some of its words (duty 1's `projects`) answers the rest with these same words.
pub(crate) fn unbuilt(verb: &str, owner: u8) -> Refusal {
    let why = (owner == 14)
        .then(|| fleetd_actuators::UNSERVED.iter().find(|(v, _)| *v == verb))
        .flatten()
        .map(|(_, why)| format!("; not served yet: {why}"))
        .unwrap_or_default();
    Refusal::with(
        "not_implemented",
        format!(
            "fleet {verb} is not served by a built duty: its ledger row gives duty {owner} ({}){why}; nothing ran",
            crate::duty_name(owner).unwrap_or("no duty PLAN.md names")
        ),
    )
}

/// Register the duties against the route table and the CLI ledger. Refused (the front does not start): an op the table
/// does not give the duty, a verb the ledger does not give it, an op or verb two duties claim, and an op that writes by
/// request (or verbs, which ride `cli.run`) with no classifier.
pub fn register(table: &Table, duties: Vec<Arc<dyn Duty>>) -> Result<Registry, String> {
    let ledger = Verbs::ledger();
    let mut ops: HashMap<String, Served> = HashMap::new();
    let mut verbs: HashMap<String, Served> = HashMap::new();
    for duty in &duties {
        let n = duty.number();
        for op in duty.ops() {
            let route = table.get(op).ok_or_else(|| {
                format!("duty {n} claims {op}, which the route table does not hold")
            })?;
            if route.duty != n || route.kind != Kind::Handler || *op == WORDS_OP {
                return Err(format!(
                    "duty {n} claims {op}, a {:?} row of duty {} ({})",
                    route.kind, route.duty, route.duty_name
                ));
            }
            let writes = duty.writes(op);
            if route.writes_by_request && writes.is_none() {
                return Err(format!(
                    "duty {n} answers {op}, which writes by request, and gives no classifier (Duty::writes): a retried write would skip the attempts memo"
                ));
            }
            let served = Served {
                duty: Arc::clone(duty),
                writes,
            };
            if ops.insert(op.to_string(), served).is_some() {
                return Err(format!("two duties claim {op}"));
            }
        }
        if duty.verbs().is_empty() {
            continue;
        }
        let writes = duty.writes(WORDS_OP).ok_or_else(|| {
            format!(
                "duty {n} answers cli.run verbs, which write by request, and gives no classifier (Duty::writes): a retried write would skip the attempts memo"
            )
        })?;
        for verb in duty.verbs() {
            match ledger.get(verb) {
                Some(owner) if owner == n => {}
                Some(owner) => {
                    return Err(format!(
                        "duty {n} claims the verb fleet {verb}, whose ledger row gives duty {owner}"
                    ))
                }
                None => {
                    return Err(format!(
                        "duty {n} claims the verb fleet {verb}, which no CLI ledger row holds"
                    ))
                }
            }
            let served = Served {
                duty: Arc::clone(duty),
                writes: Some(writes),
            };
            if verbs.insert(verb.to_string(), served).is_some() {
                return Err(format!("two duties claim the verb fleet {verb}"));
            }
        }
    }
    Ok(Registry {
        ops,
        verbs,
        front: Served {
            duty: Arc::new(UnheldWords),
            writes: Some(never_writes),
        },
        ledger,
        duties,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use fleetd_infra::duty::Roster;
    use serde_json::Map;
    use std::time::Instant;

    struct Nobody;

    impl Roster for Nobody {
        fn known(&self, _name: &str) -> Option<bool> {
            None
        }
    }

    /// A running /bin/cat whose entire environment is `env`, for a test that reads it as a peer through caller::env_of, handed
    /// over only once it has echoed a line. spawn returns when the child's exec releases the old memory, before the kernel
    /// has laid out the new one's environment: read then, /proc/<pid>/environ is empty, and env_of answers None by design
    /// (gen3 reads an exec's empty window as unread). The lands of 12-10 01:28Z and 01:46Z went red on exactly that read
    /// ("synthetic same-uid peer read"); a cat that has echoed is running its own code, so its exec is done.
    fn synthetic_peer(env: &Map<String, Value>) -> std::process::Child {
        use std::io::{BufRead, Write};
        let mut command = std::process::Command::new("/bin/cat");
        command.env_clear().stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped());
        for (key, value) in env {
            command.env(key, value.as_str().unwrap());
        }
        let mut child = command.spawn().unwrap();
        child.stdin.as_mut().unwrap().write_all(b"ready\n").unwrap();
        let mut echoed = String::new();
        std::io::BufReader::new(child.stdout.as_mut().unwrap()).read_line(&mut echoed).unwrap();
        assert_eq!(echoed, "ready\n", "the synthetic peer never echoed");
        child
    }

    /// The tooth for synthetic_peer: every peer it hands over reads as the environment it was given, never as caller::env_of's
    /// None for an unread exec. 8 threads hand over 64 peers each and read each one at once, as the forwarding test does.
    #[test]
    fn a_synthetic_peer_reads_as_its_env_the_moment_it_is_handed_over() {
        let env = json!({"SYNTHETIC_PEER": "set"}).as_object().unwrap().clone();
        let uid = fleetd_infra::peer::effective_uid();
        let unread: usize = std::thread::scope(|scope| {
            let workers: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        let mut unread = 0;
                        for _ in 0..64 {
                            let mut child = synthetic_peer(&env);
                            if crate::caller::env_of(child.id() as i32, uid, |name| name == "SYNTHETIC_PEER").as_ref() != Some(&env) {
                                unread += 1;
                            }
                            drop(child.stdin.take());
                            child.wait().unwrap();
                        }
                        unread
                    })
                })
                .collect();
            workers.into_iter().map(|w| w.join().unwrap()).sum()
        });
        assert_eq!(unread, 0, "{unread} of 512 synthetic peers read as unread (an exec still in flight)");
    }

    /// Every CLI ledger verb duty 14 owns is claimed by a composed duty-14 duty or named in fleetd_actuators::UNSERVED with
    /// why, never both and never neither: a word the ledger routes to duty 14 that nothing claims and nothing lists is the
    /// dark word this census exists for (`fleet reflex` and `fleet superfan` answered not_implemented on 12-09 with no
    /// reason anywhere). A listed word's refusal says its why.
    #[test]
    fn every_duty14_ledger_verb_is_claimed_or_named_unserved() {
        use std::collections::{BTreeMap, BTreeSet};
        use std::os::unix::fs::DirBuilderExt;
        let base = std::env::temp_dir().join(format!("gen5-d14-census-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (global, state_root) = (base.join("_global"), base.join("state-root"));
        let chat_dir = state_root.join("chat");
        for dir in [&global, &state_root, &chat_dir] {
            std::fs::DirBuilder::new().mode(0o700).recursive(true).create(dir).unwrap();
        }
        let duties = crate::duties_at(&global, &state_root, &chat_dir).expect("the composition");
        let claimed: BTreeSet<&str> =
            duties.iter().filter(|d| d.number() == 14).flat_map(|d| d.verbs().iter().copied()).collect();
        let unserved: BTreeMap<&str, &str> = fleetd_actuators::UNSERVED.into_iter().collect();
        let ledger = Verbs::ledger();
        let owned = ledger.of(14);
        assert!(!owned.is_empty(), "the ledger names no duty-14 verb");
        let mut wrong = Vec::new();
        for verb in &owned {
            match (claimed.contains(verb), unserved.get(verb)) {
                (true, Some(_)) => wrong.push(format!("fleet {verb} is claimed and still listed UNSERVED")),
                (false, None) => wrong.push(format!("fleet {verb} is duty 14's in the ledger, claimed by nothing and not listed UNSERVED")),
                (false, Some(why)) => {
                    let said = unbuilt(verb, 14).detail.unwrap_or_default();
                    assert!(said.contains(why), "fleet {verb}'s refusal does not say why: {said}");
                }
                (true, None) => {}
            }
        }
        for verb in unserved.keys() {
            if !owned.contains(verb) {
                wrong.push(format!("UNSERVED lists fleet {verb}, which no duty-14 ledger row holds"));
            }
        }
        for duty in &duties {
            duty.stop();
        }
        let _ = std::fs::remove_dir_all(&base);
        assert!(wrong.is_empty(), "duty 14's claims and the ledger disagree:\n{}", wrong.join("\n"));
        assert!(claimed.contains("superfan"), "fleet superfan is not claimed: {claimed:?}");
    }

    /// The kernel-peer bridge (server.rs) reads only names the routed duty requests. Exercise that selection before
    /// injecting synthetic peer values, then apply the returned exec spec to an inert CLI, never a real harness.
    #[test]
    fn launch_plugin_forwarding_reaches_both_exec_routes_but_not_pane_starts() {
        use std::os::unix::fs::PermissionsExt;
        use std::time::Duration;
        let root = std::env::temp_dir().join(format!("gen5-launch-plugin-forwarding-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let global = root.join("_global");
        let state = root.join("state");
        let work = root.join("work");
        let config = root.join("config");
        let carry = root.join("carry");
        for path in [&global, &state.join("seats"), &work, &config, &carry.join(".claude-plugin"), &global.join(".state/powercompact")] {
            std::fs::create_dir_all(path).unwrap();
        }
        std::fs::write(carry.join(".claude-plugin/plugin.json"), "{}").unwrap();
        let adopted_only = "/synthetic/adopted";
        let adopted_with_carry = format!("{adopted_only}:{}", carry.display());
        let family_only = "/synthetic/family-overlay";
        std::fs::write(global.join("settings.json"), json!({"ram.work_tmp": "", "carry.plugin_dir": carry,
            "seat.env": [format!("@family-overlay:CLAUDE_CODE_PLUGIN_DIRS={family_only}")]}).to_string()).unwrap();
        std::fs::write(global.join(".state/powercompact/optin-seats.json"),
            r#"{"plugins":true,"adopted-only":true,"adopted-carry":true,"family-overlay":true}"#).unwrap();
        std::fs::write(config.join(".claude.json"), json!({"projects": {work.to_string_lossy().to_string(): {"hasTrustDialogAccepted": true}}}).to_string()).unwrap();
        let cli = root.join("inert-cli");
        std::fs::write(&cli, "#!/bin/sh\nprintf '%s' \"${CLAUDE_CODE_PLUGIN_DIRS-}\"\n").unwrap();
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o700)).unwrap();
        let register = fleetd_seats::record::Register::new(state.join("seats"), global.join("seats"))
            .with_global_dir(global.clone());
        for (seat, adopted) in [("plugins", None), ("plain", None), ("adopted-only", Some(adopted_only)),
            ("adopted-carry", Some(adopted_with_carry.as_str())), ("family-overlay", Some(adopted_with_carry.as_str()))] {
            let mut record = json!({
                "v": 2, "seat": seat, "harness": "claude-native", "family": "claude",
                "config_home": config, "worktree": work, "claude_exe": cli,
            }).as_object().unwrap().clone();
            if let Some(dirs) = adopted {
                record.insert("launch_env".into(), json!({"CLAUDE_CODE_PLUGIN_DIRS": dirs}));
            }
            fleetd_seats::record::put_map(&register, seat, &mut record).unwrap();
        }
        let seats = Arc::new(fleetd_seats::SeatsDuty::new(&global, &state, None).with_runtime(
            root.join("inert-proc"), Arc::new(|_| fleetd_seats::census::Census::default()), Arc::new(|| Ok(Vec::new())),
        ));
        let front = FrontDuty {
            meter: Arc::new(Meter::default()), heap: Arc::new(HeapCensus::new()), global, state_root: state, chat_dir: root.join("chat"), loops: Arc::default(), release_root: None,
            sharedff: Arc::new(crate::sharedff::SharedFfPass::new(root.join("_global"), None)),
            proxy_ticker: None, trim_ticker: None, fleet_settings: OnceLock::new(), seats,
        };
        let caller = json!({"name": "plugins", "capabilities": ["seats.manage"]});
        let peer = json!({
            "CLAUDE_CODE_PLUGIN_DIRS": format!("{}:/synthetic/orca/view", carry.display()),
            "FAB_WORK_ROOT": "/synthetic/caller-root", "NPM_CONFIG_CACHE": "/synthetic/npm-cache",
            "PNPM_CONFIG_STORE_DIR": "/synthetic/pnpm-store", "FAB_SECRET_TOKEN": "synthetic-never-forward",
            "UNRELATED_SYNTHETIC": "must-not-be-forwarded",
        }).as_object().unwrap().clone();
        // Exercise the same sole kernel reader server.rs calls, against a child whose entire env is synthetic.
        let request = json!({"words": ["launch", "--seat", "plugins", "--no-install"]}).as_object().unwrap().clone();
        let admission = front.caller_env_filter(&request);
        let mut child = synthetic_peer(&peer);
        let uid = fleetd_infra::peer::effective_uid();
        let observed = crate::caller::env_of(child.id() as i32, uid, |name| admission.admits(name));
        let wrong_uid = crate::caller::env_of(child.id() as i32, uid ^ 1, |name| admission.admits(name));
        drop(child.stdin.take());
        assert!(child.wait().unwrap().success());
        let observed = observed.expect("synthetic same-uid peer read");
        for key in ["CLAUDE_CODE_PLUGIN_DIRS", "FAB_WORK_ROOT", "NPM_CONFIG_CACHE", "PNPM_CONFIG_STORE_DIR"] {
            assert_eq!(observed.get(key), peer.get(key), "kernel admission lost {key}");
        }
        assert!(!observed.contains_key("FAB_SECRET_TOKEN") && !observed.contains_key("UNRELATED_SYNTHETIC"));
        assert!(wrong_uid.is_none(), "another uid must stay UNKNOWN");
        // Same policy as server.rs: an unavailable peer read inserts no map; an available read is filtered through
        // the actual routed duty's requested names. No test supplies env independently of caller_env selection.
        let ask = |duty: &dyn Duty, words: &[&str], peer: Option<&Map<String, Value>>| {
            let mut request = json!({"words": words, "cwd": work}).as_object().unwrap().clone();
            let names = duty.caller_env_filter(&request);
            if !names.is_empty() {
                if let Some(peer) = peer {
                    request.insert("env".into(), Value::Object(peer.iter().filter(|(name, _)| names.admits(name)).map(|(k, v)| (k.clone(), v.clone())).collect()));
                }
            }
            let answer = duty.call(&Call {
                op: WORDS_OP, request: &request, caller: Some(&caller), roster: &Nobody,
                deadline: Instant::now() + Duration::from_secs(10),
            }).unwrap();
            assert_eq!(answer["rc"], json!(0), "inert start {words:?}: {answer}");
            (answer, request, names)
        };
        let apply_exec = |answer: &Value, initial: &Map<String, Value>| {
            let spec = &answer["exec"];
            let argv = spec["argv"].as_array().expect("exec argv");
            let mut child = std::process::Command::new(argv[0].as_str().unwrap());
            child.args(argv[1..].iter().map(|v| v.as_str().unwrap())).env_clear().current_dir(&work);
            for (name, value) in initial { child.env(name, value.as_str().unwrap()); }
            for name in spec["unset"].as_array().expect("exec unset") { child.env_remove(name.as_str().unwrap()); }
            for (name, value) in spec["env"].as_object().expect("exec env") { child.env(name, value.as_str().unwrap()); }
            let output = child.output().unwrap();
            assert!(output.status.success(), "inert CLI: {output:?}");
            String::from_utf8(output.stdout).unwrap()
        };
        let mut failures = Vec::new();
        for (label, duty, words) in [
            ("fleet launch", &front as &dyn Duty, vec!["launch", "--seat", "plugins", "--no-install"]),
            ("fleet seat launch", front.seats.as_ref() as &dyn Duty, vec!["seat", "launch", "plugins"]),
        ] {
            let (answer, request, names) = ask(duty, &words, Some(&peer));
            // Gen3 _plugin_dirs removes its own folders from the inherited list and appends wanted folders once.
            let expected = format!("/synthetic/orca/view:{}", carry.display());
            let actual = apply_exec(&answer, &peer);
            if actual != expected || !names.admits("CLAUDE_CODE_PLUGIN_DIRS") || names.admits("UNRELATED_SYNTHETIC") {
                failures.push(format!("{label}: requested {names:?}; plugin list {actual:?}, expected {expected:?}"));
            }
            assert!(request.get("env").and_then(|v| v.get("UNRELATED_SYNTHETIC")).is_none(), "unrelated peer input forwarded");
            assert!(request.get("env").and_then(|v| v.get("FAB_SECRET_TOKEN")).is_none(), "unconsumed FAB name forwarded");
            for key in ["FAB_WORK_ROOT", "NPM_CONFIG_CACHE", "PNPM_CONFIG_STORE_DIR"] {
                assert_eq!(request["env"][key], peer[key], "{label}: selected caller input {key}");
            }
            let mut plain_words = words.clone();
            let at = plain_words.iter().position(|w| *w == "plugins").unwrap();
            plain_words[at] = "plain";
            assert!(answer["exec"]["env"]["FLEET_CARRY_DIR"].is_string(),
                "{label}: a carry plugin delivered to a known shell activates carry");
            let (plain, unavailable, _) = ask(duty, &plain_words, None);
            assert!(!unavailable.contains_key("env"), "unreadable/absent peer is UNKNOWN, not known-empty");
            assert_eq!(apply_exec(&plain, &peer), peer["CLAUDE_CODE_PLUGIN_DIRS"].as_str().unwrap(), "F1 no-managed-plugin guard");
            // An unread shell is UNKNOWN for a seat that LOADS a folder too: the exec spec cannot put ours ahead of a list it
            // never saw, so it must not set the name at all (gen3 _start_for:2035 files it as `prepend`, which launch_spec's
            // exec_env never carries). Setting it would replace Orca's agent view with the carry folder alone.
            let (loads_unknown, _, _) = ask(duty, &words, None);
            let orca_only = json!({"CLAUDE_CODE_PLUGIN_DIRS": "/synthetic/orca/view"}).as_object().unwrap().clone();
            let kept = apply_exec(&loads_unknown, &orca_only);
            if kept != "/synthetic/orca/view" {
                failures.push(format!("{label}: an UNKNOWN shell's unmanaged plugins were replaced: {kept:?}"));
            }
            if !loads_unknown["exec"]["env"]["FLEET_CARRY_DIR"].is_null()
                || !loads_unknown["exec"]["unset"].as_array().unwrap().contains(&json!("FLEET_CARRY_DIR")) {
                failures.push(format!("{label}: UNKNOWN exec must shed carry activation when it cannot deliver the plugin"));
            }
            let (plain_known, _, _) = ask(duty, &plain_words, Some(&peer));
            assert_eq!(apply_exec(&plain_known, &peer), "/synthetic/orca/view", "a known list drops only managed folders for a non-opted-in seat");
            let empty_peer = json!({"UNRELATED_SYNTHETIC": "must-not-be-forwarded"}).as_object().unwrap().clone();
            let (empty, available_empty, _) = ask(duty, &plain_words, Some(&empty_peer));
            if !available_empty.get("env").and_then(Value::as_object).is_some_and(Map::is_empty) {
                failures.push(format!("{label}: a successful empty peer read must stay distinct from UNKNOWN"));
            }
            assert_eq!(apply_exec(&empty, &empty_peer), "", "a known-empty shell stays empty");
            for (seat, expected, activate) in [("adopted-only", adopted_only, false),
                ("adopted-carry", adopted_with_carry.as_str(), true), ("family-overlay", family_only, false)] {
                let mut overlay_words = words.clone();
                overlay_words[at] = seat;
                for snapshot in [Some(&peer), None] {
                    let (reply, request, _) = ask(duty, &overlay_words, snapshot);
                    assert_eq!(request.contains_key("env"), snapshot.is_some());
                    assert_eq!(apply_exec(&reply, &orca_only), expected, "{label}: {seat} keeps plugin precedence");
                    let env = &reply["exec"]["env"];
                    let shed = reply["exec"]["unset"].as_array().unwrap().contains(&json!("FLEET_CARRY_DIR"));
                    if env["FLEET_CARRY_DIR"].is_string() != activate || env["FLEET_CARRY_TAIL_PCT"].is_string() != activate || shed == activate {
                        failures.push(format!("{label}: {seat}, caller read={}: delivered plugin list requires carry={activate}", snapshot.is_some()));
                    }
                }
            }
        }
        for (verb, seat) in [("spawn", "adopted-only"), ("resume", "plugins"), ("start", "plugins")] {
            // An explicit resume id avoids inventing a recorded live session; every case is a print, never a pane act.
            let words = ["seat", verb, seat, "--resume", "synthetic-session", "--print"];
            let (answer, request, names) = ask(front.seats.as_ref(), &words, Some(&peer));
            assert!(names.is_empty() && !request.contains_key("env"), "pane caller must stay UNKNOWN: {verb}");
            let line = answer["lines"][0].as_str().unwrap();
            assert!(line.contains(" FLEET_CARRY_DIR="), "{verb}: the pane line delivers the prepend and activates carry");
            let output = std::process::Command::new("/bin/sh").args(["-c", line]).env_clear()
                .env("PATH", "/usr/bin:/bin").env("CLAUDE_CODE_PLUGIN_DIRS", "/synthetic/destination/view").output().unwrap();
            assert!(output.status.success(), "inert pane CLI: {output:?}");
            assert_eq!(String::from_utf8(output.stdout).unwrap(), format!("{}:/synthetic/destination/view", carry.display()), "destination shell, never caller's list: {verb}");
        }
        std::fs::remove_dir_all(&root).unwrap();
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn whoami_answers_identity_not_tenancy() {
        let caller = json!({"principal_id": "p", "project_id": "proj", "session_id": "s", "seat_id": null,
            "team_id": "t", "name": "n", "capabilities": ["x"]});
        let duty = FrontDuty {
            meter: Arc::new(Meter::default()),
            heap: Arc::new(HeapCensus::new()),
            global: PathBuf::new(),
            state_root: PathBuf::new(),
            chat_dir: PathBuf::new(),
            loops: Arc::default(),
            release_root: None,
            sharedff: Arc::new(crate::sharedff::SharedFfPass::new(PathBuf::new(), None)),
            proxy_ticker: None,
            trim_ticker: None,
            fleet_settings: OnceLock::new(),
            seats: Arc::new(fleetd_seats::SeatsDuty::new(&PathBuf::new(), &PathBuf::new(), None)),
        };
        let mut request = Map::new();
        let ask = |request: &Map<String, Value>| {
            duty.call(&Call {
                op: "session.whoami",
                request,
                caller: Some(&caller),
                roster: &Nobody,
                deadline: Instant::now(),
            })
        };
        assert_eq!(
            ask(&request),
            Ok(json!({"principal_id": "p", "name": "n", "session_id": "s"}))
        );
        request.insert("env_seat".into(), json!("claim"));
        assert_eq!(ask(&request).unwrap()["env_seat"], "claim");
        request.insert("env_seat".into(), json!(1));
        assert_eq!(ask(&request).unwrap_err().reason, "invalid_request");
    }

    #[test]
    fn chat_restore_journal_routes_through_front_words_registry() {
        let base = std::env::temp_dir().join(format!(
            "gen5-restore-journal-route-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let chat_dir = base.join("chat");
        std::fs::create_dir_all(&chat_dir).unwrap();
        let chat = Arc::new(fleetd_chat::ChatDuty::new(&chat_dir, &base));
        let registry = register(&Table::ledger(), vec![chat]).expect("ChatDuty registers with chat restore-journal");
        let req = json!({"words": ["chat", "restore-journal", "--positions"]});
        let map = req.as_object().unwrap();
        let served = registry
            .route_words(map)
            .unwrap_or_else(|u| panic!("fleet chat restore-journal must route to ChatDuty: {:?}", u.refusal));
        assert_eq!(served.duty.number(), 9);
        assert!(served.duty.verbs().contains(&"chat restore-journal"));
        let caller = json!({"principal_id": "p-1", "name": "tester"});
        let ans = served
            .duty
            .call(&Call {
                op: WORDS_OP,
                request: map,
                caller: Some(&caller),
                roster: &Nobody,
                deadline: Instant::now() + std::time::Duration::from_secs(5),
            })
            .expect("routed chat restore-journal --positions succeeds");
        assert_eq!(ans["rc"], 0, "{ans}");
        let _ = std::fs::remove_dir_all(&base);
    }
}
