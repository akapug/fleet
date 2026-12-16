//! Ported `fleet land check` guards (gen3 `land/landcheck.py`, `land/scalebar.py`,
//! `land/pushhook/leasefence.py`, `land/revert_memory.py`, `land/lander.py` `qualify_evidence`,
//! `land/pushhook/landmerge.py` `losses_for_tip`, `land/pushhook/pushtests.py`
//! `declared_gate` / `catalog_preflight` / selection, and read-only pre-push export scan).

use super::super::git::{self, is_oid, short, Repo};
use super::super::pushhook::export::{self, ExportLists};
use super::super::pushhook::reach::FactsCache;
use super::super::pushtests;
use super::{common_gitdir, config_values, override_doc, project_root, refusal, Lander, Stop};
use fleetd_infra::crypto::{ed25519_verify, hex_decode_lower, sha256_hex};
use fleetd_infra::fs::read_regular;
use fleetd_infra::json::{decode_strict, encode_compact_sorted};
use serde_json::{json, Map, Value};
use std::collections::{BTreeSet, HashSet};
use std::io::ErrorKind;
use std::path::{Component, Path};
use std::time::Duration;

const SCALE_BAR: &str = "staging/scale-bar.json";
const GATE_FILE: &str = "gate.json";
const CATALOG_LAW: &str = "fleetd/settings_catalog.py";
const PREFLIGHT_KEY: &str = "push.preflight_smoke";
const REVERT_OVERRIDE: &str = "FLEET_REVERT_TREE_OVERRIDE";
const RECEIPT_DOMAIN: &[u8] = b"FLEET-JUDGE-RECEIPT-V1:";
const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
const UNREAD_OUT: &str = "way out: `git fetch origin main` so the trunk this push replaces is readable here, then push again";
const GUARD_MODULES: [&str; 3] = [
    "tests.test_export_manifest",
    "tests.test_calendar_coverage",
    "tests.fleetd.test_bones_goal",
];
const STEERING_WORDS: [&str; 42] = [
    "enforce", "grant", "capab", "permission", "identity", "integrator", "role", "admin", "owner",
    "cred", "auth", "key_dir", "exe", "pane_host", "env_value", "reserved", "bind", "_url",
    "client_root", "judge.", "door", "outward", "public", "trunk", "land", "push", "forge",
    "remote", "host", "agree", "review", "meld", "bypass", "exempt", "gate", "fence", "allow",
    "deny", "trust", "expos", "secret", "token",
];

pub(super) struct RevertRow {
    pub patch_id: String,
    pub reverted_sha: String,
    pub reverted_tree: Option<String>,
    pub convicting_tests: Vec<String>,
}

pub(super) enum LeaseOutcome {
    Pass,
    Unknown(String),
    Refuse(Stop),
}

pub(super) enum PreflightOutcome {
    Pass,
    NotRun(String),
    Refuse(Stop),
}

pub(super) struct SelectedOutcome {
    pub modules: Vec<String>,
    pub touched: Vec<String>,
    pub guards: Vec<String>,
}

fn safe_rel_path(path: &str) -> bool {
    !path.is_empty() && !path.starts_with('/') && Path::new(path).components().all(|c| matches!(c, Component::Normal(_)))
}

fn is_hex(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn is_oid_or_sha256(s: &str) -> bool {
    is_hex(s, 40) || is_hex(s, 64)
}

fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

// --------------------------------------------------------------------------- 1. scale-bar pins

/// gen3 `land/scalebar.py unpinned` + `land/lander.py pin_stale`.
pub(super) fn check_pin_stale(top: &Path, changed: &HashSet<String>) -> Result<(), Stop> {
    let raw = read_regular(&top.join(SCALE_BAR)).map_err(|e| Stop::new("pin", format!("{SCALE_BAR} did not read: {e}")))?;
    let doc: Value = fleetd_infra::json::decode(&raw).map_err(|e| Stop::new("pin", format!("{SCALE_BAR} is not valid JSON: {e}")))?;
    let Some(legs) = doc.get("legs").and_then(Value::as_object) else { return Ok(()) };
    let mut keys: Vec<&String> = legs.keys().collect();
    keys.sort();
    let mut stale: Vec<(String, String)> = Vec::new();
    for key in keys {
        let Some(evs) = legs.get(key).and_then(|l| l.get("evidence")).and_then(Value::as_array) else { continue };
        for ev in evs {
            let (Some(path), Some(pin)) = (
                ev.get("path").and_then(Value::as_str).filter(|s| !s.is_empty()),
                ev.get("sha256").and_then(Value::as_str).filter(|s| !s.is_empty()),
            ) else { continue };
            if !changed.contains(path) { continue; }
            let ok = safe_rel_path(path) && match read_regular(&top.join(path)) {
                Ok(b) => sha256_hex(&b) == pin,
                Err(_) => false,
            };
            if !ok { stale.push((path.to_owned(), pin.to_owned())); }
        }
    }
    if stale.is_empty() { return Ok(()); }
    let paths: Vec<&str> = stale.iter().map(|(p, _)| p.as_str()).collect();
    let pins: Vec<String> = stale.iter().map(|(p, pin)| format!("{pin} ({p})")).collect();
    Err(Stop::new("pin", format!(
        "REFUSED: PIN STALE, this land moved {} and did not update its digest in {SCALE_BAR}; the pin still names {}. Re-pin it from the tree that will be pushed: python3 -c \"from land import scalebar; scalebar.repin('.', 'origin/main')\"",
        paths.join(", "), pins.join(", ")
    )))
}

// --------------------------------------------------------------------------- 2. lease fence

/// (holder, session) of the live grant on lane `bare` in the custody `book`, the one `fab work claim` writes (gen3
/// leasefence.py `live_claim`); Ok(None) when no live grant names it, Err when the book does not read.
fn live_claim_holder(where_: &Path, bare: &str, book: Result<std::path::PathBuf, String>) -> Result<Option<(String, Option<String>)>, String> {
    let unread = |why: String| format!("the claims ledger did not read ({why})");
    let raw = match read_regular(&book.map_err(unread)?) {
        Ok(b) => b,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(unread(e.to_string())),
    };
    let doc: Map<String, Value> = fleetd_infra::json::decode(&raw).map_err(|e| unread(format!("claim state is unreadable: {e}")))?;
    let repo = project_root(where_).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let Some(row) = doc.get(&format!("worktree:{repo}:{bare}")).filter(|row| fleetd_infra::claimsbook::live(row, super::now())) else { return Ok(None) };
    let word = |key: &str| row.get(key).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
    Ok(word("holder").map(|holder| (holder, word("session"))))
}

/// gen3 `land/pushhook/leasefence.py foreign_paths` + `land/lander.py _lease_check`.
pub(super) fn check_lease(where_: &Path, top: &Path, lane: &str, mb: &str, tip: &str, book: Result<std::path::PathBuf, String>, timeout: Duration) -> LeaseOutcome {
    let Some(common) = common_gitdir(top) else { return LeaseOutcome::Unknown("UNKNOWN, no common git dir".into()) };
    let bare = lane.strip_prefix("refs/heads/").unwrap_or(lane);
    let bare = bare.strip_prefix("lane/").unwrap_or(bare);
    let cfg_holder = config_values(&common.join("config"), &format!("branch.lane/{bare}.fabLeaseHolder")).into_iter().last().filter(|s| !s.is_empty());
    let (live_holder, session) = match live_claim_holder(where_, bare, book) {
        Ok(Some((h, s))) => (Some(h), s),
        Ok(None) => (None, None),
        Err(why) => return LeaseOutcome::Unknown(format!("UNKNOWN: {why}")),
    };
    let Some(holder) = live_holder.or(cfg_holder) else { return LeaseOutcome::Pass };
    let ran = git::run(where_, &["log", "--no-merges", "--format=%H%x00%(trailers:key=Fleet-Seat,valueonly)%x00", &format!("{mb}..{tip}")], timeout, &[]);
    if !ran.ok() { return LeaseOutcome::Unknown(format!("UNKNOWN: git log failed: {}", ran.said(400))); }
    let parts: Vec<&str> = ran.out.split('\0').collect();
    let mut foreign: Vec<(String, String)> = Vec::new();
    for [sha, trailers] in parts.as_chunks::<2>().0 {
        let sha = sha.trim();
        if !is_oid(sha) { continue; }
        if let Some(seat) = trailers.lines().map(str::trim).find(|s| !s.is_empty() && *s != holder) {
            foreign.push((sha.to_owned(), seat.to_owned()));
        }
    }
    if foreign.is_empty() { return LeaseOutcome::Pass; }
    let mut paths: Vec<(String, String)> = Vec::new();
    for (sha, who) in &foreign {
        let diff = git::run(where_, &["diff-tree", "--no-commit-id", "--name-only", "-r", "--no-renames", sha], timeout, &[]);
        if diff.ok() { paths.extend(diff.out.lines().map(str::trim).filter(|s| !s.is_empty()).map(|p| (p.to_owned(), who.clone()))); }
    }
    let seats: Vec<&str> = foreign.iter().map(|(_, w)| w.as_str()).collect::<BTreeSet<_>>().into_iter().collect();
    let listed = paths.iter().take(20).map(|(p, w)| format!("    {p}  ({w})")).collect::<Vec<_>>().join("\n");
    let more = if paths.len() > 20 { format!("\n    ... and {} more", paths.len() - 20) } else { String::new() };
    let held = session.map_or_else(|| holder.clone(), |s| format!("{holder} (session {s})"));
    LeaseOutcome::Refuse(Stop::new("lease", format!(
        "lane {bare} is leased to {held}, but {} of its commits name another seat ({}):\n  commits:\n{listed}{more}\n  cure (for a tail reader): adopt in a lane you hold / close a converge meld / release a stale lease",
        foreign.len(), seats.join(", ")
    )))
}

// --------------------------------------------------------------------------- 3 & 4. revert memory

/// gen3 `land/revert_memory.py load`: damaged or symlinked storage refuses, never amnesia.
pub(super) fn load_revert_memory(path: &Path) -> Result<Vec<RevertRow>, String> {
    if path.symlink_metadata().is_ok_and(|m| m.file_type().is_symlink()) {
        return Err("revert memory must be a regular file".into());
    }
    let raw = match read_regular(path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let rows: Value = fleetd_infra::json::decode(&raw).map_err(|e| format!("{}: {e}", path.display()))?;
    let Some(rows) = rows.as_array() else { return Err("revert memory must be a list".into()) };
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let Some(obj) = row.as_object() else { return Err("malformed revert memory record".into()) };
        let patch_id = obj.get("patch_id").and_then(Value::as_str).filter(|s| is_oid_or_sha256(s));
        let reverted_sha = obj.get("reverted_sha").and_then(Value::as_str).filter(|s| is_oid_or_sha256(s));
        let reverted_tree = match obj.get("reverted_tree") {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(s)) if is_oid_or_sha256(s) => Ok(Some(s.clone())),
            _ => Err("malformed revert memory record"),
        }?;
        let recorded_ok = obj.get("recorded_at").is_some_and(|s| s.as_f64().is_some_and(f64::is_finite));
        let tests: Option<Vec<String>> = obj.get("convicting_tests").and_then(Value::as_array).filter(|a| !a.is_empty()).and_then(|a| {
            a.iter().map(|x| x.as_str().filter(|s| !s.is_empty() && !s.chars().any(char::is_whitespace)).map(str::to_owned)).collect()
        });
        let (Some(patch_id), Some(reverted_sha), true, Some(convicting_tests)) = (patch_id, reverted_sha, recorded_ok, tests) else {
            return Err("malformed revert memory record".into());
        };
        out.push(RevertRow { patch_id: patch_id.to_owned(), reverted_sha: reverted_sha.to_owned(), reverted_tree, convicting_tests });
    }
    Ok(out)
}

/// gen3 `land/lander.py _check_reverted_tree` + `land/revert_memory.py tree_tests`.
pub(super) fn check_reverted_tree(repo: &Repo, mem_path: &Path, expected_tree: &str) -> Result<(), Stop> {
    let rows = load_revert_memory(mem_path).map_err(|why| Stop::new("revert-memory", why))?;
    let mut matched: BTreeSet<String> = BTreeSet::new();
    for row in &rows {
        let tree = match &row.reverted_tree {
            Some(t) => t.clone(),
            None => repo.commit(&row.reverted_sha).map(|c| c.tree)
                .map_err(|e| Stop::new("revert-memory", format!("revert memory tree for {}: {e}", row.reverted_sha)))?,
        };
        if tree == expected_tree { matched.extend(row.convicting_tests.iter().cloned()); }
    }
    if matched.is_empty() { return Ok(()); }
    let mut locus = vec![format!("tree:{expected_tree}")];
    locus.extend(matched);
    let repair = format!("under a land.bnw_lease naming skips={REVERT_OVERRIDE}: {REVERT_OVERRIDE}={expected_tree} fleet land --apply");
    Err(Stop::with("revert-memory", "prospective tree was previously reverted".into(),
        refusal("revert-memory", "prospective tree was previously reverted", &locus, Some(json!({REVERT_OVERRIDE: expected_tree})), Some(repair), &[])))
}

fn stable_patch_id(where_: &Path, a: &str, b: &str, timeout: Duration) -> Option<String> {
    let diff = git::run(where_, &["diff", "--binary", "--no-ext-diff", "--no-textconv", a, b], timeout, &[]);
    if !diff.ok() || diff.out.is_empty() { return None; }
    let pid = git::run_input(where_, &["patch-id", "--stable"], timeout, &[], Some(diff.out.as_bytes()));
    let id = pid.ok().then(|| pid.out.split_whitespace().next()).flatten()?;
    (is_oid_or_sha256(id) && !id.bytes().all(|c| c == b'0')).then(|| id.to_owned())
}

/// gen3 `land/revert_memory.py required_tests`.
pub(super) fn check_convicting_tests(where_: &Path, mem_path: &Path, base: &str, head: &str, timeout: Duration) -> Result<Vec<String>, Stop> {
    let rows = load_revert_memory(mem_path).map_err(|why| Stop::new("revert-memory", why))?;
    if rows.is_empty() { return Ok(Vec::new()); }
    let mut ids: HashSet<String> = HashSet::new();
    ids.extend(stable_patch_id(where_, base, head, timeout));
    let mb_ran = git::run(where_, &["merge-base", "--all", base, head], timeout, &[]);
    if !mb_ran.ok() {
        return Err(Stop::new("revert-memory", format!("revert memory: the merge bases of {} and {} did not read ({}), so no patch id was judged", short(base), short(head), mb_ran.said(300))));
    }
    let mbs: Vec<&str> = mb_ran.out.lines().map(str::trim).filter(|l| is_oid_or_sha256(l)).collect();
    if mbs.iter().any(|mb| *mb != base) {
        for mb in mbs.iter().filter(|m| **m != base) { ids.extend(stable_patch_id(where_, mb, head, timeout)); }
        let mt = git::run(where_, &["merge-tree", "--write-tree", base, head], timeout, &[]);
        let mtree = mt.out.lines().next().map(str::trim).unwrap_or("");
        if !mt.ok() || !is_oid_or_sha256(mtree) {
            return Err(Stop::new("revert-memory", "revert memory: prospective merge tree could not be composed"));
        }
        ids.extend(stable_patch_id(where_, base, mtree, timeout));
    }
    let commits = git::run(where_, &["rev-list", "--parents", &format!("{base}..{head}")], timeout, &[]);
    if !commits.ok() {
        return Err(Stop::new("revert-memory", format!("revert memory: the lane's commits {}..{} did not read ({}), so no patch id was judged", short(base), short(head), commits.said(300))));
    }
    for line in commits.out.lines() {
        let mut words = line.split_whitespace();
        let Some(sha) = words.next() else { continue };
        let parents: Vec<&str> = words.collect();
        if parents.is_empty() { ids.extend(stable_patch_id(where_, EMPTY_TREE, sha, timeout)); }
        else { for parent in parents { ids.extend(stable_patch_id(where_, parent, sha, timeout)); } }
    }
    Ok(rows.iter().filter(|r| ids.contains(&r.patch_id)).flat_map(|r| r.convicting_tests.iter().cloned()).collect::<BTreeSet<_>>().into_iter().collect())
}

// --------------------------------------------------------------------------- 5. receipts

fn check_canonical_safe(v: &Value) -> Result<(), String> {
    match v {
        Value::Null | Value::Bool(_) | Value::String(_) => Ok(()),
        Value::Number(n) if n.as_i64().is_some_and(|x| x.abs() < (1i64 << 53)) => Ok(()),
        Value::Number(_) => Err("canonical JSON requires safe integers, strings, lists and objects".into()),
        Value::Array(a) => a.iter().try_for_each(check_canonical_safe),
        Value::Object(m) => m.values().try_for_each(check_canonical_safe),
    }
}

fn canonical_json(v: &Value) -> Result<String, String> {
    check_canonical_safe(v)?;
    encode_compact_sorted(v).map_err(|e| e.to_string())
}

fn read_envelope_file(path: &str) -> Result<Map<String, Value>, Stop> {
    let raw = read_regular(Path::new(path)).map_err(|e| Stop::new("receipt", format!("{path}: {e}")))?;
    let val = decode_strict(&raw).map_err(|e| Stop::new("receipt", format!("{path}: {e}")))?;
    check_canonical_safe(&val).map_err(|e| Stop::new("receipt", e))?;
    match val { Value::Object(obj) => Ok(obj), _ => Err(Stop::new("receipt", "an envelope must be an object")) }
}

fn verify_detached_ed25519(env: &Map<String, Value>, pub_hex: &str, key_id: &str, kind: &str) -> bool {
    const KEYS: [&str; 7] = ["version", "kind", "alg", "key_id", "payload", "payload_sha256", "signature"];
    if env.len() != KEYS.len() || !KEYS.iter().all(|k| env.contains_key(*k)) { return false; }
    if env.get("version").and_then(Value::as_i64) != Some(1)
        || env.get("kind").and_then(Value::as_str) != Some(kind)
        || env.get("alg").and_then(Value::as_str) != Some("ed25519")
        || env.get("key_id").and_then(Value::as_str) != Some(key_id) { return false; }
    let (Some(payload), Some(payload_sha), Some(sig_hex)) = (
        env.get("payload").filter(|v| v.is_object()),
        env.get("payload_sha256").and_then(Value::as_str),
        env.get("signature").and_then(Value::as_str),
    ) else { return false };
    let (Ok(payload_canon), Some(pub_b), Some(sig_b)) = (
        canonical_json(payload),
        hex_decode_lower(&pub_hex.to_ascii_lowercase()).filter(|b| b.len() == 32),
        hex_decode_lower(&sig_hex.to_ascii_lowercase()).filter(|b| b.len() == 64),
    ) else { return false };
    if sha256_hex(payload_canon.as_bytes()) != payload_sha { return false; }
    let mut body = Map::new();
    for k in ["version", "kind", "alg", "key_id", "payload"] { body.insert(k.into(), env[k].clone()); }
    let Ok(body_canon) = canonical_json(&Value::Object(body)) else { return false };
    let mut msg = Vec::with_capacity(RECEIPT_DOMAIN.len() + body_canon.len());
    msg.extend_from_slice(RECEIPT_DOMAIN);
    msg.extend_from_slice(body_canon.as_bytes());
    ed25519_verify(&pub_b.try_into().unwrap(), &msg, &sig_b.try_into().unwrap())
}

/// gen3 `land/lander.py qualify_evidence`.
pub(super) fn check_receipts(where_: &Path, base: &str, head: &str, merge_tree: &str, timeout: Duration) -> Result<(), Stop> {
    let (j_file, j_pub, j_kid) = (env_nonempty("FLEET_JUDGE_RECEIPT_FILE"), env_nonempty("FLEET_JUDGE_PUBLIC_KEY"), env_nonempty("FLEET_JUDGE_KEY_ID"));
    if j_file.is_some() || j_pub.is_some() || j_kid.is_some() {
        let Some(path) = j_file else { return Err(Stop::new("receipt", "Judge receipt is missing")) };
        let env = read_envelope_file(&path)?;
        let (Some(pub_hex), Some(kid), Some(repo_id), req_checks) = (j_pub, j_kid, env_nonempty("FLEET_JUDGE_REPO_ID"), env_nonempty("FLEET_JUDGE_REQUIRED_CHECKS").unwrap_or_default()) else {
            return Err(Stop::new("receipt", "Judge receipt is invalid"));
        };
        let req: Vec<&str> = req_checks.split_whitespace().collect();
        if req.is_empty() || !verify_detached_ed25519(&env, &pub_hex, &kid, "JudgeReceiptEnvelope") {
            return Err(Stop::new("receipt", "Judge receipt is invalid"));
        }
        let p = env["payload"].as_object().unwrap();
        let passed: HashSet<&str> = p.get("checks_passed").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect();
        let att = p.get("runner_attestation").and_then(Value::as_object);
        let cone_sha = p.get("cone_sha256").and_then(Value::as_str).filter(|s| is_hex(s, 64));
        let ok = att.and_then(|a| a.get("runner_id")).and_then(Value::as_str).is_some_and(|s| !s.is_empty())
            && att.and_then(|a| a.get("repo_id")).and_then(Value::as_str) == Some(repo_id.as_str())
            && p.get("timestamp").and_then(Value::as_i64).is_some_and(|t| t > 0 && t < (1i64 << 53))
            && p.get("head_oid").and_then(Value::as_str).is_some_and(is_oid_or_sha256)
            && cone_sha.is_some() && req.iter().all(|c| passed.contains(c));
        if !ok { return Err(Stop::new("receipt", "Judge receipt is invalid")); }
        if let Some(blobs) = att.and_then(|a| a.get("cone_blobs")) {
            let (Some(bmap), Ok(canon)) = (blobs.as_object(), canonical_json(blobs)) else { return Err(Stop::new("receipt", "Judge receipt is invalid")) };
            if Some(sha256_hex(canon.as_bytes()).as_str()) != cone_sha { return Err(Stop::new("receipt", "Judge receipt is invalid")); }
            for (rel, want) in bmap {
                let Some(wsha) = want.as_str().filter(|s| is_hex(s, 64) && safe_rel_path(rel)) else { return Err(Stop::new("receipt", "Judge receipt is invalid")) };
                match read_regular(&where_.join(rel)) {
                    Ok(b) if sha256_hex(&b) == wsha => {}
                    Ok(_) | Err(_) => return Err(Stop::new("receipt", "cached input cone changed")),
                }
            }
        }
        if p.get("repo_tree_oid").and_then(Value::as_str) != Some(merge_tree) { return Err(Stop::new("receipt", "Judge receipt names another candidate")); }
    }
    let (r_file, r_pub, r_kid, b_file) = (env_nonempty("FLEET_REVIEW_RECEIPT_FILE"), env_nonempty("FLEET_REVIEW_PUBLIC_KEY"), env_nonempty("FLEET_REVIEW_KEY_ID"), env_nonempty("FLEET_REVIEW_BUNDLE_FILE"));
    if r_file.is_some() || r_pub.is_some() || r_kid.is_some() || b_file.is_some() {
        let Some(path) = r_file else { return Err(Stop::new("receipt", "configured reviewer requires an independent review")) };
        let env = read_envelope_file(&path)?;
        let (Some(pub_hex), Some(kid), Some(bpath)) = (r_pub, r_kid, b_file) else { return Err(Stop::new("receipt", "isolated review verdict is invalid")) };
        if !verify_detached_ed25519(&env, &pub_hex, &kid, "IsolatedReviewVerdict") { return Err(Stop::new("receipt", "isolated review verdict is invalid")); }
        let p = env["payload"].as_object().unwrap();
        if p.get("verdict").and_then(Value::as_str) != Some("APPROVE") || p.get("reviewer_id").and_then(Value::as_str) != Some(kid.as_str()) || p.get("head_oid").and_then(Value::as_str) != Some(head) {
            return Err(Stop::new("receipt", "isolated review verdict is invalid"));
        }
        let bundle = read_envelope_file(&bpath)?;
        let (Some(diff), Ok(bcanon)) = (bundle.get("unified_diff").and_then(Value::as_str), canonical_json(&Value::Object(bundle.clone()))) else {
            return Err(Stop::new("receipt", "isolated review bundle is invalid"));
        };
        if p.get("diff_sha256").and_then(Value::as_str) != Some(sha256_hex(diff.as_bytes()).as_str()) || p.get("bundle_sha256").and_then(Value::as_str) != Some(sha256_hex(bcanon.as_bytes()).as_str()) {
            return Err(Stop::new("receipt", "isolated review verdict does not match bundle"));
        }
        let authors = git::run(where_, &["log", "--no-merges", "--format=%H%x00%(trailers:key=Fleet-Seat,valueonly)%x00", &format!("{base}..{head}")], timeout, &[]);
        if !authors.ok() { return Err(Stop::new("receipt", "could not read author seats for independence check")); }
        let parts: Vec<&str> = authors.out.split('\0').collect();
        for [sha, trailers] in parts.as_chunks::<2>().0 {
            if !is_oid(sha.trim()) { continue; }
            let seats: Vec<&str> = trailers.lines().map(str::trim).filter(|s| !s.is_empty()).collect();
            if seats.is_empty() { return Err(Stop::new("receipt", "lane commit has no Fleet-Seat author trailer")); }
            if seats.iter().any(|s| s.eq_ignore_ascii_case(&kid)) {
                return Err(Stop::new("receipt", format!("self-review: {kid} wrote this change and cannot sign its review")));
            }
        }
    }
    Ok(())
}

// --------------------------------------------------------------------------- 6. push-land

fn diff_name_only(where_: &Path, a: &str, b: &str, timeout: Duration) -> Result<HashSet<String>, String> {
    let ran = git::run(where_, &["diff", "-z", "--name-only", "--no-renames", a, b], timeout, &[]);
    if !ran.ok() { return Err(ran.said(300)); }
    Ok(ran.out.split('\0').filter(|p| !p.is_empty()).map(str::to_owned).collect())
}

fn diff_name_status(where_: &Path, a: &str, b: &str, timeout: Duration) -> Result<Vec<(String, String)>, String> {
    let ran = git::run(where_, &["diff", "-z", "--name-status", "--no-renames", a, b], timeout, &[]);
    if !ran.ok() { return Err(ran.said(300)); }
    let parts: Vec<&str> = ran.out.split('\0').filter(|p| !p.is_empty()).collect();
    Ok(parts.as_chunks::<2>().0.iter().map(|[st, p]| ((*st).to_owned(), (*p).to_owned())).collect())
}

/// gen3 landmerge.py `_tree_reverts`: the first line is the whole refusal (what the friction ledger keeps), then the paths
/// the lane never touched and the restore that puts the trunk's version back on exactly those.
fn reverts(paths: &[String], when: &str, trunk: &str) -> String {
    let shown: Vec<&str> = paths.iter().take(6).map(String::as_str).collect();
    let mut said = format!("your tree reverts {} path(s) that main changed {when}\n{} of them the lane never touched; `git checkout {} -- {}` puts main's version back on exactly these:",
        paths.len(), paths.len(), short(trunk), shown.join(" "));
    for p in &shown {
        said.push_str(&format!("\n  {p}"));
    }
    if paths.len() > shown.len() {
        said.push_str(&format!("\n  ... and {} more path(s)", paths.len() - shown.len()));
    }
    said
}

/// gen3 landmerge.py `_octopus_refusal`: which commit, and its rewrite as two-parent merges.
fn octopus(sha: &str, parents: &[&str]) -> String {
    let steps: Vec<String> = std::iter::once(format!("git checkout --detach {}", short(parents[0])))
        .chain(parents[1..].iter().map(|p| format!("git merge --no-ff {}", short(p)))).collect();
    format!("{} has {} parents — this rung measures a TWO-parent land merge (a trunk side and a lane side), and an octopus has no single lane side, so what it drops is unmeasurable\nway out: land it as two-parent merges: start with `{}`; merge each remaining parent before pushing.\nAfter the first step succeeds, run `{}` and push that tip.",
        short(sha), parents.len(), steps[..2].join(" && "), steps[2..].join(" && "))
}

fn push_land_err(detail: String) -> Stop {
    Stop::new("push-land", format!("[fab push-land] REFUSED: {detail}"))
}

/// gen3 `landcheck.py _push_land` (`heldrefs.held` + `landmerge.losses_for_tip`). The first-parent range walk is bounded
/// (gen3 a5968d898259): ONE listing asks for at most `range_merges_max + 1` merges (`land/pushhook/mod.rs range_merges`),
/// and a range past the bound is UNKNOWN, naming the bound and — in a shallow checkout — the cut and its remedy,
/// before any merge of it is walked.
#[allow(clippy::too_many_arguments)]
pub(super) fn check_push_land(
    lander: &Lander, repo: &Repo, where_: &Path, head: &str, base: &str, remote: &str, walk_max: usize, range_merges_max: usize, clock_skew: i64, timeout: Duration,
) -> Result<(), Stop> {
    if let (Some(why), _) = lander.held(repo, head, base, remote) { return Err(push_land_err(why)); }
    push_land_losses(repo, where_, head, base, walk_max, range_merges_max, clock_skew, timeout)
}

/// gen3 `landmerge.losses_for_tip`: the trunk work a push of `head` over the trunk `base` drops, asked after the held
/// history (`Lander::held`). The one answer `fleet land check` and the rail pre-push's push-land rung
/// (`Lander::push_land_verdict`) both read.
#[allow(clippy::too_many_arguments)]
pub(super) fn push_land_losses(
    repo: &Repo, where_: &Path, head: &str, base: &str, walk_max: usize, range_merges_max: usize, clock_skew: i64, timeout: Duration,
) -> Result<(), Stop> {
    if base.is_empty() || base.bytes().all(|b| b == b'0') { return Ok(()); }
    // gen3 landmerge.py verdict: a pushed tip with more than two parents is refused before anything else is measured.
    let tip = git::run(where_, &["rev-list", "--parents", "-n", "1", head], timeout, &[]);
    if !tip.ok() { return Err(push_land_err(format!("{}'s tree and parents cannot be read: {}\n{UNREAD_OUT}", short(head), tip.said(300)))); }
    let tip_parents: Vec<&str> = tip.out.split_whitespace().skip(1).collect();
    if tip_parents.len() > 2 { return Err(push_land_err(octopus(head, &tip_parents))); }
    let builds = repo.is_ancestor(base, head, walk_max, clock_skew).map_err(|e| push_land_err(format!(
        "whether the pushed tip {} builds on the trunk {} cannot be read ({e}), so which sides this push replaces is UNMEASURED\n{UNREAD_OUT}", short(head), short(base)
    )))?;
    if !builds {
        // gen3 landmerge.py revert_losses over the sides (trunk, tip) (_sides: a tip that does not build on the trunk has no
        // lane side but itself): every path the push changes or deletes against the trunk that the tip never touched since
        // its fork point is trunk work it reverts, a changed-but-kept file as much as a deleted one.
        let mbs = repo.merge_bases(base, head, walk_max).map_err(|e| push_land_err(format!(
            "the merge-base of the trunk side {} and the lane {} cannot be read, so which trunk work this land never saw is UNMEASURED: {e}\n{UNREAD_OUT}", short(base), short(head))))?;
        let Some(fork) = mbs.first().map(String::as_str) else {
            return Err(push_land_err(format!("the merge-base of the trunk side {} and the lane {} cannot be read, so which trunk work this land never saw is UNMEASURED: git answered nothing\n{UNREAD_OUT}", short(base), short(head))));
        };
        let lane_t = diff_name_only(where_, fork, head, timeout).map_err(|e| push_land_err(format!("lane diff unreadable: {e}\n{UNREAD_OUT}")))?;
        let mut reverted: Vec<String> = diff_name_only(where_, base, head, timeout)
            .map_err(|e| push_land_err(format!("git diff failed: {e}\n{UNREAD_OUT}")))?
            .into_iter().filter(|p| !lane_t.contains(p)).collect();
        reverted.sort();
        if !reverted.is_empty() {
            return Err(push_land_err(reverts(&reverted, &format!("since your lane forked from main at {}", short(fork)), base)));
        }
        return Ok(());
    }
    let listed = match crate::land::pushhook::range_merges(where_, head, base, range_merges_max, timeout) {
        crate::land::pushhook::RangeWalk::Ok { merges } => merges,
        crate::land::pushhook::RangeWalk::Unknown(why) => return Err(push_land_err(why)),
    };
    // Every listed merge's parents in ONE read (--no-walk=unsorted keeps the listing's order), never a git per merge.
    let parents = if listed.is_empty() {
        String::new()
    } else {
        let mut args = vec!["rev-list", "--no-walk=unsorted", "--parents"];
        args.extend(listed.iter().map(String::as_str));
        let read = git::run(where_, &args, timeout, &[]);
        if !read.ok() { return Err(push_land_err(format!("merges on {base}..{head} did not read: {}\n{UNREAD_OUT}", read.said(300)))); }
        read.out
    };
    for (at, line) in parents.lines().enumerate() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 3 { continue; }
        let (m, p1, p2) = (cols[0], cols[1], cols[2]);
        let on_trunk = |c: &str| repo.is_ancestor(c, base, walk_max, clock_skew).map_err(|e| push_land_err(format!("whether {} is on trunk {} did not read: {e}\n{UNREAD_OUT}", short(c), short(base))));
        if cols.len() > 3 {
            // gen3 _range_merges + verdict: the newest merge beneath a non-merge tip is the land merge and an octopus there is
            // refused; any other octopus on the line is a lane's own compose unless one of its parents holds the trunk.
            let whole = at == 0 && tip_parents.len() < 2;
            let mut holds = false;
            for p in &cols[1..] {
                holds = holds || repo.is_ancestor(base, p, walk_max, clock_skew).map_err(|e| push_land_err(format!(
                    "whether {}'s parents hold the trunk {} cannot be read, so whether this octopus was built on the trunk is UNMEASURED: {e}\n{UNREAD_OUT}", short(m), short(base))))?;
            }
            if whole || holds {
                return Err(push_land_err(format!("the pushed tip {} carries the merge {}, and it is refused: {}", short(head), short(m), octopus(m, &cols[1..]))));
            }
            continue;
        }
        let p2_trunk = on_trunk(p2)? && !on_trunk(p1)?;
        let (trunk_s, lane_s) = if p2_trunk { (p2, p1) } else { (p1, p2) };
        let mbs = repo.merge_bases(trunk_s, lane_s, walk_max).map_err(|e| push_land_err(format!("merge {} bases did not read: {e}\n{UNREAD_OUT}", short(m))))?;
        let Some(mb) = mbs.first() else { return Err(push_land_err(format!("merge {} joins histories with no merge base, so what it dropped cannot be read\n{UNREAD_OUT}", short(m)))) };
        let lane_t = diff_name_only(where_, mb, lane_s, timeout).map_err(|e| push_land_err(format!("lane diff unreadable: {e}\n{UNREAD_OUT}")))?;
        let trunk_t = diff_name_only(where_, mb, trunk_s, timeout).map_err(|e| push_land_err(format!("trunk diff unreadable: {e}\n{UNREAD_OUT}")))?;
        let dropped: Vec<String> = diff_name_status(where_, trunk_s, m, timeout)
            .map_err(|e| push_land_err(format!("merge diff unreadable: {e}\n{UNREAD_OUT}")))?
            .into_iter().filter(|(st, p)| !lane_t.contains(p) && (st == "D" || trunk_t.contains(p))).map(|(_, p)| p).collect();
        if !dropped.is_empty() {
            return Err(push_land_err(reverts(&dropped, &format!("after your merge of main at {}", short(m)), trunk_s)));
        }
    }
    let fp = git::run(where_, &["rev-list", "--first-parent", head, &format!("^{base}")], timeout, &[]);
    if !fp.ok() { return Err(push_land_err(format!("first-parent line unreadable: {}\n{UNREAD_OUT}", fp.said(300)))); }
    if let Some(oldest) = fp.out.split_whitespace().last() {
        let parents = git::run(where_, &["rev-list", "--parents", "-n", "1", oldest], timeout, &[]);
        let fork = parents.out.split_whitespace().nth(1).unwrap_or(EMPTY_TREE);
        if fork != base {
            let trunk_c = diff_name_only(where_, fork, base, timeout).map_err(|e| push_land_err(format!("trunk diff since fork unreadable: {e}\n{UNREAD_OUT}")))?;
            let blob = |c: &str, p: &str| repo.info(&format!("{c}:{p}")).ok().flatten().map(|(o, _)| o);
            let mut stale: Vec<String> = trunk_c.into_iter().filter(|p| { let fb = blob(fork, p); blob(head, p) == fb && blob(base, p) != fb }).collect();
            stale.sort();
            if !stale.is_empty() {
                return Err(push_land_err(format!("pushed tip {} reverted {} trunk path(s) back to fork {}: {}", short(head), stale.len(), short(fork), stale.iter().take(6).cloned().collect::<Vec<_>>().join(", "))));
            }
        }
    }
    Ok(())
}

// --------------------------------------------------------------------------- 7. declared gate

/// gen3 `land/pushhook/pushtests.py declared_gate`.
pub(super) fn check_declared_gate(repo: &Repo, head: &str, timeout: Duration) -> Result<Option<String>, Stop> {
    let refused = |why: String| Stop::new("push-tests", format!("{} REFUSED: {why}", pushtests::TEST_RUNG));
    let unknown = |why: String| refused(crate::gate_reuse::unknown(head, &why));
    let Some((oid, _)) = repo.info(&format!("{head}:{GATE_FILE}")).map_err(unknown)? else { return Ok(None) };
    let (rc, raw, err) = git::run_bytes(repo.dir(), &["cat-file", "blob", &oid], timeout, &[], None);
    if rc != 0 { return Err(unknown(err.trim().to_owned())); }
    let command = crate::gate_reuse::declared_command(&raw, head).map_err(refused)?;
    Ok(command.map(|words| format!("push-tests: this tree declares its own gate command ({}), which the land runs on a node", words.join(" "))))
}

// --------------------------------------------------------------------------- 8. catalog preflight

fn validate_catalog_blob(path: &str, bytes: &[u8]) -> Result<(), String> {
    let doc: Value = fleetd_infra::json::decode(bytes).map_err(|e| format!("{path}: {e}"))?;
    let Some(obj) = doc.as_object() else { return Err(format!("{path}: catalog must be a JSON object")) };
    let seg_ok = |s: &str| s.bytes().next().is_some_and(|b| b.is_ascii_lowercase()) && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
    for (k, v) in obj {
        if k == "parts" {
            let Some(parts) = v.as_array().filter(|a| !a.is_empty()) else { return Err(format!("{path}: parts must list distinct relative .json files")) };
            let mut seen = HashSet::new();
            for p in parts {
                let Some(n) = p.as_str().filter(|s| s.ends_with(".json") && !s.starts_with('/') && !s.contains("..")) else { return Err(format!("{path}: parts must list distinct relative .json files")) };
                if !seen.insert(n) { return Err(format!("{path}: duplicate part {n}")); }
            }
            continue;
        }
        let segs: Vec<&str> = k.split('.').collect();
        if segs.len() < 2 || !segs.into_iter().all(seg_ok) { return Err(format!("{path}: invalid key {k:?}")); }
        let Some(entry) = v.as_object() else { return Err(format!("{path}: {k} must be an object")) };
        let ty = entry.get("type").and_then(Value::as_str).unwrap_or("");
        if !matches!(ty, "int" | "number" | "bool" | "text" | "choice" | "words" | "ranks") { return Err(format!("{path}: {k} has invalid type {ty:?}")); }
        if !entry.contains_key("default") { return Err(format!("{path}: {k} is missing default")); }
        let low = k.to_ascii_lowercase();
        let steering = low.starts_with("judge.") || low.ends_with("exe") || low.ends_with("_url")
            || STEERING_WORDS.iter().any(|w| if *w == "door" { low.contains("door") && !low.contains("doorbell") } else { low.contains(w) });
        if steering {
            let nothing = entry.get("steers_nothing").and_then(Value::as_str).is_some_and(|s| !s.trim().is_empty());
            let auth = entry.get("authority").and_then(Value::as_object).is_some_and(|a| ["write", "act", "read", "steers"].iter().all(|f| a.get(*f).and_then(Value::as_str).is_some_and(|s| !s.trim().is_empty())));
            if !nothing && !auth { return Err(format!("{path}: steering key {k} must declare authority or steers_nothing")); }
        }
    }
    Ok(())
}

/// gen3 `land/pushhook/pushtests.py catalog_preflight`.
pub(super) fn check_catalog_preflight(repo: &Repo, where_: &Path, base: &str, head: &str, fab_home: &Path, timeout: Duration) -> PreflightOutcome {
    if override_doc(fab_home).get(PREFLIGHT_KEY).and_then(Value::as_bool) == Some(false) {
        return PreflightOutcome::NotRun(format!("{PREFLIGHT_KEY} is off, so the push does not ask it either"));
    }
    let ran = git::run(where_, &["diff", "--name-only", "-z", base, head, "--", CATALOG_LAW, "fleetd/defaults.json", "fleetd/fab-defaults.json", "fleetd/defaults.d"], timeout, &[]);
    if !ran.ok() { return PreflightOutcome::NotRun(format!("it did not read here (git diff: {})", ran.said(200))); }
    let changed: Vec<&str> = ran.out.split('\0').filter(|p| !p.is_empty()).collect();
    let catalogs: Vec<&str> = changed.iter().copied().filter(|p| *p != CATALOG_LAW && p.ends_with(".json")).collect();
    if catalogs.is_empty() { return PreflightOutcome::NotRun("the guard did not ask it: no settings catalog changed".into()); }
    if changed.contains(&CATALOG_LAW) { return PreflightOutcome::NotRun("the guard did not ask it: this push changes the catalog law itself".into()); }
    let check_rev = |rev: &str, path: &str| -> Option<String> {
        let Ok(Some((oid, _))) = repo.info(&format!("{rev}:{path}")) else { return None };
        let (rc, bytes, _) = git::run_bytes(repo.dir(), &["cat-file", "blob", &oid], timeout, &[], None);
        if rc != 0 { return Some(format!("{path}: blob unreadable")); }
        validate_catalog_blob(path, &bytes).err()
    };
    for path in catalogs {
        if let Some(err) = check_rev(head, path) {
            if check_rev(base, path).is_none() {
                return PreflightOutcome::Refuse(Stop::new("push-tests", format!("[fab push-tests] REFUSED: PREFLIGHT, a settings catalog this push changes does not load ({PREFLIGHT_KEY}): {err}")));
            }
        }
    }
    PreflightOutcome::Pass
}

// --------------------------------------------------------------------------- 9. selection

/// gen3 `land/pushhook/pushtests.py` selection (`mandatory` + `select.pick`) + gen5 Rust crate selection.
pub(super) fn check_selection(top: &Path, base: &str, head: &str, fleet_home: &Path, fab_home: &Path, timeout: Duration) -> Result<SelectedOutcome, Stop> {
    let changed = diff_name_only(top, base, head, timeout).map_err(|e| Stop::new("push-tests", format!("[fab push-tests] REFUSED: selection failed: {e}")))?;
    let (mut modules, mut touched, mut guards) = (BTreeSet::new(), BTreeSet::new(), BTreeSet::new());
    if top.join("rust/Cargo.toml").is_file() {
        let audit = pushtests::audit(top, base, head, fleet_home, fab_home, timeout)
            .map_err(|e| Stop::new("push-tests", format!("[fab push-tests] REFUSED: the tree audit setting does not read: {e}")))?;
        for u in pushtests::select(top, base, head, audit.path(), timeout).map_err(|e| Stop::new("push-tests", format!("[fab push-tests] REFUSED: selection failed: {e}")))? {
            if u.audit { guards.insert(u.name.clone()); }
            touched.insert(u.name.clone());
            modules.insert(u.name);
        }
    }
    for path in &changed {
        if let Some(stem) = path.strip_prefix("tests/").and_then(|p| p.strip_suffix(".py")) {
            if stem == "__init__" || stem.ends_with("/__init__") { continue; }
            let mod_name = format!("tests.{}", stem.replace('/', "."));
            touched.insert(mod_name.clone());
            if GUARD_MODULES.contains(&mod_name.as_str()) { guards.insert(mod_name.clone()); }
            modules.insert(mod_name);
        }
    }
    Ok(SelectedOutcome { modules: modules.into_iter().collect(), touched: touched.into_iter().collect(), guards: guards.into_iter().collect() })
}

// --------------------------------------------------------------------------- 10. pre-push export check

/// Read-only pre-push export check (`land/pushhook/export.rs` `scan_lines` + `run_graph_half`).
pub(super) fn check_export(top: &Path, base: &str, head: &str, fleet_home: &Path, fab_home: &Path, timeout: Duration) -> Result<Option<String>, Stop> {
    let own = git::run(top, &["diff", "--quiet", base, head, "--", "scripts/export.py"], timeout, &[]);
    match own.code {
        0 => {}
        1 => return Ok(Some("this lane changes scripts/export.py itself; the push runs the lane's copy, which this check never executes".into())),
        _ => return Ok(Some(format!("whether this lane changes scripts/export.py did not read ({})", own.said(300)))),
    }
    let overrides = override_doc(fab_home);
    let patterns = match overrides.get(fleetd_infra::regex::SECRET_PATTERNS_KEY) {
        Some(Value::String(text)) => Some(text.clone()),
        Some(v) if !v.is_null() => Some(v.to_string()),
        _ => None,
    };
    let lists = ExportLists::load(&fleet_home.join("_global"), patterns.as_deref());
    let mut problems = match export::scan_lines(top, Some(base), head, &lists) {
        Ok(found) => found,
        Err(e) => return Ok(Some(format!("it did not run here ({e})"))),
    };
    match export::run_graph_half(top, head, &mut FactsCache::new()) {
        Ok((0, _)) => {}
        Ok((rc, out)) => {
            let lines: Vec<String> = out.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with("excluded ")).map(str::to_owned).collect();
            if lines.is_empty() { problems.push(format!("export graph check exited {rc}")); } else { problems.extend(lines); }
        }
        Err(e) => return Ok(Some(format!("it did not run here ({e})"))),
    }
    if problems.is_empty() { return Ok(None); }
    let said = problems.join("\n");
    Err(Stop::with("pre-push", said.clone(), refusal("pre-push", &said, &[], None, Some("decide the path in export/manifest.json or scrub the name (scripts/githooks/pre-push)".into()), &[])))
}
