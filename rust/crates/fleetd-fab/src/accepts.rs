//! Every field a job.submit and every key a project config may name, each beside the code that reads it.
//!
//! The submit struct flattens any unknown field into `extra` and the config doc is stored whole, so a name nothing reads was
//! taken without a word: a dry-run land ran as a land, a job that named a data volume ran without it. A name outside
//! these tables is refused; tests/accepts_census.rs holds each row to a reader in the source, and each field the source
//! reads to a row.
use crate::{ErrorCode, FabError};
use serde_json::{Map, Value};

/// One accepted name, and the code that reads it: `code` stands in `file` (under src/) outside its tests and comments.
pub struct Read { pub name: &'static str, pub file: &'static str, pub code: &'static str }
const fn r(name: &'static str, file: &'static str, code: &'static str) -> Read { Read { name, file, code } }

/// job.submit and job.preview: top-level fields, then the keys of `resources` and `placement`.
pub const SUBMIT: &[Read] = &[
    r("project", "server.rs", "&req.project"), r("repo", "server.rs", "&req.repo"),
    r("argv", "server.rs", "req.command.is_empty()"), r("command", "server.rs", "req.command.is_empty()"),
    r("tip", "server.rs", "req.tip"), r("tree", "server.rs", "req.tree"), r("kind", "server.rs", "req.kind"),
    r("workdir", "engine.rs", "req.workdir"), r("env", "engine.rs", "&req.env"),
    r("min_cores", "engine.rs", "req.min_cores"), r("max_cores", "engine.rs", "req.max_cores"),
    r("pin_host", "engine.rs", "req.pin_host"), r("strict", "engine.rs", "req.strict"),
    r("exclude_hosts", "engine.rs", "req.exclude_hosts"), r("land_priority", "engine.rs", "req.land_priority"),
    r("priority", "engine.rs", "&req.priority"), r("scratch_bytes", "engine.rs", "req.scratch_bytes"),
    r("timeout_secs", "engine.rs", "req.timeout_secs"), r("expected_wall_ms", "engine.rs", "job.expected_wall_ms"),
    r("run_now", "engine.rs", "req.run_now"), r("artifacts", "server.rs", "&req.artifacts"),
    r("key", "engine.rs", r#".get("key")"#), r("idempotency_key", "engine.rs", r#".get("idempotency_key")"#),
    r("suite", "server.rs", r#"req.extra.get("suite")"#), r("input", "server.rs", r#"req.extra.get("input")"#),
    r("serves", "server.rs", r#"req.extra.get("serves")"#), r("supersede_key", "engine.rs", r#"extra.get("supersede_key")"#),
    r("attached", "engine.rs", r#"req.extra.get("attached")"#), r("keep_on_loss", "engine.rs", r#"req.extra.get("keep_on_loss")"#),
    r("cores_exact", "engine.rs", r#"req.extra.get("cores_exact")"#), r("threads_max", "server.rs", r#"params.get("threads_max")"#),
    r("cpu_min_millicores", "engine.rs", r#"extra.get("cpu_min_millicores")"#),
    r("compiler_use", "engine.rs", r#"req.extra.get("compiler_use")"#), r("shell_compiler_use", "engine.rs", r#"req.extra.get("shell_compiler_use")"#),
    r("family", "engine.rs", r#"req.extra.get("family")"#), r("land", "engine.rs", r#"req.extra.contains_key("land")"#),
    r("gate", "engine.rs", r#"extra.get("gate")"#), r("is_gate", "engine.rs", r#"extra.get("is_gate")"#), r("job_class", "engine.rs", r#"extra.get("job_class")"#),
    r("executor", "server.rs", r#"req.extra.get("executor")"#), r("requires", "requirements.rs", r#"extra.get("requires")"#),
    r("strict_reason", "engine.rs", r#"extra.get("strict_reason")"#), r("floor_hard", "engine.rs", r#"extra.get("floor_hard")"#),
    r("min_core_speed_milli", "engine.rs", r#"extra.get("min_core_speed_milli")"#),
    r("drain_canary", "server.rs", "req.extra.get(crate::node_drain::CANARY_KEY)"), r("booking", "engine.rs", "req.extra.get(BOOKING_KEY)"),
    r("lane_head", "server.rs", "req.extra.get(crate::engine::overtaken::LANE_HEAD_KEY)"),
    r("isolated_home", "server.rs", r#"req.extra.get("isolated_home")"#), r("isolated_network", "server.rs", r#"params.get("isolated_network")"#),
    r("docker", "server.rs", r#"params.get("docker")"#), r("hub_ports", "server.rs", r#"params.get("hub_ports")"#),
    r("unsandboxed", "server.rs", r#"params.get("unsandboxed")"#), r("user_manager", "server.rs", r#"params.get("user_manager")"#),
    r("memory_bytes", "engine.rs", r#"extract_u64_extra(&req.extra, "memory_bytes""#), r("memory_explicit", "engine.rs", r#"req.extra.get("memory_explicit")"#),
    r("memory_need_bytes", "engine.rs", r#"req.extra.get("memory_need_bytes")"#), r("scratch_explicit", "engine.rs", r#"req.extra.get("scratch_explicit")"#),
    r("isolated_memory_bytes", "engine.rs", r#"extract_u64_extra(extra, "isolated_memory_bytes""#), r("hot_in_ram", "engine.rs", r#"extra.get("hot_in_ram")"#),
    r("mountinfo_path", "engine.rs", r#"extra.get("mountinfo_path")"#), r("tmp_tmpfs_mb", "engine.rs", r#"extra.get("tmp_tmpfs_mb")"#),
    r("wall_ms", "server.rs", r#"params.get("wall_ms")"#), r("wait", "server.rs", r#"params.get("wait")"#), r("quiet", "server.rs", r#"params.get("quiet")"#),
    r("preview", "server.rs", r#"params.get("preview")"#),
    r("resources", "server.rs", r#"params.get("resources")"#), r("placement", "server.rs", r#"params.get("placement")"#),
    // Read by the refusal that answers it, in words of its own.
    r("state", "server.rs", r#"params.get("state")"#), r("secrets", "server.rs", r#"params.get("secrets")"#), r("source", "server.rs", r#"req.extra.get("source")"#),
    r("focus", "server.rs", r#"req.extra.get("focus")"#), r("control", "server.rs", r#"["control", "cache_results", "rerun_since"]"#),
    r("cache_results", "server.rs", r#"["control", "cache_results", "rerun_since"]"#), r("rerun_since", "server.rs", r#"["control", "cache_results", "rerun_since"]"#),
    r("pair_key", "requirements.rs", r#"["pair_key", "pair_arm"]"#), r("pair_arm", "requirements.rs", r#"["pair_key", "pair_arm"]"#),
    r("placement.pair_key", "requirements.rs", r#"["pair_key", "pair_arm"]"#), r("placement.pair_arm", "requirements.rs", r#"["pair_key", "pair_arm"]"#),
    // kind LAND, read by the land bridge.
    r("trunk", "land_bridge.rs", r#"params.get("trunk")"#), r("envelope_json", "land_bridge.rs", r#"params.get("envelope_json")"#),
    r("envelope_hex", "land_bridge.rs", r#"params.get("envelope_hex")"#), r("key_id", "land_bridge.rs", r#"req_str(params, "key_id")"#),
    r("base_ref", "land_bridge.rs", r#"opt_str(params, "base_ref")"#), r("declaration_version", "land_bridge.rs", r#"params.get("declaration_version")"#),
    r("resources.cpu_millicores", "server.rs", r#"resources.get("cpu_millicores")"#), r("resources.cpu_min_millicores", "server.rs", r#"resources.get("cpu_min_millicores")"#),
    r("resources.memory_bytes", "engine.rs", r#"r.get("memory_bytes")"#), r("resources.scratch_bytes", "server.rs", r#"resources.get("scratch_bytes")"#),
    r("resources.wall_ms", "server.rs", r#"resources.get("wall_ms")"#),
    r("placement.host", "server.rs", r#".get("host")"#), r("placement.strict", "server.rs", r#"placement.get("strict")"#),
    r("placement.quiet", "server.rs", r#"placement.get("quiet")"#), r("placement.executor", "server.rs", r#"placement.get("executor")"#),
    r("placement.min_core_speed", "server.rs", r#"placement.get("min_core_speed")"#), r("placement.min_core_speed_milli", "server.rs", r#"placement.get("min_core_speed_milli")"#),
    r("placement.floor_hard", "server.rs", r#"placement.get("floor_hard")"#), r("placement.exclude_hosts", "server.rs", r#"host_list(placement, "exclude_hosts")"#),
    r("placement.avoid_hosts", "server.rs", "host_list(placement, crate::engine::AVOID_HOSTS_KEY)"),
    r("placement.requires", "requirements.rs", r#"p.get("requires")"#), r("placement.fallback", "server.rs", r#"placement.get("fallback")"#),
    r("placement.work_kind", "server.rs", r#"placement.get("work_kind")"#),
];

/// Fields taken unread because a job is whole without them; the first submit of each project that names one is told so
/// in the answer's `ask_note`. The one row: the trunk keeper's clients send it on every part, and only an overrun moves by it.
pub const TOLD: &[(&str, &str)] = &[
    ("expect", "this fabd judges an overrun by its own walls and reads no expected wall, replace factor or node speeds from a submit"),
];

/// What a name clients still offer would have done, for its refusal.
const NEVER_DID: &[(&str, &str)] = &[
    ("dry_run", "it would run or land for real (ask job.preview where a job would run)"),
    ("placement.volumes", "it binds no node data volume into a job (name the node with --host, the path in the command)"),
    ("placement.role", "it knows no node roles (say what the job needs with --require, or name a --host)"),
    ("isolated_toolchain", "the job would use the node's ordinary toolchain"),
    ("modules", "it lands the tip its own checks select"), ("agreement_ref", "a land takes the agreement published for its tip"),
    ("ref", "a land takes its tip alone"), ("expected_remotes", "a land goes where the trunk's declaration says"),
];

/// Project config keys, dotted; `*` is any one name.
pub const CONFIG: &[Read] = &[
    r("ci.default_suite", "kind_identity.rs", r#"ci.get("default_suite")"#), r("ci.suites.*.kind", "kind_identity.rs", r#"own.get("kind")"#),
    r("ci.suites.*.argv", "kind_identity.rs", r#".get("argv")"#), r("ci.target_slot_max_gb", "compiler_use.rs", r#"ci.get("target_slot_max_gb")"#),
    r("ci.compile_cache", "compiler_use.rs", r#"ci.get("compile_cache")"#), r("ci.rustc_ram_temps", "project_config.rs", r#"ci.get("rustc_ram_temps")"#),
    r("fab.docker_requires_ask", "node_runner.rs", r#"fab.get("docker_requires_ask")"#), r("fab.test.failure_debug", "node_runner.rs", r#"test.get("failure_debug")"#),
    r("fab.test.failure_debug_cap_s", "node_runner.rs", r#"test.get("failure_debug_cap_s")"#), r("fab.test.failure_debug_bin", "node_runner.rs", r#"test.get("failure_debug_bin")"#),
    r("fab.test.reds_first_max_age_min", "reds_first.rs", r#"test.get("reds_first_max_age_min")"#), r("fab.test.unknown_name", "reds_first.rs", r#"test.get("unknown_name")"#),
    r("fab.p0_seats", "project_config.rs", r#"fab.get("p0_seats")"#),
];

/// Sections a project config took and nothing reads, with what does the job instead. A doc that holds one keeps it.
pub const CONFIG_UNREAD: &[(&str, &str)] = &[
    ("land", "a land goes where the trunk's declaration says (trunk.declare)"), ("staging", "nothing stages a land"),
    ("forge", "nothing reads which forge a project names"), ("services", "no service provider is built"),
];

/// Whether a value asks for anything: null, false and an empty string, list or object do not.
fn asks(v: &Value) -> bool {
    match v {
        Value::Null | Value::Bool(false) => false,
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
        _ => true,
    }
}

fn row<'a>(rows: &[(&str, &'a str)], name: &str) -> Option<&'a str> { rows.iter().find(|(n, _)| *n == name).map(|(_, why)| *why) }

/// The refusal for a submit that asks what this fabd never reads, naming each field and never its value.
pub(crate) fn refuse_unread_submit(params: &Value) -> Result<(), FabError> {
    let top = params.as_object().into_iter().flatten().map(|(k, v)| (k.clone(), v));
    let inner = ["resources", "placement"].into_iter().flat_map(|part| params.get(part).and_then(Value::as_object).into_iter().flatten().map(move |(k, v)| (format!("{part}.{k}"), v)));
    let mut unread: Vec<String> = top.chain(inner)
        .filter(|(name, v)| asks(v) && !SUBMIT.iter().any(|r| r.name == name) && row(TOLD, name).is_none())
        .map(|(name, _)| name).collect();
    // A land runs in fabd and takes neither: `env` is `fab land --env NAME`, a staging target there is none of.
    if params.get("kind").and_then(Value::as_str) == Some("LAND") {
        unread.extend(["env", "placement.host"].into_iter().filter(|p| {
            p.split('.').try_fold(params, |v, k| v.get(k)).is_some_and(asks)
        }).map(str::to_owned));
    }
    if unread.is_empty() { return Ok(()); }
    let said: Vec<String> = unread.iter().map(|n| row(NEVER_DID, n).map_or_else(|| n.clone(), |why| format!("{n} ({why})"))).collect();
    Err(FabError::new(ErrorCode::UnknownField, format!("this fabd does not read {}; nothing was submitted", said.join("; "))))
}

/// The told fields a submit asks.
pub(crate) fn told_fields(params: &Value) -> impl Iterator<Item = &'static (&'static str, &'static str)> + '_ {
    TOLD.iter().filter(|(name, _)| params.get(*name).is_some_and(asks))
}

/// Each part of a config doc nothing reads, at its highest key, with its value.
fn unread_config<'a>(doc: &'a Map<String, Value>, at: &str, out: &mut Vec<(String, &'a Value)>) {
    let fits = |path: &str, whole: bool| CONFIG.iter().any(|r| {
        let (mut want, mut have) = (r.name.split('.'), path.split('.'));
        loop {
            match (want.next(), have.next()) {
                (None, None) => return true,
                (Some(_), None) => return !whole,
                (Some(w), Some(h)) if w == "*" || w == h => {}
                _ => return false,
            }
        }
    });
    // A trial's end stands beside its key (project_config.rs), and is read with it.
    for (k, v) in doc.iter().filter(|(k, _)| *k != fleetd_infra::settings_until::RECORDS) {
        let path = if at.is_empty() { k.clone() } else { format!("{at}.{k}") };
        if fits(&path, true) { continue; }
        match v.as_object() {
            Some(inner) if fits(&path, false) => unread_config(inner, &path, out),
            _ if fits(&path, false) => {}
            _ => out.push((path, v)),
        }
    }
}

/// What a project's config doc holds that nothing reads: `path: why`, or none.
pub(crate) fn unread_in(doc: Option<&Value>) -> Vec<String> {
    let mut found = Vec::new();
    if let Some(doc) = doc.and_then(Value::as_object) { unread_config(doc, "", &mut found); }
    found.into_iter().map(|(path, _)| match row(CONFIG_UNREAD, &path) { Some(why) => format!("{path} ({why})"), None => path }).collect()
}

/// A new doc may carry on what the held one already has; a key nothing reads is refused when it is new or changed.
pub(crate) fn refuse_unread_config(doc: &Value, held: &Value) -> Result<(), FabError> {
    let mut found = Vec::new();
    if let Some(doc) = doc.as_object() { unread_config(doc, "", &mut found); }
    // A suite's name may hold a dot, so the held value is found by walking the held doc the same way.
    let mut before = Vec::new();
    if let Some(held) = held.as_object() { unread_config(held, "", &mut before); }
    let set: Vec<String> = found.into_iter().filter(|kept| !before.contains(kept))
        .map(|(path, _)| match row(CONFIG_UNREAD, &path) { Some(why) => format!("{path} ({why})"), None => path }).collect();
    if set.is_empty() { return Ok(()); }
    Err(FabError::bad_request(format!("this fabd does not read {} of a project config; nothing was written", set.join("; "))))
}
