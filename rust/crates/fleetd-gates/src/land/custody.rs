//! Seeded gen3 land custody ops (`land.admit`, `land.admission-check`, `land.prepare`, `land.settle`),
//! matching `fleetd/landops.py`, `land/custody.py` and `land/landrow.py`.

use fleetd_infra::crypto::{ed25519_verify, hex_decode_lower, hex_encode, random_bytes, sha256_hex};
use fleetd_infra::duty::{Refusal, Roster};
use fleetd_infra::fs::{open_no_follow, read_no_follow, read_regular, replace_atomic, HeldDirectory, LockGuard, ReplaceOptions};
use fleetd_infra::json::decode_strict;
use fleetd_infra::pyjson::{dumps_utf8, PyJson};
use fleetd_infra::time::UtcTimestamp;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const CAPABILITY: &str = "events.append";
const SETTLE_NS: &str = "fleet.land-settlement/1";
const ADMIT_NS: &str = "fleet.land-admission/1";
const INTENT_DOMAIN: &[u8] = b"fleet-land-intent/1\n";
const MAX_WIRE_BYTES: usize = 24_000;
const MAX_EVENT_BYTES: usize = 65_536;
const COUNTER_TAIL_BYTES: usize = 262_144;
const GIT_TIMEOUT: Duration = Duration::from_secs(10);
const LOCK_TIMEOUT: Duration = Duration::from_secs(10);
const LOCK_POLL: Duration = Duration::from_millis(10);

const ACTOR_FIELDS: [&str; 8] = ["public_key_hex", "principal_id", "project_id", "repo_id", "session_id", "incarnation_id", "seat_id", "name"];
const PUSH_FIELDS: [&str; 9] = ["tip", "old", "remote", "branch", "seat", "via", "at", "identity", "cost"];
const TICKET_FIELDS: [&str; 7] = ["id", "attempt", "tip", "remote", "branch", "station", "operation"];
const ID_FIELDS: [&str; 12] = ["seat", "family", "harness", "provider", "model", "account", "plan", "at", "source", "inferred", "why", "field_sources"];
const COST_FIELDS: [&str; 9] = ["modules", "test_s", "wall_s", "cpu_s", "verdict", "reused", "jobs", "fix_door", "audit_cone_hits"];
const VERDICT_TEXT: [&str; 12] = ["said", "why", "native", "entry", "top", "head", "base", "ref", "stood_on", "stood_head", "pair_scope", "keeper_audits_by"];
const VERDICT_NUM: [&str; 9] = ["exit", "began", "rerun", "selected", "keeper_audits", "keeper_red_recheck_skipped", "audit_cones", "audit_cone_s", "main_debt"];
const VERDICT_LIST: [&str; 4] = ["fallback", "slow_left", "misses", "left"];
const VERDICT_FLAGS: [&str; 4] = ["asked", "reuse_on", "clean_merge", "tree_reuse"];
const COUNTER_TEXT: [&str; 14] = ["entry", "head", "base", "ref", "said", "why", "outcome", "stood_on", "stood_head", "reason", "detail", "native", "pair_scope", "keeper_audits_by"];
const COUNTER_NUM: [&str; 14] = ["v", "at", "rc", "rung_s", "modules", "queue_s", "run_s", "rerun", "selected", "keeper_audits", "keeper_red_recheck_skipped", "audit_cones", "audit_cone_s", "main_debt"];
const RERUN_CLASSES: [&str; 6] = ["whole", "untested", "pair", "kept red", "selector moved", "merge"];

fn shape(f: &str) -> Refusal { Refusal::with("land_custody_shape", format!("KeyError: '{f}'")) }
fn state(m: &str) -> Refusal { Refusal::with("land_custody_state", format!("ValueError: {m}")) }
fn io_err(e: impl std::fmt::Display) -> Refusal { Refusal::with("land_custody_io", format!("OSError: {e}")) }
fn need(ok: bool, m: &str) -> Result<(), Refusal> { if ok { Ok(()) } else { Err(state(m)) } }
fn as_obj<'a>(v: &'a Value, m: &str) -> Result<&'a Map<String, Value>, Refusal> { v.as_object().ok_or_else(|| state(m)) }
pub(super) fn auth_denied() -> Refusal { Refusal::with("AUTH_DENIED", "the request's identity or actor/project/repository scope is not authorized; use your own already-authorized session for that scope, or ask its administrator") }

fn is_hex(s: &str, len: usize) -> bool { s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) }
fn is_sha(s: &str) -> bool { is_hex(s, 40) || is_hex(s, 64) }
fn is_name(s: &str, max: usize) -> bool { (1..=max).contains(&s.len()) && !matches!(s, "." | "..") && !s.starts_with('-') && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')) }
fn is_uuid(s: &str) -> bool { let p: Vec<&str> = s.split('-').collect(); p.len() == 5 && [8, 4, 4, 4, 12].iter().zip(&p).all(|(&n, seg)| is_hex(seg, n)) }
fn is_nonneg_int(v: &Value) -> bool { v.as_u64().is_some() || v.as_i64().is_some_and(|n| n >= 0) }
fn is_finite(v: &Value) -> bool { v.as_f64().is_some_and(f64::is_finite) }
fn is_nonneg(v: &Value) -> bool { v.as_f64().is_some_and(|n| n.is_finite() && n >= 0.0) }
fn canonical_json(v: &Value) -> String { dumps_utf8(&PyJson::from(v)) }
fn canonical_intent(doc: &Value) -> Vec<u8> { [INTENT_DOMAIN, canonical_json(doc).as_bytes()].concat() }

fn new_uuid() -> Result<String, Refusal> {
    let mut b = random_bytes::<16>().map_err(io_err)?;
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h = hex_encode(&b);
    Ok(format!("{}-{}-{}-{}-{}", &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32]))
}

/// The authoritative domain id for custody operations: the live roster's store-backed domain when it has one, else
/// the on-disk domain record, never the caller's claim, else "fleet-local".
fn domain_id_of(fleet_home: &Path, roster: &dyn Roster) -> String {
    if let Some(id) = roster.domain_id().filter(|s| !s.is_empty()) {
        return id;
    }
    for p in [
        fleet_home.join("_global").join("fleetd-front").join("domain.json"),
        fleet_home.join("_global").join("domain.json"),
        fleet_home.join("domain.json"),
    ] {
        if let Some(id) = read_regular(&p).ok().and_then(|r| serde_json::from_slice::<Value>(&r).ok())
            .and_then(|d| d.get("domain_id").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned))
        {
            return id;
        }
    }
    "fleet-local".to_owned()
}

fn actor_ref(caller: &Value, domain_id: &str) -> Value {
    let mut m: Map<String, Value> = ACTOR_FIELDS.iter().map(|&k| (k.to_owned(), caller.get(k).cloned().unwrap_or(Value::Null))).collect();
    m.insert("domain_id".into(), Value::String(domain_id.to_owned()));
    Value::Object(m)
}

/// A caller must carry an explicit capability list holding `events.append`: an omitted or malformed list is refused,
/// never read as unrestricted.
fn require_explicit_cap(caller: &Value) -> Result<(), Refusal> {
    let Some(list) = caller.get("capabilities").and_then(Value::as_array) else {
        return Err(auth_denied());
    };
    if !list.iter().any(|x| x.as_str() == Some(CAPABILITY)) {
        return Err(auth_denied());
    }
    Ok(())
}

fn reject_bad_cap(caller: &Value) -> Result<(), Refusal> {
    if caller.get("capabilities").is_some() {
        require_explicit_cap(caller)?;
    }
    Ok(())
}

/// What a caller with no operator-bound project/repository pair is told by a verb that needs one.
pub(super) const BINDING_ABSENT: &str = "UNKNOWN: canonical land project/repository binding absent";

/// Resolve the attested pair against the front's operator bindings, never against cwd, seat or request fields: None when
/// the caller names no pair or the front binds none to it (an unbound caller), Err when the binding does not read.
pub(super) fn caller_root(caller: &Value, resolve: Option<&super::duty::RepoBinding>) -> Result<Option<PathBuf>, Refusal> {
    let id = |key| caller.get(key).and_then(Value::as_str).filter(|s| !s.is_empty());
    match (resolve, id("project_id"), id("repo_id")) {
        (Some(resolve), Some(project), Some(repo)) => resolve(project, repo),
        _ => Ok(None),
    }
}

/// The caller's bound checkout for a custody op, which an unbound caller never reaches.
pub(super) fn bound_root(caller: &Value, resolve: Option<&super::duty::RepoBinding>) -> Result<PathBuf, Refusal> {
    caller_root(caller, resolve)?.ok_or_else(|| state(BINDING_ABSENT))
}

/// Verify the exact path handed to the lander, including `--repo`. A matching remote, object store alternates,
/// or a pathname below the bound checkout does not make another checkout part of this repository.
pub(super) fn bound_lane(root: &Path, where_: &Path) -> Result<(PathBuf, Vec<PathBuf>), Refusal> {
    let unavailable = || state("UNKNOWN: canonical land checkout unavailable");
    let lane = std::fs::canonicalize(where_).map_err(|_| auth_denied())?;
    let root = std::fs::canonicalize(root).map_err(|_| unavailable())?;
    let top = super::lander::checkout_root(&lane).ok_or_else(auth_denied)?;
    let scoped = super::lander::common_gitdir(&root)
        .and_then(|dir| std::fs::canonicalize(dir).ok()).filter(|dir| dir.is_dir()).ok_or_else(unavailable)?;
    // Ask bounded Git, with repository selection scrubbed, how it will discover this untrusted worktree.
    use std::os::unix::ffi::OsStrExt;
    let (rc, out, _) = super::git::run_bytes(
        &lane, &["rev-parse", "--path-format=absolute", "--show-toplevel", "--git-common-dir", "--absolute-git-dir"],
        GIT_TIMEOUT, &[], None,
    );
    let prefix = [top.as_os_str().as_bytes(), b"\n", scoped.as_os_str().as_bytes(), b"\n"].concat();
    let admin = out.strip_prefix(prefix.as_slice()).and_then(|p| p.strip_suffix(b"\n"))
        .map(|p| Path::new(OsStr::from_bytes(p))).filter(|p| p.is_absolute());
    if rc != 0 || !admin.is_some_and(|dir| top == root || scoped == top.join(".git") || registered_worktree(&top, &scoped, dir)) {
        return Err(auth_denied());
    }
    let mut roots = vec![root];
    if top != roots[0] {
        roots.push(top);
    }
    Ok((lane, roots))
}

/// A forwarded `.git` pointer is not a linked worktree unless Git's own registration points back.
fn registered_worktree(top: &Path, common: &Path, admin: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    if admin.parent() != Some(common.join("worktrees").as_path()) { return false; }
    // A Git pointer needs at most a pathname plus its line terminator, not an unbounded read.
    let Ok((link, _)) = fleetd_infra::fs::read_no_follow(&admin.join("gitdir"), 8192, false) else { return false };
    let Some(link) = link.strip_suffix(b"\n") else { return false };
    let dot = admin.join(OsStr::from_bytes(link));
    dot.file_name().is_some_and(|name| name == ".git")
        && dot.parent().and_then(|p| std::fs::canonicalize(p).ok()).as_deref() == Some(top)
}

fn ticket_id(tip: &str) -> Option<&str> { is_sha(tip).then(|| &tip[..20]) }

fn check_ticket(value: &Value, checking: bool) -> Result<Map<String, Value>, Refusal> {
    let m = as_obj(value, "unexpected land ticket fields")?;
    need(m.len() == TICKET_FIELDS.len() + usize::from(checking) && TICKET_FIELDS.iter().all(|k| m.get(*k).is_some_and(Value::is_string)) && (!checking || m.get("admission").is_some_and(Value::is_string)), "unexpected land ticket fields")?;
    let s = |k: &str| m[k].as_str().unwrap_or("");
    let (id, attempt, tip, remote, branch, station, op) = (s("id"), s("attempt"), s("tip"), s("remote"), s("branch"), s("station"), s("operation"));
    need(ticket_id(tip) == Some(id) && is_hex(attempt, 32) && is_name(remote, 128) && !branch.is_empty() && !branch.starts_with('-') && !branch.contains('\0') && is_hex(station, 64) && op == "fleet land" && (!checking || is_uuid(s("admission"))), "invalid land ticket binding")?;
    Ok(TICKET_FIELDS.iter().map(|&k| (k.to_owned(), m[k].clone())).collect())
}

/// One incident snapshot per decision. A fix names the original tip's custody id (check_ticket),
/// never the queue's timestamp, a composed merge, or the priority of the ticket.
pub(super) fn andon_check<'a>(fleet_home: &Path, tips: impl IntoIterator<Item = &'a str>) -> Result<(), (String, Vec<&'a str>)> {
    let all_tips: Vec<&'a str> = tips.into_iter().collect();
    let fail_all = |why: &str| {
        let paused = if all_tips.is_empty() { vec!["*"] } else { all_tips.clone() };
        Err((why.to_owned(), paused))
    };
    let bytes = match read_regular(&fleet_home.join("andon-incident.json")) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(_) => return fail_all("andon cord: incident file unreadable or symlink; land refused"),
    };
    let Ok(Value::Object(inc)) = serde_json::from_slice::<Value>(&bytes) else {
        return fail_all("andon cord: incident file malformed; land refused");
    };
    let active = match inc.get("active") {
        Some(Value::Bool(b)) => *b,
        Some(_) => return fail_all("andon cord: incident file malformed; land refused"),
        None => return fail_all("andon cord: incident file malformed; land refused"),
    };
    if !active {
        return Ok(());
    }
    let is_core = match inc.get("system") {
        Some(Value::String(s)) => s == "core",
        None => false,
        Some(_) => return fail_all("andon cord: incident file malformed; land refused"),
    };
    if !is_core {
        return Ok(());
    }
    let Some(id) = inc.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
        return fail_all("andon cord: active core incident missing id; land refused");
    };
    let fixes = match inc.get("fix_ids") {
        None | Some(Value::Null) => None,
        Some(Value::Array(a)) => Some(a),
        Some(_) => return fail_all("andon cord: incident file malformed; land refused"),
    };
    let paused: Vec<_> = all_tips.iter().copied().filter(|tip| {
        let Some(ticket) = ticket_id(tip) else { return true };
        !fixes.is_some_and(|a| a.iter().any(|x| x.as_str() == Some(ticket)))
    }).collect();
    if all_tips.is_empty() || !paused.is_empty() {
        let paused = if paused.is_empty() { vec!["*"] } else { paused };
        return Err((format!("andon cord: core-system incident {id} is active; feature land refused"), paused));
    }
    Ok(())
}

fn trunk_branch(common: &Path, remote: &str) -> Result<String, Refusal> {
    let unknown = || state("UNKNOWN: canonical remote HEAD unavailable");
    if !is_name(remote, 128) { return Err(unknown()); }
    let head = common.join("refs").join("remotes").join(remote).join("HEAD");
    if head.ancestors().skip(1).any(|a| std::fs::symlink_metadata(a).is_ok_and(|m| m.file_type().is_symlink())) { return Err(unknown()); }
    let raw = match read_regular(&head) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok("main".into()),
        Err(_) => return Err(unknown()),
    };
    let text = String::from_utf8(raw).map_err(|_| unknown())?;
    let branch = text.trim().strip_prefix(&format!("ref: refs/remotes/{remote}/")).unwrap_or("");
    if branch.is_empty() { Err(unknown()) } else { Ok(branch.to_owned()) }
}

fn admission_target(root: PathBuf, ticket: &Map<String, Value>) -> Result<PathBuf, Refusal> {
    let (remote, branch) = (ticket["remote"].as_str().unwrap_or(""), ticket["branch"].as_str().unwrap_or(""));
    let rev = super::git::run(&root, &["rev-parse", "--path-format=absolute", "--show-toplevel", "--git-common-dir"], GIT_TIMEOUT, &[]);
    let (top, common) = rev.out.trim_end_matches('\n').split_once('\n').unwrap_or(("", ""));
    let same = std::fs::canonicalize(top).ok().zip(std::fs::canonicalize(&root).ok()).is_some_and(|(a, b)| a == b);
    need(rev.ok() && !common.is_empty() && same, "UNKNOWN: canonical land checkout unavailable")?;
    need(super::git::run(&root, &["check-ref-format", &format!("refs/remotes/{remote}/{branch}")], GIT_TIMEOUT, &[]).ok(), "invalid land ticket tracking reference")?;
    let urls_r = super::git::run(&root, &["remote", "get-url", "--push", "--all", "--", remote], GIT_TIMEOUT, &[]);
    let raw_urls = urls_r.out.trim_end_matches('\n');
    let targets: HashSet<&str> = raw_urls.split('\n').collect();
    need(urls_r.ok() && targets.len() == 1 && !targets.contains(""), "land ticket remote has no single configured push destination")?;
    let url = *targets.iter().next().unwrap();
    if url != raw_urls {
        let first = super::git::run(&root, &["remote", "get-url", "--push", "--", remote], GIT_TIMEOUT, &[]);
        need(first.ok() && first.out.trim_end_matches('\n') == url, "land ticket remote has no single configured push destination")?;
    }
    let declared = ["fab.trunkref", "fab.trunkremote", "helm.trunkref", "helm.trunkremote"].iter()
        .any(|k| { let r = super::git::run(&root, &["config", "--local", "--get-all", k], GIT_TIMEOUT, &[]); r.ok() && !r.out.trim().is_empty() });
    let expected_branch = if declared {
        let (exp_remote, exp_branch) = super::lander::trunk_of(&root).map_err(|_| state("land ticket remote does not match the canonical trunk remote"))?;
        need(remote == exp_remote, "land ticket remote does not match the canonical trunk remote")?;
        exp_branch
    } else {
        trunk_branch(Path::new(common), remote)?
    };
    need(branch == expected_branch, "land ticket does not name the canonical trunk")?;
    need(sha256_hex(format!("{url}\0{branch}").as_bytes()) == ticket["station"].as_str().unwrap_or(""), "land ticket station does not match the canonical push destination")?;
    Ok(root)
}

fn check_verdict_row(m: &Map<String, Value>, is_verdict: bool) -> Result<(), Refusal> {
    need(!m.get("prior_of").is_some_and(|x| !is_nonneg_int(x)), "invalid land list count")?;
    let (texts, nums): (&[&str], &[&str]) = if is_verdict { (&VERDICT_TEXT, &VERDICT_NUM) } else { (&COUNTER_TEXT, &COUNTER_NUM) };
    let ok_key = |k: &str| texts.contains(&k) || nums.contains(&k) || matches!(k, "rerun_by" | "rerun_mode" | "moved" | "prior" | "prior_of" | "zero_run")
        || if is_verdict { VERDICT_LIST.contains(&k) || VERDICT_FLAGS.contains(&k) } else { matches!(k, "job" | "clean_merge" | "job_ids") };
    need(m.keys().all(|k| ok_key(k)), if is_verdict { "unexpected land verdict metadata" } else { "unexpected prior land counter metadata" })?;
    need(!m.get("pair_scope").is_some_and(|v| !matches!(v.as_str(), Some("full" | "edges" | "off"))) && !m.get("keeper_audits_by").is_some_and(|v| !matches!(v.as_str(), Some("keeper" | "landed"))), "invalid land retry policy")?;
    need(!["keeper_audits", "keeper_red_recheck_skipped", "audit_cones", "main_debt"].iter().any(|k| m.get(*k).is_some_and(|v| !is_nonneg_int(v))), "invalid land audit count")?;
    need(!m.get("audit_cone_s").is_some_and(|v| !is_nonneg(v)), "invalid land audit time")?;
    for (k, v) in m {
        match k.as_str() {
            "prior_of" => {}
            "rerun_by" => {
                let rm = as_obj(v, "invalid land rerun class counts")?;
                need(rm.iter().all(|(rk, rv)| RERUN_CLASSES.contains(&rk.as_str()) && is_nonneg_int(rv)), "invalid land rerun class counts")?;
            }
            "rerun_mode" | "moved" => need(v.is_string(), "invalid land rerun text")?,
            "zero_run" => {
                let zm = as_obj(v, "invalid land zero-run answer")?;
                need(zm.keys().all(|zk| matches!(zk.as_str(), "case" | "answer" | "why" | "red_before"))
                    && ["case", "answer", "why"].iter().all(|zk| zm.get(*zk).is_some_and(Value::is_string))
                    && !zm.get("red_before").is_some_and(|x| !x.is_string()), "invalid land zero-run answer")?;
            }
            "prior" if is_verdict => {
                for item in v.as_array().ok_or_else(|| state("invalid prior land counters"))? {
                    if !item.is_string() { check_verdict_row(as_obj(item, "unexpected prior land counter metadata")?, false)?; }
                }
            }
            "prior" | "job_ids" => need(v.as_array().is_some_and(|a| a.iter().all(Value::is_string)), "invalid prior land counter list")?,
            "job" | "clean_merge" if !is_verdict => need(v.is_boolean(), "invalid prior land counter flag")?,
            ks if is_verdict && VERDICT_LIST.contains(&ks) => need(v.as_array().is_some_and(|a| a.iter().all(Value::is_string)), "invalid land verdict list")?,
            ks if is_verdict && VERDICT_FLAGS.contains(&ks) => need(v.is_boolean(), "invalid land verdict flag")?,
            ks if texts.contains(&ks) => need(v.is_null() || v.is_string(), if is_verdict { "invalid land verdict text" } else { "invalid prior land counter text" })?,
            ks if nums.contains(&ks) => need((!is_verdict && v.is_null()) || is_finite(v), if is_verdict { "invalid land verdict number" } else { "invalid prior land counter number" })?,
            _ => {}
        }
    }
    Ok(())
}

fn check_intent_doc(doc: &Value) -> Result<(), Refusal> {
    let m = as_obj(doc, "not a closed land intent")?;
    need(m.len() == 4 && ["v", "purpose", "actor", "push"].iter().all(|k| m.contains_key(*k)), "not a closed land intent")?;
    need(m["v"].as_i64() == Some(1) && m["purpose"].as_str() == Some("intent"), "wrong land intent purpose")?;
    let actor = as_obj(&m["actor"], "not a fixed actor reference")?;
    need(actor.len() == ACTOR_FIELDS.len() + 1 && ACTOR_FIELDS.iter().all(|k| actor.contains_key(*k)) && actor.contains_key("domain_id"), "not a fixed actor reference")?;
    need(actor.values().all(|v| v.as_str().is_some_and(|s| !s.is_empty())), "land intent needs a bound seat, session and incarnation")?;
    need(is_hex(actor["public_key_hex"].as_str().unwrap_or(""), 64), "invalid land public key")?;
    let push = as_obj(&m["push"], "not a finalized land push")?;
    need(push.len() == PUSH_FIELDS.len() && PUSH_FIELDS.iter().all(|k| push.contains_key(*k)), "not a finalized land push")?;
    need(push["tip"].as_str().is_some_and(is_sha), "invalid land tip")?;
    need(push["old"].is_null() || push["old"].as_str().is_some_and(is_sha), "invalid land base")?;
    need(push["remote"].as_str().is_some_and(|s| is_name(s, 128)) && push["seat"].as_str().is_some_and(|s| is_name(s, 128)), "invalid land remote or seat")?;
    let branch = push["branch"].as_str().ok_or_else(|| state("invalid land branch"))?;
    need(!branch.is_empty() && !branch.starts_with('-') && !branch.contains("..") && !branch.contains("@{") && !branch.chars().any(|c| matches!(c, '\\' | ' ' | '\n' | '\0')), "invalid land branch")?;
    let actor_name = actor["name"].as_str().unwrap_or("");
    need(push["seat"].as_str() == Some(actor_name) && matches!(push["via"].as_str(), Some("plain push" | "fleet land")), "land seat does not match signer")?;
    need(is_finite(&push["at"]), "invalid land intent time")?;
    let identity = as_obj(&push["identity"], "land attribution does not match signer")?;
    need(identity.get("seat").and_then(Value::as_str) == Some(actor_name), "land attribution does not match signer")?;
    need(identity.keys().all(|k| ID_FIELDS.contains(&k.as_str())), "unexpected land identity metadata")?;
    need(!identity.get("family").filter(|v| !v.is_null()).is_some_and(|f| !f.as_str().is_some_and(|s| is_name(s, 64))), "invalid land identity family")?;
    for (k, v) in identity {
        match k.as_str() {
            "field_sources" => need(v.as_object().is_some_and(|fs| !fs.is_empty() && fs.iter().all(|(fk, fv)| matches!(fk.as_str(), "provider" | "model" | "plan") && matches!(fv.as_str(), Some("proxy-config" | "launch-record")))), "invalid land identity field sources")?,
            "inferred" => need(v.is_boolean(), "invalid land identity value")?,
            "at" => need(is_finite(v), "invalid land identity value")?,
            _ => need(v.is_null() || v.is_string(), "invalid land identity value")?,
        }
    }
    let cost = as_obj(&push["cost"], "land intent needs final push-test cost and verdict")?;
    let verdict = cost.get("verdict").and_then(Value::as_object).ok_or_else(|| state("land intent needs final push-test cost and verdict"))?;
    need(cost.keys().all(|k| COST_FIELDS.contains(&k.as_str())), "unexpected land cost metadata")?;
    for (k, v) in cost {
        match k.as_str() {
            "audit_cone_hits" => need(is_nonneg_int(v), "invalid land cache hit count")?,
            "modules" | "test_s" | "wall_s" | "cpu_s" => need(is_nonneg(v), "invalid land cost measurement")?,
            "reused" => need(v.is_boolean(), "invalid land reuse flag")?,
            "jobs" => for j in v.as_array().ok_or_else(|| state("invalid land jobs"))? {
                need(j.as_object().is_some_and(|jm| jm.len() == 3 && jm.get("job").is_some_and(|x| x.is_null() || x.is_string()) && jm.get("queue_s").is_some_and(is_nonneg) && jm.get("run_s").is_some_and(is_nonneg)), "invalid land job measurement")?;
            },
            "fix_door" => crate::pushhook::custody::check_fix_door(v).map_err(|msg| state(&msg))?,
            _ => {}
        }
    }
    check_verdict_row(verdict, true)?;
    need(verdict.get("exit").is_some_and(|v| (v.as_i64().is_some() || v.as_u64().is_some()) && v.as_i64() == Some(0)), "rejected push cannot be signed as successful tests")?;
    need(canonical_intent(doc).len() <= MAX_WIRE_BYTES, "land intent exceeds wire bound")
}

fn verify_intent(envelope: &Value) -> Result<Value, Refusal> {
    let m = as_obj(envelope, "not a signed land intent")?;
    need(m.len() == 2 && m.contains_key("document") && m.contains_key("signature"), "not a signed land intent")?;
    check_intent_doc(&m["document"])?;
    let sig_raw = m["signature"].as_str().and_then(|s| hex_decode_lower(&s.to_ascii_lowercase())).ok_or_else(|| state("invalid land signature encoding"))?;
    let pub_raw = hex_decode_lower(m["document"]["actor"]["public_key_hex"].as_str().unwrap_or("")).ok_or_else(|| state("invalid land signature encoding"))?;
    let sig: [u8; 64] = sig_raw.try_into().map_err(|_| state("invalid land intent signature"))?;
    let pk: [u8; 32] = pub_raw.try_into().map_err(|_| state("invalid land intent signature"))?;
    need(ed25519_verify(&pk, &canonical_intent(&m["document"]), &sig), "invalid land intent signature")?;
    Ok(m["document"].clone())
}

/// What a caller is told when the live store refuses: the store's own code and sentence. Only a denial that names no
/// reason gets the general one.
fn unproved(err: Refusal) -> Refusal {
    if err.reason == "AUTH_DENIED" && err.detail.is_none() { auth_denied() } else { err }
}

/// Whether `row` holds `events.append` now. A store that did not read has denied nobody: its own code answers, and a
/// valid signer tries again.
fn authority(row: &Value, roster: &dyn Roster) -> Result<(), Refusal> {
    if let Some(key) = row["public_key_hex"].as_str() { roster.identity_by_key(key)?; }
    roster.authorize(row, CAPABILITY).map_err(unproved)
}

/// The identity `actor` names, as the live roster holds its key NOW: the same principal, project, repo, session,
/// incarnation, seat and name, with explicit authority. An actor kept in a record grants nothing by itself (gen3 landops
/// `_require_admission_actor` and `_signer`).
fn live_actor(actor: &Value, domain_id: &str, roster: &dyn Roster) -> Result<Value, Refusal> {
    if ["seat_id", "name"].iter().any(|k| actor[*k].as_str().is_none_or(str::is_empty)) { return Err(auth_denied()); }
    let live = roster.identity_by_key(actor["public_key_hex"].as_str().unwrap_or(""))?.ok_or_else(auth_denied)?;
    if actor_ref(&live, domain_id) != *actor { return Err(auth_denied()); }
    require_explicit_cap(&live)?;
    roster.authorize(&live, CAPABILITY).map_err(unproved)?;
    Ok(live)
}

/// Both the live observer and the live intent signer must belong to `domain_id` and the same project/repo scope,
/// be unrevoked in the roster now, and hold explicit `events.append` authority net of the live deny policy. No live
/// roster answers: refused (fail closed; an on-disk identities export is never authority).
/// Answers the signer's live row.
fn verify_signer(doc: &Value, observer: &Value, domain_id: &str, roster: &dyn Roster) -> Result<Value, Refusal> {
    let actor = &doc["actor"];
    if actor["domain_id"].as_str() != Some(domain_id)
        || actor["project_id"] != observer.get("project_id").cloned().unwrap_or(Value::Null)
        || actor["repo_id"] != observer.get("repo_id").cloned().unwrap_or(Value::Null)
    { return Err(auth_denied()); }
    require_explicit_cap(observer)?;
    authority(observer, roster)?;
    live_actor(actor, domain_id, roster)
}

fn observed(root: &Path, fleet_home: &Path, push: &Value, caller: &Value, domain_id: &str) -> Result<(PathBuf, Value), Refusal> {
    let (remote, branch, tip) = (push["remote"].as_str().unwrap_or(""), push["branch"].as_str().unwrap_or(""), push["tip"].as_str().unwrap_or(""));
    let tracking = format!("refs/remotes/{remote}/{branch}");
    need(super::git::run(root, &["check-ref-format", &tracking], GIT_TIMEOUT, &[]).ok(), "invalid land tracking reference")?;
    let rev = super::git::run(root, &["rev-parse", "--verify", &tracking], GIT_TIMEOUT, &[]);
    let current = rev.out.trim();
    need(rev.ok() && is_sha(current), "UNKNOWN: canonical tracking reference unavailable")?;
    let reached = super::git::run(root, &["merge-base", "--is-ancestor", tip, current], GIT_TIMEOUT, &[]).code;
    need(reached != 1, "push has not reached the canonical tracking reference")?;
    need(reached == 0, "UNKNOWN: canonical tracking reference ancestry unavailable")?;
    if let Some(old) = push["old"].as_str() {
        let held = super::git::run(root, &["merge-base", "--is-ancestor", tip, old], GIT_TIMEOUT, &[]).code;
        need(held != 0, "intent describes no new land")?;
        need(held == 1, "UNKNOWN: land base ancestry unavailable")?;
    }
    let cdir = super::git::run(root, &["rev-parse", "--path-format=absolute", "--git-common-dir"], GIT_TIMEOUT, &[]);
    need(cdir.ok() && !cdir.out.trim().is_empty(), "UNKNOWN: canonical git directory unavailable")?;
    let common = PathBuf::from(cdir.out.trim());
    need(branch == trunk_branch(&common, remote)? && super::git::run(root, &["remote", "get-url", "--", remote], GIT_TIMEOUT, &[]).ok(), "intent does not name a configured remote's canonical trunk")?;
    if tip != current {
        let owner = super::lander::train_root(root, fleet_home);
        let counter_common = super::lander::common_gitdir(&owner)
            .ok_or_else(|| state("UNKNOWN: canonical push counter unavailable"))?;
        let counter_path = counter_common.join("fleet-push-reuse.jsonl");
        let lost = match read_no_follow(&counter_path, COUNTER_TAIL_BYTES as u64, true) {
            Ok((raw, _)) => raw.split(|&b| b == b'\n').any(|l| {
                serde_json::from_slice::<Value>(l)
                    .ok()
                    .and_then(|v| v.get("prior").and_then(Value::as_array).cloned())
                    .is_some_and(|a| a.iter().any(|t| t.as_str() == Some(tip)))
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(_) => return Err(state("UNKNOWN: canonical push counter unavailable")),
        };
        need(!lost, "push lost the race; a later push carried it")?;
    }
    let now = UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).unwrap_or(0.0);
    Ok((common, json!({"ref": tracking, "sha": current, "at": now, "actor": actor_ref(caller, domain_id), "source": "canonical-tracking-ref"})))
}

fn admit_hook(common: &Path, signer_name: &str, envelope: &Value) -> Result<(), Refusal> {
    let push = &envelope["document"]["push"];
    let tip = push["tip"].as_str().unwrap_or("");
    let unavail = |tag: &str| state(&format!("UNKNOWN: canonical push hook record unavailable ({tag})"));
    let dir = HeldDirectory::open(&common.join("fleet-land-intents")).map_err(|_| unavail("OSError"))?;
    let file = dir.open_read(OsStr::new(&format!("{tip}.json"))).map_err(|_| unavail("FileNotFoundError"))?;
    let meta = file.metadata().map_err(|_| unavail("OSError"))?;
    let bound = (8 * MAX_WIRE_BYTES) as u64;
    if !meta.is_file() || meta.nlink() != 1 || meta.len() > bound { return Err(unavail("ValueError")); }
    let mut data = Vec::new();
    file.take(bound + 1).read_to_end(&mut data).map_err(|_| unavail("OSError"))?;
    if data.len() as u64 != meta.len() { return Err(unavail("ValueError")); }
    let intent = decode_strict(&data).map_err(|_| unavail("ValueError"))?;
    let imap = intent.as_object().filter(|m| m.get("tip").and_then(Value::as_str) == Some(tip)).ok_or_else(|| unavail("ValueError"))?;
    need(imap.get("seat").and_then(Value::as_str) == Some(signer_name), "canonical push hook recorded a different actor")?;
    let mut recorded = Map::new();
    for k in PUSH_FIELDS { recorded.insert(k.into(), imap.get(k).cloned().ok_or_else(|| state("UNKNOWN: incomplete canonical push hook record"))?); }
    need(canonical_json(&Value::Object(recorded)) == canonical_json(push) && canonical_json(imap.get("signed_intent").unwrap_or(&Value::Null)) == canonical_json(envelope), "signed claim does not match the canonical push hook record")
}

fn with_store<R>(fleet_home: &Path, name: &str, write: bool, f: impl FnOnce(&mut HashMap<String, Value>) -> Result<R, Refusal>) -> Result<R, Refusal> {
    let dir = fleet_home.join(".state").join("land-custody");
    std::fs::create_dir_all(&dir).map_err(io_err)?;
    let _lock = LockGuard::exclusive_until(&dir.join(format!("{name}.lock")), Instant::now() + LOCK_TIMEOUT, LOCK_POLL).map_err(io_err)?;
    let path = dir.join(format!("{name}.json"));
    let mut map: HashMap<String, Value> = match read_regular(&path) {
        Ok(raw) => serde_json::from_slice(&raw).map_err(|e| state(&format!("corrupt custody store: {e}")))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => HashMap::new(),
        Err(e) => return Err(io_err(e)),
    };
    let out = f(&mut map)?;
    if write { replace_atomic(&path, &serde_json::to_vec(&map).map_err(io_err)?, ReplaceOptions { mode: 0o600 }).map_err(io_err)?; }
    Ok(out)
}

/// The ledger, open for its one new line: a private regular file, never through a symlink.
fn open_ledger(path: &Path) -> Result<File, Refusal> {
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create(true).append(true).mode(0o600);
    let file = open_no_follow(path, &mut opts, true).map_err(io_err)?;
    let meta = file.metadata().map_err(io_err)?;
    need(meta.is_file() && meta.nlink() == 1, "land ledger is not a private regular file")?;
    Ok(file)
}

/// The row stands in the ledger and the disk did not confirm it: neither a success nor a clean failure.
fn unsynced(e: std::io::Error) -> Refusal {
    Refusal::with("land_custody_unsynced", format!("OSError: {e}; the land row was written but the disk did not confirm it, so it may or may not last. Settle the same signed intent again: it confirms that row and never writes a second one"))
}

/// `recheck` answers the signer's live row; a new row is written while the identity store is held on that signer's
/// authority, so no revoke commits between the last look and the write (gen3 settled inside one store transaction).
/// That hold stops every identity read in the process, so only the one bounded line is written inside it: the ledger is
/// opened before, and `sync` (the disk's confirmation) runs after. A row found from an earlier try is synced again
/// before it is answered, because that try may be the one whose sync failed.
#[allow(clippy::too_many_arguments)]
fn append_land_row(
    ledger_path: &Path,
    row: &Value,
    envelope: &Value,
    roster: &dyn Roster,
    recheck: impl FnOnce() -> Result<Value, Refusal>,
    admit: impl FnOnce() -> Result<(), Refusal>,
    sync: impl Fn(&File) -> std::io::Result<()>,
) -> Result<Value, Refusal> {
    let parent = ledger_path.parent().ok_or_else(|| state("invalid land ledger path"))?;
    need(!ledger_path.ancestors().skip(1).any(|a| std::fs::symlink_metadata(a).is_ok_and(|m| m.file_type().is_symlink())), "land ledger parent contains a symlink")?;
    std::fs::create_dir_all(parent).map_err(io_err)?;
    let _lock = LockGuard::exclusive_until(&parent.join("lands.jsonl.lock"), Instant::now() + LOCK_TIMEOUT, LOCK_POLL).map_err(io_err)?;
    let (row_id, wanted) = (row["id"].as_str().unwrap_or(""), canonical_json(envelope));
    let mut existing = None;
    match read_regular(ledger_path) {
        Ok(raw) => {
            need(raw.is_empty() || raw.ends_with(b"\n"), "land ledger has an unterminated tail; outcome UNKNOWN")?;
            for line in raw.split(|&b| b == b'\n').filter(|l| !l.is_empty()) {
                let parsed: Value = serde_json::from_slice(line).map_err(|_| state("land ledger contains invalid JSON; outcome UNKNOWN"))?;
                if parsed.get("id").and_then(Value::as_str) == Some(row_id) {
                    existing = Some(parsed);
                    break;
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(io_err(e)),
    }
    if let Some(parsed) = existing {
        recheck()?;
        need(canonical_json(parsed.get("custody").and_then(|c| c.get("intent")).unwrap_or(&Value::Null)) == wanted, "PAYLOAD_CONFLICT: push key already holds different signed intent bytes")?;
        sync(&open_ledger(ledger_path)?).map_err(unsynced)?;
        return Ok(parsed);
    }
    admit()?;
    let signer = recheck()?;
    let line = format!("{}\n", canonical_json(row));
    need(line.len() <= MAX_EVENT_BYTES, "land row exceeds the canonical ledger bound")?;
    let mut file = open_ledger(ledger_path)?;
    let mut written = Err(state("the land row was not written"));
    roster.with_authorized(&signer, CAPABILITY, &mut || written = file.write_all(line.as_bytes()).map_err(io_err)).map_err(unproved)?;
    written?;
    sync(&file).map_err(unsynced)?;
    Ok(row.clone())
}

pub(super) fn dispatch(fleet_home: &Path, fab_home: &Path, op: &str, req: &Map<String, Value>, caller: &Value, resolve: Option<&super::duty::RepoBinding>, roster: &dyn Roster) -> Result<Value, Refusal> {
    reject_bad_cap(caller)?;
    let domain_id = domain_id_of(fleet_home, roster);
    let (proj, repo) = (caller.get("project_id").and_then(Value::as_str).unwrap_or(""), caller.get("repo_id").and_then(Value::as_str).unwrap_or(""));
    match op {
        "land.admit" | "land.admission-check" => {
            let checking = op == "land.admission-check";
            let raw_ticket = req.get("ticket").ok_or_else(|| shape("ticket"))?;
            let ticket = check_ticket(raw_ticket, checking)?;
            andon_check(fleet_home, [ticket["tip"].as_str().unwrap_or("")]).map_err(|(why, _)| state(&why))?;
            admission_target(bound_root(caller, resolve)?, &ticket)?;
            require_explicit_cap(caller)?;
            authority(caller, roster)?;
            if checking {
                let adm = raw_ticket["admission"].as_str().unwrap_or("");
                with_store(fleet_home, "admissions", false, |recs| {
                    let rec = recs.values().find(|r| r.get("project_id").and_then(Value::as_str) == Some(proj) && r.get("repo_id").and_then(Value::as_str) == Some(repo) && r.get("op_id").and_then(Value::as_str) == Some(adm)).ok_or_else(|| Refusal::new("RECEIPT_NOT_FOUND"))?;
                    need(rec.get("attempt").and_then(Value::as_str) == ticket["attempt"].as_str() && canonical_json(&rec["binding"]["ticket"]) == canonical_json(&Value::Object(ticket.clone())), "land admission does not bind this exact ticket")?;
                    let a = &rec["binding"]["actor"];
                    if a["domain_id"].as_str() != Some(domain_id.as_str()) || a["project_id"].as_str() != Some(proj) || a["repo_id"].as_str() != Some(repo) || a["principal_id"] != rec["principal_id"] || a["seat_id"].as_str().is_none_or(str::is_empty) || a["name"].as_str().is_none_or(str::is_empty) { return Err(auth_denied()); }
                    // The checker's own authority says nothing of the seat that was admitted: a record outlives a revoke.
                    live_actor(a, &domain_id, roster)?;
                    Ok(json!({"actor": a["name"], "admission": adm}))
                })
            } else {
                let actor = actor_ref(caller, &domain_id);
                live_actor(&actor, &domain_id, roster)?;
                let (attempt, binding) = (ticket["attempt"].as_str().unwrap_or(""), json!({"actor": actor, "ticket": Value::Object(ticket.clone())}));
                let hash = sha256_hex(canonical_json(&binding).as_bytes());
                let slot = format!("{proj}\0{repo}\0{attempt}");
                with_store(fleet_home, "admissions", true, |recs| {
                    if let Some(prev) = recs.get(&slot) {
                        if prev.get("payload_hash").and_then(Value::as_str) != Some(hash.as_str()) { return Err(Refusal::new("PAYLOAD_CONFLICT")); }
                        return Ok(json!({"actor": prev["binding"]["actor"]["name"], "admission": prev["op_id"]}));
                    }
                    let op_id = new_uuid()?;
                    recs.insert(slot, json!({"op_id": op_id, "namespace": ADMIT_NS, "project_id": proj, "repo_id": repo, "principal_id": actor["principal_id"], "attempt": attempt, "payload_hash": hash, "binding": binding}));
                    Ok(json!({"actor": actor["name"], "admission": op_id}))
                })
            }
        }
        "land.prepare" => {
            let push = req.get("push").ok_or_else(|| shape("push"))?;
            bound_root(caller, resolve)?;
            require_explicit_cap(caller)?;
            authority(caller, roster)?;
            let doc = json!({"v": 1, "purpose": "intent", "actor": actor_ref(caller, &domain_id), "push": push});
            check_intent_doc(&doc)?;
            Ok(json!({"document": doc, "sign_hex": hex_encode(&canonical_intent(&doc))}))
        }
        "land.settle" => {
            let envelope = req.get("intent").ok_or_else(|| shape("intent"))?;
            let doc = verify_intent(envelope)?;
            verify_signer(&doc, caller, &domain_id, roster)?;
            let root = bound_root(caller, resolve)?;
            let push = &doc["push"];
            let (common, observation) = observed(&root, fleet_home, push, caller, &domain_id)?;
            let tip = push["tip"].as_str().unwrap_or("");
            let key = format!("push-{tip}");
            let row_cand = json!({
                "id": key, "kind": "push", "sha": tip, "tip": tip, "trunk": push["old"], "remote": push["remote"],
                "ref": format!("refs/heads/{}", push["branch"].as_str().unwrap_or("")), "by": push["seat"], "via": push["via"],
                "ts": push["at"], "gen": 3, "identity": push["identity"], "range": {"base": push["old"], "head": tip},
                "tests": push["cost"]["verdict"], "cost": push["cost"], "custody": {"intent": envelope, "observation": observation},
            });
            let (hash, slot) = (sha256_hex(canonical_json(envelope).as_bytes()), format!("{proj}\0{repo}\0{key}"));
            with_store(fleet_home, "settlements", true, |recs| {
                if let Some(prev) = recs.get(&slot) {
                    verify_signer(&doc, caller, &domain_id, roster)?;
                    if prev.get("payload_hash").and_then(Value::as_str) != Some(hash.as_str()) { return Err(Refusal::new("PAYLOAD_CONFLICT")); }
                    let row: Value = serde_json::from_str(prev["result"]["row_json"].as_str().unwrap_or("{}")).map_err(io_err)?;
                    return Ok(json!({"row": row, "receipt": prev}));
                }
                let ledger = super::lander::state_dir_path(fab_home, fleet_home, &root).join("lands.jsonl");
                let row = append_land_row(
                    &ledger,
                    &row_cand,
                    envelope,
                    roster,
                    || verify_signer(&doc, caller, &domain_id, roster),
                    || admit_hook(&common, doc["actor"]["name"].as_str().unwrap_or(""), envelope),
                    File::sync_all,
                )?;
                let receipt = json!({"op_id": new_uuid()?, "namespace": SETTLE_NS, "key": key, "verb": CAPABILITY, "project_id": proj, "repo_id": repo, "principal_id": caller.get("principal_id").cloned().unwrap_or(Value::Null), "payload_hash": hash, "result": {"row_json": canonical_json(&row)}});
                recs.insert(slot, receipt.clone());
                Ok(json!({"row": row, "receipt": receipt}))
            })
        }
        _ => Err(Refusal::new("unsupported_operation")),
    }
}

#[cfg(test)]
mod hardening_w4_tests {
    use super::*;

    #[test]
    fn is_name_rejects_dot_traversal_and_leading_dash() {
        assert!(is_name("origin", 128));
        assert!(is_name("fleet-rebuild-neon", 128));
        assert!(is_name("my.remote_1", 128));
        for bad in [".", "..", "-v", "--all", "--upload-pack"] {
            assert!(!is_name(bad, 128), "is_name must reject {bad:?}");
        }
    }

    #[test]
    fn trunk_branch_rejects_traversal_remote_name() {
        let dir = std::env::temp_dir().join(format!(
            "fleetd-gates-w4-custody-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let refs_dir = dir.join("refs");
        std::fs::create_dir_all(refs_dir.join("remotes")).expect("mkdir");
        std::fs::write(refs_dir.join("HEAD"), "ref: refs/remotes/../pwned\n").expect("write");
        let res = trunk_branch(&dir, "..");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(res.is_err(), "trunk_branch must refuse traversal remote '..', got {res:?}");
    }

    #[test]
    fn andon_check_fails_closed_on_symlink_malformed_non_object_and_missing_id() {
        let dir = std::env::temp_dir().join(format!(
            "fleetd-gates-andon-failclosed-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let inc = dir.join("andon-incident.json");
        let fix = "a".repeat(40);
        let feat = "b".repeat(40);
        let tips = [fix.as_str(), feat.as_str()];

        // Absent incident file, valid inactive, and valid non-core stay clear.
        assert!(andon_check(&dir, tips).is_ok());
        std::fs::write(&inc, r#"{"active":false,"system":"core","id":"inc-0"}"#).unwrap();
        assert!(andon_check(&dir, tips).is_ok());
        std::fs::write(&inc, r#"{"active":true,"system":"other","id":"inc-0"}"#).unwrap();
        assert!(andon_check(&dir, tips).is_ok());

        // Symlink to an inactive file and dangling symlink must both fail closed.
        let target = dir.join("real-inactive.json");
        std::fs::write(&target, r#"{"active":false,"system":"core","id":"inc-0"}"#).unwrap();
        std::fs::remove_file(&inc).unwrap();
        std::os::unix::fs::symlink(&target, &inc).unwrap();
        let (why, paused) = andon_check(&dir, tips).expect_err("symlink must fail closed");
        assert!(why.contains("unreadable or symlink"), "{why}");
        assert_eq!(paused, vec![fix.as_str(), feat.as_str()]);
        std::fs::remove_file(&target).unwrap();
        let (why, paused) = andon_check(&dir, tips).expect_err("dangling symlink must fail closed");
        assert!(why.contains("unreadable or symlink"), "{why}");
        assert_eq!(paused, vec![fix.as_str(), feat.as_str()]);
        std::fs::remove_file(&inc).unwrap();

        // Directory at andon-incident.json must fail closed.
        std::fs::create_dir(&inc).unwrap();
        let (why, paused) = andon_check(&dir, tips).expect_err("directory must fail closed");
        assert!(why.contains("unreadable or symlink"), "{why}");
        assert_eq!(paused, vec![fix.as_str(), feat.as_str()]);
        std::fs::remove_dir(&inc).unwrap();

        // Truncated/malformed JSON, non-object JSON, non-bool active, and non-array fix_ids must fail closed.
        for bad in [
            r#"{"active":true,"#,
            r#"[]"#,
            r#""string""#,
            r#"true"#,
            r#"null"#,
            r#"{"active":"true","system":"core","id":"inc-1"}"#,
            r#"{"active":true,"system":123,"id":"inc-1"}"#,
            r#"{"active":true,"system":"core","id":"inc-1","fix_ids":"bad"}"#,
        ] {
            std::fs::write(&inc, bad).unwrap();
            let Err((why, paused)) = andon_check(&dir, tips) else {
                panic!("malformed case must fail closed: {bad}");
            };
            assert!(why.contains("malformed"), "case {bad}: {why}");
            assert_eq!(paused, vec![fix.as_str(), feat.as_str()], "case {bad}");
        }

        // Active core incident missing or empty id must fail closed.
        for bad in [
            r#"{"active":true,"system":"core"}"#,
            r#"{"active":true,"system":"core","id":""}"#,
            r#"{"active":true,"system":"core","id":123}"#,
        ] {
            std::fs::write(&inc, bad).unwrap();
            let Err((why, paused)) = andon_check(&dir, tips) else {
                panic!("missing-id case must fail closed: {bad}");
            };
            assert!(why.contains("missing id"), "case {bad}: {why}");
            assert_eq!(paused, vec![fix.as_str(), feat.as_str()], "case {bad}");
        }

        // Empty tips input on fail-closed or active incident still returns non-empty paused marker.
        let (_, paused) = andon_check(&dir, std::iter::empty::<&str>())
            .expect_err("empty tips on missing-id incident must fail closed");
        assert!(!paused.is_empty());

        // Active core incident with valid id pauses feature but allows named fix.
        std::fs::write(
            &inc,
            json!({"active": true, "system": "core", "id": "inc-ok", "fix_ids": [&fix[..20]]}).to_string(),
        )
        .unwrap();
        assert!(andon_check(&dir, [fix.as_str()]).is_ok());
        let (why, paused) = andon_check(&dir, tips).expect_err("mixed batch must pause feature");
        assert!(why.contains("inc-ok"), "{why}");
        assert_eq!(paused, vec![feat.as_str()]);
        let (_, paused) = andon_check(&dir, std::iter::empty::<&str>())
            .expect_err("empty tips on active incident must fail closed");
        assert!(!paused.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod audit14_crypto_teeth {
    use super::*;

    fn observer(name: &str, pk: &str) -> Value {
        json!({
            "name": name,
            "seat_id": format!("seat-{name}"),
            "principal_id": format!("principal-{name}"),
            "public_key_hex": pk,
            "project_id": "proj-1",
            "repo_id": "repo-1",
            "session_id": format!("sess-{name}"),
            "incarnation_id": format!("inc-{name}"),
        })
    }

    struct MapRoster {
        rows: HashMap<String, Value>,
        revoked_keys: HashSet<String>,
        domain: Option<String>,
    }

    impl Roster for MapRoster {
        fn known(&self, name: &str) -> Option<bool> {
            Some(self.rows.values().any(|r| r.get("name").and_then(Value::as_str) == Some(name)))
        }
        fn authorize(&self, caller: &Value, capability: &str) -> Result<(), Refusal> {
            let pk = caller.get("public_key_hex").and_then(Value::as_str).ok_or_else(auth_denied)?;
            if self.revoked_keys.contains(pk) { return Err(auth_denied()); }
            let row = self.rows.get(pk).ok_or_else(auth_denied)?;
            let caps = row.get("capabilities").and_then(Value::as_array).ok_or_else(auth_denied)?;
            if !caps.iter().any(|c| c.as_str() == Some(capability)) { return Err(auth_denied()); }
            Ok(())
        }
        fn identity_by_key(&self, public_key_hex: &str) -> Result<Option<Value>, Refusal> {
            if self.revoked_keys.contains(public_key_hex) { return Ok(None); }
            Ok(self.rows.get(public_key_hex).cloned())
        }
        fn domain_id(&self) -> Option<String> { self.domain.clone() }
    }

    struct EmptyRoster;
    impl Roster for EmptyRoster { fn known(&self, _: &str) -> Option<bool> { None } }

    #[test]
    fn verify_signer_fails_closed_without_live_roster_and_rejects_omitted_caps() {
        let mut obs = observer("attacker", &"aa".repeat(32));
        obs["capabilities"] = json!(["events.append"]);
        let mut victim = observer("victim", &"bb".repeat(32));
        victim["capabilities"] = json!(["events.append"]);
        let forged_doc = json!({"actor": actor_ref(&victim, "dom-1")});
        assert!(verify_signer(&forged_doc, &obs, "dom-1", &EmptyRoster).is_err(), "no live roster must refuse forged actor");
        let self_doc = json!({"actor": actor_ref(&obs, "dom-1")});
        assert!(verify_signer(&self_doc, &obs, "dom-1", &EmptyRoster).is_err(), "no live roster must fail closed even for self");
        assert!(require_explicit_cap(&json!({"capabilities": "none"})).is_err());
        assert!(require_explicit_cap(&json!({"name": "seat-a"})).is_err());
        let obs_no_caps = observer("seat-a", &"cc".repeat(32));
        let roster = MapRoster {
            rows: HashMap::from([("cc".repeat(32), obs_no_caps.clone())]),
            revoked_keys: HashSet::new(),
            domain: Some("dom-1".into()),
        };
        let doc = json!({"actor": actor_ref(&obs_no_caps, "dom-1")});
        assert!(verify_signer(&doc, &obs_no_caps, "dom-1", &roster).is_err(), "omitted capabilities must refuse");
    }

    #[test]
    fn verify_signer_refuses_revoked_signer_and_forged_identity_against_live_roster() {
        let pk_a = "aa".repeat(32);
        let pk_b = "bb".repeat(32);
        let mut obs = observer("seat-a", &pk_a);
        obs["capabilities"] = json!(["events.append"]);
        let mut signer = observer("seat-b", &pk_b);
        signer["capabilities"] = json!(["events.append"]);
        let doc = json!({"actor": actor_ref(&signer, "dom-1")});
        let live = MapRoster {
            rows: HashMap::from([(pk_a.clone(), obs.clone()), (pk_b.clone(), signer.clone())]),
            revoked_keys: HashSet::new(),
            domain: Some("dom-1".into()),
        };
        assert!(verify_signer(&doc, &obs, "dom-1", &live).is_ok(), "live unrevoked distinct signer must pass");
        let revoked = MapRoster {
            rows: HashMap::from([(pk_a.clone(), obs.clone()), (pk_b.clone(), signer.clone())]),
            revoked_keys: HashSet::from([pk_b.clone()]),
            domain: Some("dom-1".into()),
        };
        assert!(verify_signer(&doc, &obs, "dom-1", &revoked).is_err(), "revoked signer must be refused");
        let mut forged = doc.clone();
        forged["actor"]["name"] = json!("seat-impostor");
        assert!(verify_signer(&forged, &obs, "dom-1", &live).is_err(), "forged signer name must be refused");
    }

    #[test]
    fn domain_id_comes_from_roster_never_caller() {
        let dir = std::env::temp_dir().join(format!("fleetd-custody-domain-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("_global")).unwrap();
        std::fs::write(dir.join("_global/domain.json"), r#"{"domain_id":"stale-file-domain"}"#).unwrap();
        let roster = MapRoster { rows: HashMap::new(), revoked_keys: HashSet::new(), domain: Some("store-auth-domain".into()) };
        assert_eq!(domain_id_of(&dir, &roster), "store-auth-domain");
        assert_eq!(domain_id_of(&dir, &EmptyRoster), "stale-file-domain");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn settle_rechecks_revocation_after_the_precheck_and_before_append() {
        use fleetd_infra::crypto::{ed25519_public_key, ed25519_sign};
        use std::process::Command;
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct RevokeAfterPrecheck { row: Value, domain: String, auth_calls: AtomicUsize }
        impl Roster for RevokeAfterPrecheck {
            fn known(&self, name: &str) -> Option<bool> { Some(self.row.get("name").and_then(Value::as_str) == Some(name)) }
            fn authorize(&self, caller: &Value, capability: &str) -> Result<(), Refusal> {
                if self.auth_calls.fetch_add(1, Ordering::SeqCst) >= 2 { return Err(auth_denied()); }
                if caller.get("public_key_hex") == self.row.get("public_key_hex") && capability == CAPABILITY { Ok(()) } else { Err(auth_denied()) }
            }
            fn with_authorized(&self, caller: &Value, capability: &str, publish: &mut dyn FnMut()) -> Result<(), Refusal> {
                self.authorize(caller, capability)?;
                publish();
                Ok(())
            }
            fn identity_by_key(&self, pk: &str) -> Result<Option<Value>, Refusal> {
                Ok((self.row.get("public_key_hex").and_then(Value::as_str) == Some(pk)).then(|| self.row.clone()))
            }
            fn domain_id(&self) -> Option<String> { Some(self.domain.clone()) }
        }
        let git = |dir: &Path, args: &[&str]| -> String {
            let out = Command::new("git").current_dir(dir).env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_AUTHOR_NAME", "t").env("GIT_AUTHOR_EMAIL", "t@t").env("GIT_COMMITTER_NAME", "t").env("GIT_COMMITTER_EMAIL", "t@t")
                .args(args).output().expect("git");
            assert!(out.status.success(), "git {args:?}");
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        let dir = std::env::temp_dir().join(format!("fleetd-custody-revoke-{}-{}", std::process::id(), random_bytes::<4>().map(|b| hex_encode(&b)).unwrap_or_default()));
        let _ = std::fs::remove_dir_all(&dir);
        let (fleet, fab, bare, checkout) = (dir.join("fleet"), dir.join("fab"), dir.join("origin.git"), dir.join("repo"));
        std::fs::create_dir_all(fleet.join("_global")).unwrap();
        std::fs::create_dir_all(&fab).unwrap();
        std::fs::create_dir_all(&bare).unwrap();
        git(&bare, &["init", "--bare", "-b", "main"]);
        git(&dir, &["clone", bare.to_str().unwrap(), checkout.to_str().unwrap()]);
        git(&checkout, &["checkout", "-B", "main"]);
        std::fs::write(checkout.join("a.txt"), "1\n").unwrap();
        git(&checkout, &["add", "a.txt"]);
        git(&checkout, &["commit", "-m", "init"]);
        let old_sha = git(&checkout, &["rev-parse", "HEAD"]);
        git(&checkout, &["push", "-u", "origin", "main"]);
        std::fs::write(checkout.join("b.txt"), "2\n").unwrap();
        git(&checkout, &["add", "b.txt"]);
        git(&checkout, &["commit", "-m", "second"]);
        let tip_sha = git(&checkout, &["rev-parse", "HEAD"]);
        git(&checkout, &["push", "origin", "main"]);
        let canon = std::fs::canonicalize(&checkout).unwrap();
        let seed = [33u8; 32];
        let pk = hex_encode(&ed25519_public_key(&seed));
        let mut caller = observer("seat-a", &pk);
        caller["capabilities"] = json!(["events.append"]);
        let roster = RevokeAfterPrecheck { row: caller.clone(), domain: "store-auth-domain".into(), auth_calls: AtomicUsize::new(0) };
        let domain_id = domain_id_of(&fleet, &roster);
        assert_eq!(domain_id, "store-auth-domain");
        let push = json!({
            "tip": tip_sha, "old": old_sha, "remote": "origin", "branch": "main",
            "seat": "seat-a", "via": "fleet land", "at": 1700000000,
            "identity": { "seat": "seat-a" },
            "cost": { "verdict": { "exit": 0 } }
        });
        let doc = json!({"v": 1, "purpose": "intent", "actor": actor_ref(&caller, &domain_id), "push": push});
        let env = json!({"document": doc, "signature": hex_encode(&ed25519_sign(&seed, &canonical_intent(&doc)))});
        let common = PathBuf::from(git(&checkout, &["rev-parse", "--path-format=absolute", "--git-common-dir"]));
        let intents = common.join("fleet-land-intents");
        std::fs::create_dir_all(&intents).unwrap();
        let mut hook = push.as_object().unwrap().clone();
        hook.insert("signed_intent".into(), env.clone());
        std::fs::write(intents.join(format!("{tip_sha}.json")), canonical_json(&Value::Object(hook))).unwrap();
        let mut req = Map::new();
        req.insert("intent".into(), env);
        let canon_for_resolve = canon.clone();
        let resolve = move |p: &str, r: &str| -> Result<Option<PathBuf>, Refusal> { Ok((p == "proj-1" && r == "repo-1").then(|| canon_for_resolve.clone())) };
        let err = dispatch(&fleet, &fab, "land.settle", &req, &caller, Some(&resolve), &roster).unwrap_err();
        assert_eq!(err.reason, "AUTH_DENIED", "revocation after the precheck must refuse before append: {err:?}");
        assert!(roster.auth_calls.load(Ordering::SeqCst) >= 3, "settle must recheck revocation inside the pre-append gate");
        let ledger = super::super::lander::state_dir_path(&fab, &fleet, &canon).join("lands.jsonl");
        assert!(!ledger.exists(), "refused settlement must not create lands.jsonl");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// One identity behind one lock, held for the whole of a publish, as the front's identity store is.
    struct OneLock(std::sync::Mutex<Value>);
    impl Roster for OneLock {
        fn known(&self, _: &str) -> Option<bool> { Some(true) }
        fn with_authorized(&self, _: &Value, _: &str, publish: &mut dyn FnMut()) -> Result<(), Refusal> {
            let _held = self.0.lock().unwrap();
            publish();
            Ok(())
        }
        fn identity_by_key(&self, _: &str) -> Result<Option<Value>, Refusal> { Ok(Some(self.0.lock().unwrap().clone())) }
    }

    /// TOOTH: the row's sync ran inside the identity store's lock, which has no timeout, so one slow disk stopped every
    /// identity read in the process.
    #[test]
    fn a_disk_that_does_not_answer_stops_no_identity_read() {
        use std::sync::{mpsc::channel, Arc, Mutex};
        let wait = Duration::from_secs(20);
        let dir = std::env::temp_dir().join(format!("fleetd-custody-slow-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (ledger, roster) = (dir.join("lands.jsonl"), Arc::new(OneLock(Mutex::new(json!({"name": "seat-a"})))));
        let ((at_sync, synced), (answer, disk), (said, heard)) = (channel(), channel(), channel());
        let settle = std::thread::spawn({
            let (ledger, roster) = (ledger.clone(), Arc::clone(&roster));
            move || {
                let envelope = json!({"n": 1});
                append_land_row(&ledger, &json!({"id": "push-1", "custody": {"intent": envelope}}), &envelope, &*roster,
                    || Ok(json!({"name": "seat-a"})), || Ok(()),
                    |_: &File| { at_sync.send(()).unwrap(); disk.recv_timeout(wait * 2).map_err(std::io::Error::other) })
            }
        });
        synced.recv_timeout(wait).expect("the settle reaches the disk");
        std::thread::spawn(move || said.send(roster.identity_by_key("k").unwrap()));
        assert!(heard.recv_timeout(Duration::from_secs(5)).expect("another identity read answers while the disk does not").is_some());
        answer.send(()).unwrap();
        settle.join().unwrap().expect("and the row settles once the disk answers");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_row_the_disk_did_not_confirm_is_said_so_and_the_same_intent_never_writes_a_second() {
        let dir = std::env::temp_dir().join(format!("fleetd-custody-unsynced-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (ledger, roster) = (dir.join("lands.jsonl"), OneLock(std::sync::Mutex::new(json!({"name": "seat-a"}))));
        let syncs = std::cell::Cell::new(0);
        let settle = |n: u64, disk_ok: bool| {
            let envelope = json!({"n": n});
            append_land_row(&ledger, &json!({"id": "push-1", "custody": {"intent": envelope}}), &envelope, &roster,
                || Ok(json!({"name": "seat-a"})), || Ok(()),
                |_: &File| { syncs.set(syncs.get() + 1); if disk_ok { Ok(()) } else { Err(std::io::Error::other("no answer")) } })
        };
        let rows = || std::fs::read_to_string(&ledger).unwrap().lines().count();
        for tries in 1..=2 {
            let err = settle(1, false).unwrap_err();
            assert_eq!((err.reason, rows(), syncs.get()), ("land_custody_unsynced", 1, tries), "{err:?}");
        }
        settle(1, true).expect("asked again, the row it already wrote is confirmed and answered");
        assert_eq!((rows(), syncs.get()), (1, 3));
        assert!(settle(2, true).unwrap_err().detail.unwrap().contains("PAYLOAD_CONFLICT"), "another intent for that push is refused");
        assert_eq!(rows(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn andon_check_refuses_missing_active_field() {
        let dir = std::env::temp_dir().join(format!("fleetd-andon-missing-active-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("andon-incident.json"), r#"{"system":"core","id":"inc-1","fix_ids":[]}"#).unwrap();
        let (why, _) = andon_check(&dir, ["a".repeat(40).as_str()]).expect_err("missing active must fail closed");
        assert!(why.contains("malformed"), "{why}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
