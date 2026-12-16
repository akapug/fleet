//! The declared gate's land authority (gen3 fabd/gatereuse.py `qualifying_receipt`, with the fabd/gateread.py readers it
//! calls: `declaration`, `pin`, `suite_command`, `clean_state`, `toplevel`; fabd/gatereceipt.py `receipt_id`; and
//! land/pushhook/pushtests.py `declared_gate`).
//!
//! A tree whose `gate.json` declares its own gate command proves a land by one completed, clean, unchanged, green
//! whole-command receipt for that exact tree, written by `fab gate` for THIS checkout's project and THIS declared command.
//! The canonical imported ledger (`<fab home>/_global/gate-receipts.jsonl`) is the authority, as it is for `fab gate
//! show`; the newest complete receipt for the tree decides, a newer red included. A content id checks integrity, never
//! who wrote a row: a row whose id does not recompute is no receipt. Another project, another command, another baseline,
//! or a dirty or moved run never qualifies. A tree-index hit (`gate_ledger::tree_named`, the lander's pre-rung check) or
//! a gate lookup is not this authority.
//!
//! The declaration is read from the pushed tree's own blob (a bounded regular `gate.json` entry), never from a worktree file,
//! so the command the rung classified is the command the receipt must bind. The registry is fleetd-store's canonical strict
//! merge of `<fleet home>/_global/registry.json` and `<fab home>/_global/registry-authored.json`; the project is the one
//! fleetd-infra routeread's identity match names, and an ambiguous or unmatched identity is no project (gen3 falls back to
//! the enclosing registered path; a land authority does not guess). The authored `gate` block is the one
//! fleetd-store's `authored_entry` (gen3 `authority_record`) resolves, with its ambiguity refusal.

use crate::gate::{self, DeclMap, DeclValue, PlanSource, TreeState};
use crate::land::git;
use fleetd_infra::crypto::sha256_hex;
use fleetd_infra::fs::read_regular;
use fleetd_infra::pyjson::{dumps_value_compact_utf8, float_repr, loads_strict, PyJson};
use fleetd_store::registry_read;
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// gen3 gateread DECLARED: the declaration a repository ships at its root.
pub(crate) const DECLARED: &str = "gate.json";
/// gen3 gateread AUTHORED: the authored registry layer beside fab's ledger.
const AUTHORED: &str = "registry-authored.json";
/// gen3 pushtests PLAIN_PROTOCOL: a plain unittest command stands for the modules the rung selects itself.
const PLAIN_PROTOCOL: &str = "unittest";

fn ran_text(r: &git::Ran) -> &str {
    git::py_strip(&r.out)
}

/// gen3 pushtests.py `declared_gate`'s UNKNOWN sentence for the declaration at `rev`.
pub(crate) fn unknown(rev: &str, why: &str) -> String {
    format!("which gate this tree declares is UNKNOWN ({DECLARED} at {}: {why})", git::short(rev))
}

/// gen3 pushtests.py `declared_gate`'s reading of a tree's `gate.json` bytes `raw` (the tree `rev`): the declared command as
/// its argv; `Ok(None)` for no `command`, or a plain `<python> -m unittest` / the tree's own guarded `<python> -m tests` under
/// protocol unittest (the modules the rung selects stand for it); `Err` (the UNKNOWN sentence) for bytes that do not read
/// as a declaration. The one copy: the rung, the lander's receipt-before-rung check and `fleet land check` all read here.
pub(crate) fn declared_command(raw: &[u8], rev: &str) -> Result<Option<Vec<String>>, String> {
    let doc = match serde_json::from_slice::<Value>(raw) {
        Ok(Value::Object(doc)) => doc,
        Ok(_) => return Err(unknown(rev, "not an object")),
        Err(e) => return Err(unknown(rev, &e.to_string())),
    };
    let command = match doc.get("command") {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::Array(words))
            if words.first().and_then(Value::as_str).is_some_and(|w| !w.is_empty())
                && words.iter().all(|w| w.as_str().is_some_and(|s| !s.contains('\0'))) =>
        {
            words.iter().filter_map(Value::as_str).map(str::to_owned).collect::<Vec<_>>()
        }
        Some(_) => return Err(unknown(rev, "command is not a list of words")),
    };
    if doc.get("protocol").and_then(Value::as_str) == Some(PLAIN_PROTOCOL)
        && command.get(1).map(String::as_str) == Some("-m")
        && matches!(command.get(2).map(String::as_str), Some("unittest" | "tests"))
    {
        return Ok(None);
    }
    Ok(Some(command))
}

/// Whether the tree `rev` holds a `gate.json` at its root (gen3 `declared_gate`'s ls-tree), the cheap question a push asks
/// before any policy or declaration read.
pub(crate) fn holds_declaration(root: &Path, rev: &str, bound: Duration) -> Result<bool, String> {
    let listed = git::run(root, &["ls-tree", "--full-tree", "--name-only", rev, "--", DECLARED], bound, &PINNED_GIT);
    if !listed.ok() {
        return Err(unknown(rev, &listed.said(200)));
    }
    Ok(!ran_text(&listed).is_empty())
}

/// gen3 pushtests.py `declared_gate` over the tree `rev` in the checkout `root`: [`declared_command`] of its `gate.json`,
/// `Ok(None)` when the tree holds none.
pub(crate) fn declared_gate(root: &Path, rev: &str, bound: Duration) -> Result<Option<Vec<String>>, String> {
    match declared_bytes(root, rev, bound)? {
        Some(raw) => declared_command(&raw, rev),
        None => Ok(None),
    }
}

/// Whether the tree `rev`'s `gate.json` declares named shards (the list form of `shards`, gate_shards.rs): such a tree may
/// stand on its shards' receipts with no receipt naming it, so the lander's pre-rung index check leaves it to the rung.
pub(crate) fn declares_named_shards(root: &Path, rev: &str, bound: Duration) -> bool {
    matches!(declared_bytes(root, rev, bound), Ok(Some(raw)) if serde_json::from_slice::<Value>(&raw).is_ok_and(|d| d.get("shards").is_some_and(Value::is_array)))
}

pub(crate) const PINNED_GIT: [(&str, &str); 2] = [("GIT_NO_REPLACE_OBJECTS", "1"), ("GIT_NO_LAZY_FETCH", "1")];
const MAX_DECLARATION_BYTES: usize = 64 * 1024;

/// Read only a bounded regular blob from the candidate. An unreadable entry is not absent.
fn declared_bytes(root: &Path, rev: &str, bound: Duration) -> Result<Option<Vec<u8>>, String> {
    let (rc, listed, err) = git::run_bytes(root, &["ls-tree", "--full-tree", "--long", "-z", rev, "--", DECLARED], bound, &PINNED_GIT, None);
    if rc != 0 {
        return Err(unknown(rev, err.trim()));
    }
    if listed.is_empty() {
        return Ok(None);
    }
    let header = listed.strip_suffix(b"\tgate.json\0").and_then(|s| std::str::from_utf8(s).ok())
        .ok_or_else(|| unknown(rev, "malformed tree entry"))?;
    let mut fields = header.split_ascii_whitespace();
    if !matches!(fields.next(), Some("100644" | "100755")) || fields.next() != Some("blob") {
        return Err(unknown(rev, "not a regular blob"));
    }
    let oid = fields.next().filter(|oid| git::is_oid(oid)).ok_or_else(|| unknown(rev, "invalid blob identity"))?;
    let size = fields.next().and_then(|s| s.parse::<usize>().ok()).ok_or_else(|| unknown(rev, "invalid blob size"))?;
    if fields.next().is_some() || size > MAX_DECLARATION_BYTES {
        return Err(unknown(rev, "invalid or oversized declaration"));
    }
    let (rc, raw, err) = git::run_bytes(root, &["cat-file", "blob", oid], bound, &PINNED_GIT, None);
    if rc != 0 || raw.len() != size {
        return Err(unknown(rev, if rc == 0 { "the blob length changed" } else { err.trim() }));
    }
    Ok(Some(raw))
}

// ------------------------------------------------------------------------------------------------ receipt identity

const CACHED_VERSION: i64 = 5;
const FOCUSED_VERSION: i64 = 6;
const SLICE_VERSION: i64 = 10;
const PROJECT_AUDIT_VERSION: i64 = 11;
const UNION_VERSION: i64 = 12;
const SHARD_VERSION: i64 = 13;
/// gen3 gatereceipt FIELDS: the version each field joined the identity.
const FIELDS: [(&str, i64); 6] = [
    ("post_run_bracket", 2),
    ("failure_identities", 2),
    ("base_check", 3),
    ("host", 4),
    ("failure_record", 8),
    ("sharded_authority", 9),
];

/// gen3 gatereceipt `_has`.
fn has(v: i64, field: &str) -> bool {
    let excluded = field == "sharded_authority"
        && matches!(v, SLICE_VERSION | PROJECT_AUDIT_VERSION | UNION_VERSION | SHARD_VERSION);
    FIELDS.iter().any(|(f, since)| *f == field && v >= *since) && !excluded
}

fn py_number(n: &serde_json::Number) -> String {
    if let Some(i) = n.as_i64() {
        i.to_string()
    } else if let Some(u) = n.as_u64() {
        u.to_string()
    } else {
        n.as_f64().map(float_repr).unwrap_or_else(|| "NaN".into())
    }
}

/// gen3 gatereceipt `_dump`: sorted, compact, UTF-8.
fn dump(v: Option<&Value>) -> Value {
    Value::String(dumps_value_compact_utf8(v.unwrap_or(&Value::Null), true))
}

/// Python's `str(x)` for a JSON scalar; `None` for a list or object, whose repr this port does not reproduce (the row is
/// then unjudgeable, never accepted).
fn py_str(v: &Value) -> Option<String> {
    Some(match v {
        Value::Null => "None".into(),
        Value::Bool(b) => if *b { "True" } else { "False" }.into(),
        Value::Number(n) => py_number(n),
        Value::String(s) => s.clone(),
        Value::Array(_) | Value::Object(_) => return None,
    })
}

/// The `fab gate` ledger row's count of tests its declared command ran (gen3 fabd/gatereceipt.py `mint`'s `ran`), the
/// member [`receipt_id`] hashes. The receipt grammar names it here, beside the identity that binds it, and the mint
/// (gate_mint.rs) writes it by this name: it is the whole gate's count, never a keeper module row's ran span.
pub(crate) const RAN_FIELD: &str = "ran";

/// gen3 fabd/gatereceipt.py `receipt_id` (gen 1's `_receipt_id`): the row's 16-hex content identity, or `None` for a row
/// this grammar cannot judge (the cached kind, a version that is not an integer, a half-written post-run bracket, a field
/// of a shape whose Python spelling is not reproduced here). A plain sha256 with no secret: it proves the row unaltered
/// since it was written, never who wrote it.
pub(crate) fn receipt_id(row: &Value) -> Option<String> {
    let row = row.as_object()?;
    let v = match row.get("v") {
        Some(Value::Number(n)) if !n.is_f64() => n.as_i64()?,
        _ => return None,
    };
    if v == CACHED_VERSION {
        return None;
    }
    let get = |k: &str| row.get(k).cloned().unwrap_or(Value::Null);
    let empty = Map::new();
    let ident = row.get("interpreter").and_then(Value::as_object).unwrap_or(&empty);
    let iget = |k: &str| ident.get(k).cloned().unwrap_or(Value::Null);
    let mut parts: Vec<Value> = vec![get("ts"), get("head"), get("tree"), get("dirty")];
    let bracket = ["head_after", "tree_after", "dirty_after"].map(|k| row.contains_key(k));
    let all = bracket.iter().all(|b| *b);
    if !has(v, "post_run_bracket") && bracket.iter().any(|b| *b) && !all {
        return None;
    }
    let bracketed = has(v, "post_run_bracket") || all;
    if bracketed {
        parts.extend([get("head_after"), get("tree_after"), get("dirty_after")]);
    }
    parts.extend([iget("name"), iget("language"), iget("executable")]);
    let argv = get("argv");
    // `" ".join(argv or ())`: an empty value joins nothing; a string joins its characters; a list must hold strings.
    let joined = match &argv {
        v if !fleetd_infra::json::truthy(v) => String::new(),
        Value::String(s) => s.chars().map(String::from).collect::<Vec<_>>().join(" "),
        Value::Array(words) => words.iter().map(|w| w.as_str().map(str::to_owned)).collect::<Option<Vec<_>>>()?.join(" "),
        _ => return None,
    };
    parts.push(Value::String(joined));
    parts.extend([get("status"), get("ran"), get("skipped")]);
    if bracketed {
        parts.push(get("rc"));
    }
    parts.push(get("repo_id"));
    let tag = |t: &str| Value::String(t.to_owned());
    if has(v, "failure_identities") {
        parts.extend([tag("failure-identities-v2"), dump(row.get("failures")), get("failures_unreadable")]);
    }
    if has(v, "base_check") {
        parts.extend([tag("base-check-v3"), dump(row.get("base_check"))]);
    }
    if has(v, "host") {
        let host = row.get("host").and_then(Value::as_object).unwrap_or(&empty);
        let hget = |k: &str| host.get(k).cloned().unwrap_or(Value::Null);
        parts.extend([tag("host-v4"), hget("node"), hget("system"), hget("release"), hget("id")]);
    }
    if v == FOCUSED_VERSION {
        parts.extend([tag("focus-v6"), get("suite"), dump(row.get("focus"))]);
    }
    if !get("suite_command").is_null() {
        parts.extend([tag("suite-command-v1"), get("suite"), dump(row.get("suite_command"))]);
    }
    for (key, t) in [
        ("containment", "containment-v1"),
        ("module_data", "module-data-v1"),
        ("load_outcomes", "load-outcomes-v1"),
        ("source_census", "source-census-v1"),
        ("unrun", "unrun-v1"),
    ] {
        if row.contains_key(key) {
            parts.extend([tag(t), dump(row.get(key))]);
        }
    }
    if !get("land_scope").is_null() {
        parts.extend([tag("land-scope-v1"), get("suite"), dump(row.get("land_scope"))]);
    }
    if !get("quarantine").is_null() {
        parts.extend([tag("quarantine-v1"), dump(row.get("quarantine"))]);
    }
    if row.contains_key(crate::gate_shards::FIELD) {
        // gen5's named-shard block (gate_shards.rs): what each shard's key was and how its legs exited, inside the id.
        parts.extend([tag("gate-shards-v1"), dump(row.get(crate::gate_shards::FIELD))]);
    }
    if has(v, "failure_record") {
        parts.extend([
            tag("failure-record-v8"),
            get("failure_total"),
            get("failure_diagnostics_omitted"),
            dump(row.get("failure_chunks")),
        ]);
    }
    let mut structured = false;
    for (on, t, block) in [
        (has(v, "sharded_authority"), "sharded-authority-v9", "sharded_authority"),
        (v == SLICE_VERSION, "slice-authority-v10", "slice_authority"),
        (v == PROJECT_AUDIT_VERSION, "project-audit-v11", "project_audit"),
        (v == UNION_VERSION, "gate-union-v12", "union"),
        (v == SHARD_VERSION, "gate-shard-v13", "shard"),
    ] {
        if on {
            let key = if block == "project_audit" { "audit" } else { "authority" };
            let mut inner = Map::new();
            inner.insert("argv".into(), argv.clone());
            inner.insert("interpreter".into(), get("interpreter"));
            inner.insert(key.into(), get(block));
            parts.extend([tag(t), get("suite"), dump(Some(&Value::Object(inner)))]);
            structured = true;
        }
    }
    let payload = if structured {
        dumps_value_compact_utf8(&Value::Array(parts), false)
    } else {
        parts.iter().map(py_str).collect::<Option<Vec<_>>>()?.join("\0")
    };
    Some(sha256_hex(payload.as_bytes())[..16].to_owned())
}

// ------------------------------------------------------------------------------------------------ the declaration

/// The declared command a receipt must bind: gen3 gateread `suite_command` over the pinned plan, and its named shards.
struct Wanted {
    suite_command: Value,
    argv: Value,
    plan: gate::Plan,
}

fn realpath(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

/// One registry layer, read as gen3's strict contract reads it (`pk.json_from_bytes(strict=True)`): absent is the empty
/// population, anything present that does not read strictly is UNKNOWN, never empty.
fn read_layer(path: &Path) -> Result<PyJson, String> {
    match read_regular(path) {
        Ok(raw) => std::str::from_utf8(&raw)
            .ok()
            .and_then(loads_strict)
            .ok_or_else(|| format!("{} does not read (ValueError)", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(PyJson::from(&json!({"version": 1, "projects": {}}))),
        Err(e) => Err(format!("{} does not read (OSError: {e})", path.display())),
    }
}

fn decl_value(v: &Value) -> DeclValue {
    match v {
        Value::String(s) => DeclValue::Str(s.clone()),
        Value::Number(n) if !n.is_f64() => n.as_i64().map_or(DeclValue::Null, DeclValue::Int),
        Value::Array(a) => DeclValue::Array(a.iter().map(decl_value).collect()),
        Value::Bool(b) => DeclValue::Bool(*b),
        // A float, an object or null is never a valid declaration word; Null refuses wherever validate reads it.
        _ => DeclValue::Null,
    }
}

/// gen3 gateread `validate`'s refusal sentence for each refusal gen5's pure `gate::validate` names.
fn validate(project: &str, declared: &Value, source: PlanSource) -> Result<gate::Plan, String> {
    let refused = |why: String| format!("project {project} {why}");
    let Some(obj) = declared.as_object() else {
        return Err(refused(format!("declares `gate` as {declared}, which is not an object")));
    };
    // The list form of `shards` names the shards whose receipts stand for a tree by their inputs (gate_shards.rs); the word
    // forms are gen3's fan-out, which gate::validate reads.
    let named = match obj.get("shards") {
        Some(list @ Value::Array(_)) => crate::gate_shards::parse(list).map_err(|why| refused(format!("declares `gate.shards` as named shards that do not read: {why}")))?,
        _ => Vec::new(),
    };
    let map: DeclMap = obj.iter().filter(|(k, v)| !(k.as_str() == "shards" && v.is_array())).map(|(k, v)| (k.clone(), decl_value(v))).collect();
    let mut plan = gate::validate(Some(project), &map, source).map_err(|r| {
        let field = |k: &str| obj.get(k).map(Value::to_string).unwrap_or_else(|| "None".into());
        refused(match r {
            gate::DeclareRefusal::NotObject => format!("declares `gate` as {declared}, which is not an object"),
            gate::DeclareRefusal::Command => format!("declares `gate.command` as {}, which is not a non-empty list of non-empty strings: it is an argv list, never a shell string", field("command")),
            gate::DeclareRefusal::Protocol => format!("declares gate protocol {}; fab reads exit or unittest", field("protocol")),
            gate::DeclareRefusal::Prep => "declares a `gate.prep` step, which no project declared in the measured window and this port does not run: fold the step into the command".into(),
            gate::DeclareRefusal::Baseline => format!("declares `gate.baseline` as {}; it must be a full reference name", field("baseline")),
            gate::DeclareRefusal::CompilerUse => format!("declares `gate.compiler_use` as {}; fab reads none or rust", field("compiler_use")),
            gate::DeclareRefusal::Shards => format!("declares `gate.shards` as {}; fab reads an integer of 2 or more, 'auto' or 'needs'", field("shards")),
            gate::DeclareRefusal::Cores => format!("declares `gate.cores` as {}; it is a string, N or MIN:MAX with MIN <= MAX", field("cores")),
            gate::DeclareRefusal::MinCoreSpeed => format!("declares `gate.min_core_speed` as {}; it is a string decimal in (0, 1]", field("min_core_speed")),
        })
    })?;
    plan.named_shards = named;
    Ok(plan)
}

/// gen3 gateread `declaration` then `pin`: the one declared gate command for the checkout `top`, its baseline resolved in
/// the clean checkout, as the receipt it ran under binds it.
fn wanted(top: &Path, tree: &str, fleet_home: &Path, fab_home: &Path, state: &TreeState, bound: Duration) -> Result<Wanted, String> {
    let (plan, suite_command) = declaration(top, tree, fleet_home, fab_home, state, bound)?;
    Ok(Wanted { suite_command, argv: json!(plan.argv), plan })
}

/// The pinned plan and the `suite_command` block a receipt of it binds (gen3 gateread `declaration`, `pin`,
/// `suite_command`): the one reading the land's authority and `fab gate`'s run (gate_run.rs) share.
pub(crate) fn declaration(top: &Path, tree: &str, fleet_home: &Path, fab_home: &Path, state: &TreeState, bound: Duration) -> Result<(gate::Plan, Value), String> {
    // gen3 gateread declaration: the canonical strict merge of the projection and the authored layer (fleetd-store's port of
    // registryread.merge), the checkout's project by identity alone (routeread; an ambiguous or unmatched identity is no
    // project, and no enclosing-path guess stands in for it), and its authored entry by the one resolver every reader asks
    // (registryread.authority_record, fleetd-store authored_entry).
    let unread = |e: String| {
        format!(
            "the project registry could not be read ({e}), so fab cannot tell which command {} declares; an unreadable registry is not an unregistered repo",
            top.display()
        )
    };
    let reg = read_layer(&fleet_home.join("_global").join("registry.json")).map_err(unread)?;
    let auth = read_layer(&fab_home.join("_global").join(AUTHORED)).map_err(unread)?;
    let merged = registry_read::merge(&reg, &auth).map_err(|e| unread(format!("ValueError: {e}")))?;
    let projects = registry_read::to_json(merged.get("projects").unwrap_or(&PyJson::Null));
    let Some(found) = fleetd_infra::routeread::project_record_of_projects(top, &projects, false) else {
        return Err("the checkout is not a registered fab project (or more than one registered project claims its identity)".into());
    };
    let (project, record) = (found.project, found.record);
    let path = record.get("path").and_then(Value::as_str);
    let authored = registry_read::authored_entry(&auth, &project, path).map_err(|e| unread(format!("ValueError: {e}")))?;
    let plan = match authored.and_then(|entry| entry.get("gate")).map(registry_read::to_json) {
        Some(block) => validate(&project, &block, PlanSource::Registry)?,
        None if record.get("gate").is_some() => {
            return Err(format!(
                "project {project} has a `gate` block in the PROJECTION registry and not in {AUTHORED}, so fab will not run it: a command fab spawns is read only from authored provenance"
            ))
        }
        None => {
            // Bind the receipt to the same immutable content the rung classified, not to a worktree file.
            match declared_bytes(top, tree, bound)? {
                Some(raw) => {
                    let doc = serde_json::from_slice::<Value>(&raw).map_err(|e| unknown(tree, &e.to_string()))?;
                    validate(&project, &doc, PlanSource::Repo)?
                }
                None => {
                    return Err(format!(
                        "project {project} declares no gate command, so fab has no command to run on this tree: declare it as the authored `gate` field in {AUTHORED}, or ship a {DECLARED} at the repository root"
                    ))
                }
            }
        }
    };
    let resolved = match &plan.baseline_ref {
        Some(r) => {
            let got = git::run(top, &["rev-parse", "--verify", "--end-of-options", &format!("{r}^{{commit}}")], bound, &PINNED_GIT);
            got.ok().then(|| ran_text(&got).to_owned())
        }
        None => None,
    };
    let baseline = plan.baseline_ref.clone();
    let plan = gate::pin(plan, resolved.as_deref(), state).map_err(|r| match r {
        gate::PinRefusal::BaselineUnreadable => format!(
            "declared gate baseline {} cannot be read as a commit in {}; nothing will run",
            baseline.as_deref().unwrap_or("?"),
            top.display()
        ),
        gate::PinRefusal::CandidateNotClean => format!(
            "declared gate baseline needs a readable clean candidate in {}; the tree is {}",
            top.display(),
            if state.head.is_some() { "dirty" } else { "unreadable" }
        ),
    })?;
    let source = match plan.source {
        PlanSource::Registry => "registry",
        PlanSource::Repo => "repo",
    };
    let suite_command = json!({"source": source, "argv": plan.argv, "protocol": plan.protocol.as_str(), "project": plan.project});
    Ok((plan, suite_command))
}

/// gen3 gatereceipt `tree_state`: (head, tree, dirty) of the checkout; dirty when git cannot say.
fn clean_state(top: &Path, bound: Duration) -> TreeState {
    let head = git::run(top, &["rev-parse", "--verify", "HEAD^{commit}"], bound, &PINNED_GIT);
    let tree = git::run(top, &["rev-parse", "HEAD^{tree}"], bound, &PINNED_GIT);
    if !head.ok() || !tree.ok() || ran_text(&head).is_empty() || ran_text(&tree).is_empty() {
        return TreeState { head: None, tree: None, dirty: true };
    }
    let status = git::run(top, &["status", "--porcelain", "--", "."], bound, &PINNED_GIT);
    TreeState {
        head: Some(ran_text(&head).to_lowercase()),
        tree: Some(ran_text(&tree).to_lowercase()),
        dirty: !status.ok() || !ran_text(&status).is_empty(),
    }
}

fn is_sha(s: &str) -> bool {
    gate::is_full_commit_sha(s)
}

/// gen3 fabd/gatereuse.py `qualifying_receipt`: the receipt row that proves the pushed `head` (whose tree is `tree`) in the
/// clean checkout `top`, or the one-line reason none does. Data failures refuse; nothing here passes on a read it could
/// not make. A tree whose declaration names shards (gate_shards.rs) and has no such whole receipt stands on its shards'
/// receipts instead, under gate.shard_reuse: every declared shard green at this tree's inputs, or the land refuses naming
/// each shard that is not.
pub(crate) fn qualifying_receipt(top: &Path, head: &str, tree: &str, fleet_home: &Path, fab_home: &Path, bound: Duration) -> Result<Qualified, String> {
    let oneline = |why: String| why.split_whitespace().collect::<Vec<_>>().join(" ");
    let refused = |why: String| Err(oneline(why));
    if !is_sha(head) || !is_sha(tree) {
        return refused("the pushed head and tree must be full commit/tree shas".into());
    }
    let top = realpath(top);
    let shown = git::run(&top, &["rev-parse", "--show-toplevel"], bound, &[]);
    if !shown.ok() || realpath(Path::new(ran_text(&shown))) != top {
        return refused("top is not the checkout root".into());
    }
    let commit = git::run(&top, &["rev-parse", "--verify", "--end-of-options", &format!("{head}^{{commit}}")], bound, &PINNED_GIT);
    if !commit.ok() || ran_text(&commit) != head {
        return refused(format!("the pushed head {head} is not a readable commit"));
    }
    let pushed = git::run(&top, &["rev-parse", "--verify", "--end-of-options", &format!("{head}^{{tree}}")], bound, &PINNED_GIT);
    if !pushed.ok() || ran_text(&pushed) != tree {
        return refused(format!("the pushed head {head} does not resolve to tree {tree}"));
    }
    let state = clean_state(&top, bound);
    if state.dirty || state.tree.as_deref() != Some(tree) {
        return refused(format!("the checkout is dirty or does not hold pushed tree {tree}"));
    }
    let want = match wanted(&top, tree, fleet_home, fab_home, &state, bound) {
        Ok(w) => w,
        Err(why) => return refused(why),
    };
    let rows = match crate::gate_ledger::rows_for_tree(&crate::gate_ledger::ledger_path(fab_home), tree, true) {
        Ok(rows) => rows,
        Err(why) => return refused(format!("ledger unreadable: {why}")),
    };
    // The newest complete receipt for the exact tree decides, a newer red or changed row included.
    let newest = rows.iter().find(|r| r.get("tree").and_then(Value::as_str) == Some(tree)).cloned();
    let got = match whole_receipt(rows, tree, &want) {
        Ok(row) => Qualified::Whole(row),
        Err(why) => {
            let s = crate::gate_run::GateSettings::read(fab_home, SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64()));
            if want.plan.named_shards.is_empty() || !s.shard_reuse {
                return refused(why);
            }
            // The shards answer only where the exact tree has no receipt, or its newest is itself shard evidence: a newest
            // red, altered or foreign row with no block of ours is the whole gate's verdict and stands.
            if newest.as_ref().is_some_and(|row| !crate::gate_shards::is_evidence(row, &want.suite_command, &want.argv)) {
                return refused(why);
            }
            let ask = crate::gate_shards::Ask {
                top: &top,
                roots: &[head],
                tree,
                shards: &want.plan.named_shards,
                suite_command: &want.suite_command,
                argv: &want.plan.argv,
                fab_home,
                depth: s.shard_reuse_depth,
                bound,
            };
            match crate::gate_shards::qualify(&ask) {
                Ok(stood) => Qualified::Shards(stood),
                Err(by) => return refused(format!("{why}; by its declared shards: {by}")),
            }
        }
    };
    let after = clean_state(&top, bound);
    if after.dirty || after.tree.as_deref() != Some(tree) {
        return refused(format!("the checkout moved or became dirty while qualifying tree {tree}"));
    }
    Ok(got)
}

/// What a land of a declared tree stands on.
#[derive(Debug)]
pub(crate) enum Qualified {
    /// One completed, clean, green whole-command receipt for the exact tree.
    Whole(Value),
    /// Every declared shard's newest receipt at this tree's inputs is green: (shard, receipt id), in declaration order.
    Shards(Vec<(String, String)>),
}

/// The newest receipt for the exact `tree` when it is a completed, clean, unchanged, green whole gate of this command, or
/// why not.
fn whole_receipt(rows: Vec<Value>, tree: &str, want: &Wanted) -> Result<Value, String> {
    let Some(row) = rows.into_iter().find(|r| r.get("tree").and_then(Value::as_str) == Some(tree)) else {
        return Err(format!("no receipt for tree {tree}"));
    };
    let rid = row.get("id").and_then(Value::as_str).unwrap_or("");
    let shown_id = row.get("id").map(|v| v.as_str().map(str::to_owned).unwrap_or_else(|| v.to_string())).unwrap_or_else(|| "None".into());
    if rid.len() != 16 || !rid.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) || receipt_id(&row).as_deref() != Some(rid) {
        return Err(format!("receipt {shown_id} content does not recompute"));
    }
    let command = row.get("suite_command");
    let project = command.and_then(Value::as_object).and_then(|c| c.get("project")).cloned().unwrap_or(Value::Null);
    if project != want.suite_command["project"] {
        let named = project.as_str().map(str::to_owned).unwrap_or_else(|| "None".into());
        return Err(format!("receipt {rid} was for project {named}"));
    }
    if command != Some(&want.suite_command) || row.get("argv") != Some(&want.argv) {
        return Err(format!("receipt {rid} declared command differs from this checkout's"));
    }
    let row_head = row.get("head").and_then(Value::as_str).unwrap_or("");
    let complete = row.get("suite") == Some(&Value::Bool(true))
        && row.get("dirty") == Some(&Value::Bool(false))
        && row.get("dirty_after") == Some(&Value::Bool(false))
        && is_sha(row_head)
        && row.get("head_after").and_then(Value::as_str) == Some(row_head)
        && row.get("tree_after").and_then(Value::as_str) == Some(tree);
    if !complete {
        return Err(format!("receipt {rid} is not a completed clean unchanged whole gate"));
    }
    if let Some(only) = crate::gate_shards::only_of(&row) {
        return Err(format!("receipt {rid} ran only shards {}, not the whole gate", only.join(", ")));
    }
    let rc = row.get("rc");
    // gen3 `type(rc) is not int or rc != 0`: a float or a bool zero is no green exit.
    let green = matches!(rc, Some(Value::Number(n)) if !n.is_f64() && n.as_i64() == Some(0))
        && row.get("status").and_then(Value::as_str) == Some("OK");
    if !green {
        let said = rc.map(|v| py_str(v).unwrap_or_else(|| v.to_string())).unwrap_or_else(|| "None".into());
        return Err(format!("receipt {rid} is red (rc {said})"));
    }
    // A whole receipt's OK stands only if its own named-leg results agree: every declared leg ran and exited 0, and no leg
    // ran that the declaration does not name (codex read of e28f4b9481, finding 2).
    if let Some(why) = crate::gate_shards::contradiction(&row, &want.plan.named_shards).filter(|_| !want.plan.named_shards.is_empty()) {
        return Err(format!("receipt {rid} is OK but {why}"));
    }
    Ok(row)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn python_scalars_and_compact_json_are_pythons() {
        assert_eq!(py_str(&json!(null)).as_deref(), Some("None"));
        assert_eq!(py_str(&json!(true)).as_deref(), Some("True"));
        assert_eq!(py_str(&json!(1.5)).as_deref(), Some("1.5"));
        assert_eq!(py_str(&json!(3)).as_deref(), Some("3"));
        assert_eq!(py_str(&json!([1])), None);
        assert_eq!(dump(Some(&json!({"b": [1, "é\n"], "a": null}))), json!("{\"a\":null,\"b\":[1,\"é\\n\"]}"));
    }

    /// Ids gen3's own fabd/gatereceipt.py receipt_id computed for these rows (python3 -I over d343085b0f's file): the plain
    /// v4 grammar with a suite command, v2's failure identities with a string argv and non-ASCII text, and the structured
    /// v12 union payload.
    #[test]
    fn receipt_ids_are_gen3s() {
        let (h, t) = ("066137e334414910f20fc095979dfd39006c30e6", "2acc6e2db189190aed083cc1336dee8cd08fc9f5");
        let v4 = json!({"v": 4, "event": "gate", "ts": 1764000100.25, "head": h, "tree": t, "dirty": false,
            "head_after": h, "tree_after": t, "dirty_after": false,
            "interpreter": {"name": "cpython", "version": "3.14.0", "language": "3.14.0", "executable": "/usr/bin/python3.14"},
            "argv": ["sh", "gate.sh"], "status": "OK", "ran": null, "skipped": null, "rc": 0, "repo_id": "clockdag-repo",
            "failures": [], "failures_unreadable": true, "base_check": null,
            "host": {"node": "n1", "system": "Linux", "release": "6.0", "id": "0123456789abcdef"},
            "suite": true, "suite_command": {"source": "repo", "argv": ["sh", "gate.sh"], "protocol": "exit", "project": "clockdag"},
            "detail": "sh exited 0; caf\u{e9}"});
        assert_eq!(receipt_id(&v4).as_deref(), Some("766169843fdf678e"));
        let v2 = json!({"v": 2, "ts": 1.0, "head": "h", "tree": "t", "dirty": true, "argv": "ab", "status": "FAILED", "ran": 2,
            "skipped": 1, "repo_id": "r", "failures": [{"id": "t\n1", "x": "\u{e9}"}], "failures_unreadable": false});
        assert_eq!(receipt_id(&v2).as_deref(), Some("2dcfb4c2b51156cb"));
        let union = json!({"v": 12, "ts": 5, "head": h, "tree": t, "dirty": false, "head_after": h, "tree_after": t,
            "dirty_after": false, "argv": ["a", "\u{e9}"], "status": "OK", "ran": 3, "skipped": 0, "rc": 0, "repo_id": null,
            "suite": true, "union": {"b": 1, "a": [1.5, null]}, "interpreter": {"name": "x"}, "host": {}, "failures": [],
            "failures_unreadable": false, "unrun": {"z": 1}});
        assert_eq!(receipt_id(&union).as_deref(), Some("262632f057ff974c"));
    }

    #[test]
    fn a_row_this_grammar_cannot_judge_has_no_id() {
        assert_eq!(receipt_id(&json!({"v": 5})), None, "the cached kind");
        assert_eq!(receipt_id(&json!({"v": "4"})), None, "a version that is not an integer");
        assert_eq!(receipt_id(&json!({"v": 4.0})), None, "a float version");
        assert_eq!(receipt_id(&json!({"v": 1, "head_after": "x"})), None, "half a post-run bracket before v2");
    }
}
