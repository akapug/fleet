//! Design invariants:
//! 1. Output custody NEVER uses symlinks: fast storage is copied & proven onto real directories on declared cold
//!    volumes (`<vol>/fab-out/<origin_host>/<attempt>`), NEVER replaced with a cache symlink.
//! 2. Fetch (`job.artifacts`) and submitter receipt (`job.artifacts_received`) resolve the exact same verified
//!    locations (`artifact_places`); offload NEVER sets `.fab-fetched`.
//! 3. Before retiring fast storage:
//!    - Copy proof matches manifest sha256 + every regular file digest (and metadata for same-box) + `sync -f`.
//!    - Untrusted disks (`one_copy: false`) require >= 2 independent replicas (distinct hosts or kernel `st_dev`).
//!    - Every target volume enforces its configured `keep_free_gb` floor before and after copy.
//!    - Verified cold location(s) are durably committed to `FabStore` AND verified by durable read-back from the
//!      underlying store AND verified by live read-back from every required cold replica.
//!    - Retirement runs under the fast output directory's exclusive lock (`lock_dir`), rechecking attempt, manifest,
//!      holds (`.fab-keep`, `.fab-gate-authority`, `socket-retained`, live claim, mounts), receipt (`.fab-fetched`),
//!      and unchanged tree fingerprint.
//!    - ANY failure keeps fast storage untouched (fail closed).

use crate::node_gc::NodeGcPolicy;
use crate::node_runner::{NodeRunner, SshCallOpts};
use crate::store::{FabStore, JobRecord, NodeRecord, NodeStatus};
use crate::{now_ms, FabError};
use fleetd_infra::crypto::sha256_hex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Longer keep for unreceived finished outputs stored on a declared cold volume (days).
pub const GC_OUT_COLD_KEEP_DAYS: &str = "node.gc_out_cold_keep_days";
pub const DEFAULT_GC_OUT_COLD_KEEP_DAYS: u64 = 30;
pub const GC_OUT_COLD_KEEP_MAX_DAYS: u64 = 36_500;

/// Durable `JobRecord.extra` keys recording verified cold locations and fast retirement state.
pub const ARTIFACT_LOCATIONS_KEY: &str = "artifact_locations";
pub const ARTIFACT_FAST_RETIRED_KEY: &str = "artifact_fast_retired";

const COLD_OUTPUTS_REMOTE_SH: &str = include_str!("cold_outputs_remote.sh");

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColdVolume {
    pub host: String,
    pub name: String,
    pub path: String,
    pub keep_free_gb: u64,
    pub one_copy: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactLocation {
    pub host: String,
    pub key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tree_meta_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_id: Option<String>,
    #[serde(default)]
    pub one_copy: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified_ms: Option<u64>,
}

impl ArtifactLocation {
    pub fn fast(host: impl Into<String>, key: impl Into<String>) -> Self {
        Self {
            host: host.into(),
            key: key.into(),
            root: None,
            volume: None,
            manifest_sha256: None,
            tree_meta_sha256: None,
            device_id: None,
            one_copy: true,
            verified_ms: None,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OffloadSummary {
    pub offloaded: usize,
    pub retired: usize,
    /// Outputs this pass listed and did not reach before its bound; the next pass takes them, oldest first.
    pub waiting: usize,
    pub kept: Vec<(String, String)>,
    pub errors: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ColdReapSummary {
    pub reaped: usize,
    pub freed_bytes: u64,
    pub kept: Vec<(String, String)>,
    pub errors: Vec<String>,
}

/// Validate a cold output root directory (`<vol>/fab-out/<origin_host>`): absolute, no `..`, no control chars.
pub fn valid_cold_out_root(root: &str) -> Result<&str, FabError> {
    if !root.starts_with('/')
        || root.contains("..")
        || root.bytes().any(|b| b < 0x20 || b == 0x7f)
        || !root.contains("/fab-out/")
    {
        return Err(FabError::bad_request(format!("invalid cold output root '{root}'")));
    }
    Ok(root)
}

fn valid_volume_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && name.len() <= 64
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

fn valid_volume_path(path: &str) -> bool {
    path.starts_with('/')
        && !path.contains("..")
        && path.len() > 1
        && !path.bytes().any(|b| b < 0x20 || b == 0x7f || b == b'\'' || b == b'"')
}

/// Validate and normalize `[node.volumes.*]` (or `capabilities.volumes`) from `nodes.toml`.
pub fn parse_inventory_volumes(tbl: &toml::Table, host: &str, ctx: &str) -> Result<Value, String> {
    let mut out = Map::new();
    for (name, raw) in tbl {
        if !valid_volume_name(name) {
            return Err(format!("{ctx}: node {host}: volume name {name:?} is invalid"));
        }
        let spec = raw
            .as_table()
            .ok_or_else(|| format!("{ctx}: node {host}: volumes.{name} must be a table"))?;
        let path = spec
            .get("path")
            .and_then(toml::Value::as_str)
            .filter(|p| valid_volume_path(p))
            .ok_or_else(|| format!("{ctx}: node {host}: volumes.{name}.path must be an absolute path without '..'"))?;
        let cold = match spec.get("cold") {
            None => false,
            Some(v) => v
                .as_bool()
                .ok_or_else(|| format!("{ctx}: node {host}: volumes.{name}.cold must be true or false"))?,
        };
        let mut entry = Map::new();
        entry.insert("path".to_owned(), json!(path));
        entry.insert("cold".to_owned(), json!(cold));
        if cold {
            let keep_free_gb = spec
                .get("keep_free_gb")
                .and_then(toml::Value::as_integer)
                .and_then(|n| u64::try_from(n).ok())
                .ok_or_else(|| {
                    format!("{ctx}: node {host}: cold volume volumes.{name} requires keep_free_gb (integer >= 0)")
                })?;
            let one_copy = match spec.get("one_copy") {
                None => true,
                Some(v) => v
                    .as_bool()
                    .ok_or_else(|| format!("{ctx}: node {host}: volumes.{name}.one_copy must be true or false"))?,
            };
            entry.insert("keep_free_gb".to_owned(), json!(keep_free_gb));
            entry.insert("one_copy".to_owned(), json!(one_copy));
        }
        out.insert(name.clone(), Value::Object(entry));
    }
    Ok(Value::Object(out))
}

/// Extract validated `cold == true` volumes declared on `node`.
pub fn cold_volumes_from_node(node: &NodeRecord) -> Vec<ColdVolume> {
    let raw = node
        .extra
        .get("volumes")
        .or_else(|| node.extra.get("capabilities").and_then(|c| c.get("volumes")));
    let Some(obj) = raw.and_then(Value::as_object) else { return Vec::new() };
    let mut vols = Vec::new();
    for (name, val) in obj {
        if !valid_volume_name(name) { continue; }
        let Some(spec) = val.as_object() else { continue };
        if spec.get("cold").and_then(Value::as_bool) != Some(true) { continue; }
        let Some(path) = spec.get("path").and_then(Value::as_str).filter(|p| valid_volume_path(p)) else {
            continue;
        };
        let Some(keep_free_gb) = spec.get("keep_free_gb").and_then(Value::as_u64) else {
            continue;
        };
        let one_copy = match spec.get("one_copy") {
            None => true,
            Some(v) => match v.as_bool() {
                Some(b) => b,
                None => continue,
            },
        };
        vols.push(ColdVolume {
            host: node.host.clone(),
            name: name.clone(),
            path: path.to_owned(),
            keep_free_gb,
            one_copy,
        });
    }
    vols
}

/// Attempt key under which `job`'s collected output stands.
pub fn artifact_key(job: &JobRecord) -> Option<&str> {
    crate::server::RpcDispatcher::artifact_key_of(job)
}

/// Single authoritative location resolver used by BOTH `job.artifacts` (fetch) AND `job.artifacts_received` (receipt).
///
/// Verified cold locations come first in order; the original fast location is appended only when fast storage
/// has not yet been retired (or when no cold locations are recorded).
pub fn artifact_places(job: &JobRecord) -> Vec<ArtifactLocation> {
    let mut places = Vec::new();
    let expected_key = artifact_key(job);
    if let Some(arr) = job.extra.get(ARTIFACT_LOCATIONS_KEY).and_then(Value::as_array) {
        for item in arr {
            if let Ok(loc) = serde_json::from_value::<ArtifactLocation>(item.clone()) {
                let key_ok = expected_key.is_none_or(|k| k == loc.key);
                let root_ok = loc.root.as_deref().is_none_or(|r| valid_cold_out_root(r).is_ok());
                if !loc.host.is_empty() && !loc.key.is_empty() && key_ok && root_ok {
                    places.push(loc);
                }
            }
        }
    }
    let fast_retired = job.extra.get(ARTIFACT_FAST_RETIRED_KEY).and_then(Value::as_bool) == Some(true);
    if !fast_retired || places.is_empty() {
        if let (Some(host), Some(key)) = (job.assigned_host.as_deref(), expected_key) {
            let fast = ArtifactLocation::fast(host, key);
            if !places.iter().any(|p| p.host == fast.host && p.key == fast.key && p.root.is_none()) {
                places.push(fast);
            }
        }
    }
    places
}

fn quorum_met(replicas: &[ArtifactLocation]) -> bool {
    if replicas.iter().any(|r| r.one_copy) {
        return true;
    }
    let independent: BTreeSet<(&str, &str)> = replicas
        .iter()
        .filter_map(|r| Some((r.host.as_str(), r.device_id.as_deref()?)))
        .collect();
    independent.len() >= 2
}

fn replica_already_on_device_or_root(
    replicas: &[ArtifactLocation],
    host: &str,
    device_id: &str,
    cold_root: &str,
) -> bool {
    replicas.iter().any(|r| {
        r.host == host
            && (r.device_id.as_deref() == Some(device_id) || r.root.as_deref() == Some(cold_root))
    })
}

fn node_root_of(node: &NodeRecord) -> Option<String> {
    node.extra
        .get("node_root")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

#[derive(Debug)]
struct Candidate {
    att: String,
    bytes: u64,
    src_dev: String,
    manifest_sha: String,
    job_id: Option<String>,
    /// The box that ran the job: a cold tree is filed under it.
    origin: String,
    /// None: the fast output on the box that ran the job. Some: a cold tree on this box, as (its root, its volume's path).
    from: Option<(String, String)>,
}

/// Rows of the `list` action (outputs of `src`) and of the `foreign` action on the volume `vol`, which names each row's origin.
fn parse_candidates(stdout: &str, src: &str, vol: Option<&str>) -> Vec<Candidate> {
    stdout
        .lines()
        .filter_map(|line| {
            let mut cols = line.split('\t');
            let _mt = cols.next()?.parse::<u64>().ok()?;
            let att = cols.next()?.to_owned();
            let bytes = cols.next()?.parse::<u64>().ok()?;
            let src_dev = cols.next()?.to_owned();
            let manifest_sha = cols.next()?.to_owned();
            let job_id = cols.next().filter(|s| !s.is_empty()).map(str::to_owned);
            if att.is_empty() || manifest_sha.len() != 64 { return None; }
            let (origin, from) = match vol {
                None => (src.to_owned(), None),
                Some(vol) => (cols.next()?.to_owned(), Some((cols.next()?.to_owned(), vol.to_owned()))),
            };
            Some(Candidate { att, bytes, src_dev, manifest_sha, job_id, origin, from })
        })
        .collect()
}

pub struct VerifiedTar {
    pub tree_sums: String,
    pub tree_meta: String,
}

fn parse_octal_or_base256(field: &[u8]) -> Result<u64, FabError> {
    if field.first().is_some_and(|b| b & 0x80 != 0) {
        let mut n = 0u64;
        for &b in &field[1..] {
            n = n.checked_shl(8).ok_or_else(|| FabError::bad_request("tar size overflow"))? | u64::from(b);
        }
        return Ok(n);
    }
    let s = std::str::from_utf8(field)
        .map_err(|_| FabError::bad_request("non-utf8 tar size"))?
        .trim_matches(|c: char| c == '\0' || c.is_ascii_whitespace());
    if s.is_empty() { return Ok(0); }
    u64::from_str_radix(s, 8).map_err(|_| FabError::bad_request(format!("invalid tar size '{s}'")))
}

fn cstr(field: &[u8]) -> Result<String, FabError> {
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    String::from_utf8(field[..end].to_vec()).map_err(|_| FabError::bad_request("non-utf8 tar header string"))
}

fn normalize_tar_path(raw: &str) -> Result<String, FabError> {
    if raw.contains('\0') || raw.contains('\n') || raw.contains('\r') || raw.starts_with('/') {
        return Err(FabError::bad_request(format!("unsafe tar path '{raw}'")));
    }
    let trimmed = raw.trim_start_matches("./").trim_end_matches('/');
    if trimmed.is_empty() || trimmed == "." {
        return Ok(String::new());
    }
    for comp in Path::new(trimmed).components() {
        match comp {
            Component::Normal(_) => {}
            _ => return Err(FabError::bad_request(format!("escaping tar path '{raw}'"))),
        }
    }
    Ok(trimmed.to_owned())
}

fn validate_in_tree_symlink(rel_in_tree: &str, target: &str) -> Result<(), FabError> {
    if target.is_empty() || target.starts_with('/') || target.contains('\0') {
        return Err(FabError::bad_request(format!("escaping symlink target '{target}'")));
    }
    let mut stack: Vec<&str> = Path::new(rel_in_tree)
        .parent()
        .map(|p| p.components().filter_map(|c| match c { Component::Normal(s) => s.to_str(), _ => None }).collect())
        .unwrap_or_default();
    for comp in Path::new(target).components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if stack.pop().is_none() {
                    return Err(FabError::bad_request(format!("symlink '{rel_in_tree}' -> '{target}' escapes tree")));
                }
            }
            Component::Normal(s) => stack.push(s.to_str().unwrap_or("")),
            _ => return Err(FabError::bad_request(format!("invalid symlink target '{target}'"))),
        }
    }
    Ok(())
}

fn parse_pax(data: &[u8]) -> (Option<String>, Option<String>, Option<u64>) {
    let (mut path, mut linkpath, mut size) = (None, None, None);
    let mut pos = 0usize;
    while pos < data.len() {
        let Some(sp) = data[pos..].iter().position(|&b| b == b' ') else { break };
        let Ok(len_s) = std::str::from_utf8(&data[pos..pos + sp]) else { break };
        let Ok(rec_len) = len_s.parse::<usize>() else { break };
        if rec_len == 0 || pos + rec_len > data.len() { break; }
        let rec = &data[pos + sp + 1..pos + rec_len];
        let rec = rec.strip_suffix(b"\n").unwrap_or(rec);
        if let Ok(kv) = std::str::from_utf8(rec) {
            if let Some((k, v)) = kv.split_once('=') {
                match k {
                    "path" => path = Some(v.to_owned()),
                    "linkpath" => linkpath = Some(v.to_owned()),
                    "size" => size = v.parse::<u64>().ok(),
                    _ => {}
                }
            }
        }
        pos += rec_len;
    }
    (path, linkpath, size)
}

/// The bytes of the archive's first entry: the manifest, where `REMOTE_ARTIFACTS_TAR_SH` puts it.
pub(crate) fn first_tar_entry(tar: &[u8]) -> Result<&[u8], FabError> {
    let cut = || FabError::bad_request("truncated tar archive");
    let size = usize::try_from(parse_octal_or_base256(tar.get(124..136).ok_or_else(cut)?)?).map_err(|_| cut())?;
    tar.get(512..).and_then(|body| body.get(..size)).ok_or_else(cut)
}

/// Verify a streamed artifact tar against `expected_manifest_sha`, `expected_job_id`, `expected_att_id`,
/// and every file digest listed in `.fabd-artifacts.json`, returning the exact `cm_sums` and fetch-visible `tree_meta` digests.
pub fn verify_tar_against_manifest(
    tar_bytes: &[u8],
    expected_manifest_sha: &str,
    expected_job_id: &str,
    expected_att_id: &str,
) -> Result<VerifiedTar, FabError> {
    let mut pos = 0usize;
    let mut next_long_name: Option<String> = None;
    let mut next_long_link: Option<String> = None;
    let mut next_pax_size: Option<u64> = None;
    let mut manifest_bytes: Option<Vec<u8>> = None;
    let mut tree_files: BTreeMap<String, String> = BTreeMap::new();
    let mut all_file_digests: BTreeMap<String, String> = BTreeMap::new();
    let mut seen_paths: BTreeSet<String> = BTreeSet::new();
    let mut meta_records: Vec<String> = Vec::new();

    while pos + 512 <= tar_bytes.len() {
        let hdr = &tar_bytes[pos..pos + 512];
        pos += 512;
        if hdr.iter().all(|&b| b == 0) {
            break;
        }
        let typeflag = hdr[156];
        let raw_mode = parse_octal_or_base256(&hdr[100..108])? & 0o777;
        let raw_size = next_pax_size.take().unwrap_or(parse_octal_or_base256(&hdr[124..136])?);
        let size = usize::try_from(raw_size).map_err(|_| FabError::bad_request("tar entry size overflow"))?;
        let padded = size.checked_add(511).ok_or_else(|| FabError::bad_request("tar size overflow"))? & !511;
        if pos + padded > tar_bytes.len() {
            return Err(FabError::bad_request("truncated tar archive"));
        }
        let data = &tar_bytes[pos..pos + size];
        pos += padded;

        match typeflag {
            b'L' => {
                next_long_name = Some(cstr(data)?);
                continue;
            }
            b'K' => {
                next_long_link = Some(cstr(data)?);
                continue;
            }
            b'x' => {
                let (p, l, s) = parse_pax(data);
                if p.is_some() { next_long_name = p; }
                if l.is_some() { next_long_link = l; }
                if s.is_some() { next_pax_size = s; }
                continue;
            }
            b'g' => continue,
            _ => {}
        }

        let raw_name = if let Some(n) = next_long_name.take() {
            n
        } else {
            let name = cstr(&hdr[0..100])?;
            let prefix = if &hdr[257..262] == b"ustar" { cstr(&hdr[345..500])? } else { String::new() };
            if prefix.is_empty() { name } else { format!("{prefix}/{name}") }
        };
        let raw_link = next_long_link.take().unwrap_or(cstr(&hdr[157..257])?);
        let norm = normalize_tar_path(&raw_name)?;
        if norm.is_empty() {
            continue;
        }
        // Reserve custody/receipt sidecars ONLY at the output root, never inside user tree/ paths.
        if norm == ".fab-fetched" || norm == ".fab-cold-output" {
            return Err(FabError::bad_request("tar archive contains forbidden custody marker"));
        }

        match typeflag {
            b'5' => {
                if norm != "tree" && !norm.starts_with("tree/") {
                    return Err(FabError::bad_request(format!("unexpected directory '{norm}' outside tree/")));
                }
                if !seen_paths.insert(norm.clone()) {
                    return Err(FabError::bad_request(format!("duplicate tar entry '{norm}'")));
                }
                meta_records.push(format!("d {raw_mode:03o} {norm}\0"));
            }
            b'0' | 0 => {
                if !seen_paths.insert(norm.clone()) {
                    return Err(FabError::bad_request(format!("duplicate tar entry '{norm}'")));
                }
                let digest = sha256_hex(data);
                let dot_path = format!("./{norm}");
                all_file_digests.insert(dot_path, digest.clone());
                meta_records.push(format!("f {raw_mode:03o} {raw_size} {norm}\0"));
                if norm == ".fabd-artifacts.json" {
                    manifest_bytes = Some(data.to_vec());
                } else if let Some(rel) = norm.strip_prefix("tree/") {
                    tree_files.insert(rel.to_owned(), digest);
                } else {
                    return Err(FabError::bad_request(format!("unexpected file '{norm}' outside tree/")));
                }
            }
            b'2' => {
                if !seen_paths.insert(norm.clone()) {
                    return Err(FabError::bad_request(format!("duplicate tar entry '{norm}'")));
                }
                let Some(rel) = norm.strip_prefix("tree/") else {
                    return Err(FabError::bad_request(format!("symlink '{norm}' outside tree/")));
                };
                validate_in_tree_symlink(rel, &raw_link)?;
                meta_records.push(format!("l {raw_link} {norm}\0"));
            }
            other => {
                return Err(FabError::bad_request(format!("unsupported tar entry type {other} for '{norm}'")));
            }
        }
    }

    let raw_manifest = manifest_bytes.ok_or_else(|| FabError::bad_request("tar archive missing .fabd-artifacts.json"))?;
    if sha256_hex(&raw_manifest) != expected_manifest_sha {
        return Err(FabError::bad_request("tar manifest sha256 does not match source manifest"));
    }
    let doc: Value = serde_json::from_slice(&raw_manifest)?;
    if doc.get("attempt_id").and_then(Value::as_str) != Some(expected_att_id) {
        return Err(FabError::bad_request("manifest attempt_id mismatch"));
    }
    if doc.get("job_id").and_then(Value::as_str) != Some(expected_job_id) {
        return Err(FabError::bad_request("manifest job_id mismatch"));
    }
    let files_obj = doc
        .get("files")
        .and_then(Value::as_object)
        .ok_or_else(|| FabError::bad_request("manifest missing files map"))?;
    if files_obj.len() != tree_files.len() {
        return Err(FabError::bad_request("manifest file count does not match unpacked tree"));
    }
    for (rel, expected_val) in files_obj {
        let Some(exp_sha) = expected_val.as_str() else {
            return Err(FabError::bad_request(format!("invalid digest for '{rel}' in manifest")));
        };
        match tree_files.get(rel) {
            Some(got) if got == exp_sha => {}
            _ => return Err(FabError::bad_request(format!("file '{rel}' digest mismatch against manifest"))),
        }
    }

    // Matches `LC_ALL=C; find . -type f ! -path './.fab-cold-output' ! -path './.fab-fetched' -print0 | sort -z | xargs -0 -r sha256sum | sha256sum`.
    let mut sum_lines = String::new();
    for (dot_path, digest) in &all_file_digests {
        sum_lines.push_str(digest);
        sum_lines.push_str("  ");
        sum_lines.push_str(dot_path);
        sum_lines.push('\n');
    }
    meta_records.sort();
    let meta_joined: String = meta_records.concat();
    Ok(VerifiedTar {
        tree_sums: sha256_hex(sum_lines.as_bytes()),
        tree_meta: sha256_hex(meta_joined.as_bytes()),
    })
}

/// Find the job in `store` owning `(src_host, att_key)` (checking snapshot first, then durable rows via
/// `job_id_hint` when the finished job lies beyond `store.finished_jobs_load_bytes`).
fn find_terminal_job(
    store: &Arc<Mutex<Box<dyn FabStore>>>,
    src_host: &str,
    att_key: &str,
    job_id_hint: Option<&str>,
) -> Option<JobRecord> {
    let g = store.lock().ok()?;
    let matches = |j: &JobRecord| {
        j.state.is_terminal()
            && j.assigned_host.as_deref() == Some(src_host)
            && artifact_key(j) == Some(att_key)
    };
    if let Some(j) = g.snapshot().jobs.values().find(|j| matches(j)) {
        return Some(j.clone());
    }
    let jid = job_id_hint?;
    g.read_back_job(jid).ok().flatten().filter(matches)
}

struct Target {
    vol: ColdVolume,
    root: Option<String>,
    /// Fab may put the box to sleep: it keeps its own outputs only, which are away with it anyway.
    may_sleep: bool,
}

/// The cold volumes of all usable online nodes, and the node root of `src_host`.
fn eligible_cold_volumes(
    store: &Arc<Mutex<Box<dyn FabStore>>>,
    src_host: &str,
    policy: &NodeGcPolicy,
    asleep: &BTreeSet<String>,
    now: u64,
) -> (Option<String>, Vec<Target>) {
    let Ok(g) = store.lock() else { return (None, Vec::new()) };
    let snap = g.snapshot();
    let src_root = snap.nodes.get(src_host).and_then(node_root_of);
    let mut vols = Vec::new();
    for node in snap.nodes.values() {
        if node.status != NodeStatus::Online { continue; }
        if crate::node_gc::NodeGcBook::node_excluded(policy, node) { continue; }
        if crate::node_gc::NodeGcBook::node_held(snap, node, now) { continue; }
        if asleep.contains(&node.host) { continue; }
        let may_sleep = crate::node_power::can_autosleep(node, &policy.lifecycle);
        for vol in cold_volumes_from_node(node) {
            vols.push(Target { vol, root: node_root_of(node), may_sleep });
        }
    }
    (src_root, vols)
}

/// Orders `vols` trusted first, then by the room over each volume's floor, most first; a volume that does not answer is last.
fn by_room(runner: &NodeRunner, vols: &mut Vec<Target>, timeout: Option<Duration>) {
    let mut rooms: Vec<(u64, Target)> = std::mem::take(vols)
        .into_iter()
        .map(|t| {
            let out = runner.ssh_in_root(&t.vol.host, t.root.as_deref(), COLD_OUTPUTS_REMOTE_SH, &["room", &t.vol.path], SshCallOpts { timeout, ..SshCallOpts::default() });
            let kib = out.ok().filter(|o| o.rc == 0).and_then(|o| o.stdout.lines().find_map(|l| l.strip_prefix("ROOM\t")?.trim().parse::<u64>().ok()));
            (kib.unwrap_or(0).saturating_sub(t.vol.keep_free_gb.saturating_mul(1024 * 1024)), t)
        })
        .collect();
    rooms.sort_by(|a, b| {
        let key = |(room, t): &(u64, Target)| (!t.vol.one_copy, std::cmp::Reverse(*room), t.vol.host.clone(), t.vol.name.clone());
        key(a).cmp(&key(b))
    });
    vols.extend(rooms.into_iter().map(|(_, t)| t));
}

/// What `src_host` holds cold for other boxes, when fab may put it to sleep: those trees move on to a box that stays on.
fn foreign_replicas(
    runner: &NodeRunner,
    store: &Arc<Mutex<Box<dyn FabStore>>>,
    src_host: &str,
    src_root: Option<&str>,
    policy: &NodeGcPolicy,
    timeout: Option<Duration>,
    errors: &mut Vec<String>,
) -> Vec<Candidate> {
    let node = store.lock().ok().and_then(|g| g.snapshot().nodes.get(src_host).cloned());
    let Some(node) = node.filter(|n| crate::node_power::can_autosleep(n, &policy.lifecycle)) else { return Vec::new() };
    let mut out = Vec::new();
    for vol in cold_volumes_from_node(&node) {
        match runner.ssh_in_root(src_host, src_root, COLD_OUTPUTS_REMOTE_SH, &["foreign", &vol.path, src_host], SshCallOpts { timeout, ..SshCallOpts::default() }) {
            Ok(o) if o.rc == 0 => out.extend(parse_candidates(&o.stdout, src_host, Some(&vol.path))),
            Ok(o) => errors.push(format!("foreign on {src_host} exited {}: {}", o.rc, o.stderr.trim())),
            Err(e) => errors.push(format!("foreign on {src_host}: {}", e.message)),
        }
    }
    out
}

/// Offload unmarked finished outputs on `src_host` past `policy.gc_out_fetched_h` (oldest first) to declared cold
/// volumes, persisting verified locations and verifying durable read-back BEFORE retiring fast storage under lock.
/// The node's gc waits on this pass, so it takes no further output once it has run the bound its ssh calls have.
pub fn offload_node_outputs(
    runner: &NodeRunner,
    store: &Arc<Mutex<Box<dyn FabStore>>>,
    src_host: &str,
    policy: &NodeGcPolicy,
    asleep: &BTreeSet<String>,
    max_tar_bytes: usize,
) -> OffloadSummary {
    offload_node_outputs_for(runner, store, src_host, policy, asleep, max_tar_bytes, Duration::from_secs(policy.gc_timeout_s.min(600)))
}

/// The same with its bound named: one output is always taken, no further one once `bound` has run.
pub fn offload_node_outputs_for(
    runner: &NodeRunner,
    store: &Arc<Mutex<Box<dyn FabStore>>>,
    src_host: &str,
    policy: &NodeGcPolicy,
    asleep: &BTreeSet<String>,
    max_tar_bytes: usize,
    bound: Duration,
) -> OffloadSummary {
    let mut summary = OffloadSummary::default();
    if policy.gc_out_fetched_h == 0 {
        return summary;
    }
    let now = now_ms();
    let (src_root, mut cold_vols) = eligible_cold_volumes(store, src_host, policy, asleep, now);
    if cold_vols.is_empty() {
        return summary;
    }
    // Fail fast if no quorum can possibly exist (e.g. a single untrusted volume with no other cold volume).
    let has_trusted = cold_vols.iter().any(|t| t.vol.one_copy);
    if !has_trusted && cold_vols.len() < 2 {
        summary.kept.push((src_host.to_owned(), "only one untrusted cold volume declared; need 2 independent replicas".to_owned()));
        return summary;
    }

    let age_s = policy.gc_out_fetched_h.saturating_mul(3600).max(crate::node_gc::GC_IDLE_S);
    let age_s_str = age_s.to_string();
    let grace_s_str = policy.gc_claim_start_grace_s.to_string();
    let timeout = Some(Duration::from_secs(policy.gc_timeout_s.min(600)));
    let list_out = match runner.ssh_in_root(
        src_host,
        src_root.as_deref(),
        COLD_OUTPUTS_REMOTE_SH,
        &["list", &age_s_str, &grace_s_str],
        SshCallOpts { timeout, ..SshCallOpts::default() },
    ) {
        Ok(o) if o.rc == 0 => o,
        Ok(o) => {
            summary.errors.push(format!("list on {src_host} exited {}: {}", o.rc, o.stderr.trim()));
            return summary;
        }
        Err(e) => {
            summary.errors.push(format!("list on {src_host}: {}", e.message));
            return summary;
        }
    };

    let mut candidates = foreign_replicas(runner, store, src_host, src_root.as_deref(), policy, timeout, &mut summary.errors);
    candidates.extend(parse_candidates(&list_out.stdout, src_host, None));
    if !candidates.is_empty() {
        by_room(runner, &mut cold_vols, timeout);
    }
    let listed = candidates.len();
    let begun = Instant::now();
    for (taken, cand) in candidates.into_iter().enumerate() {
        if taken > 0 && begun.elapsed() >= bound {
            summary.waiting = listed - taken;
            break;
        }
        let Some(job) = find_terminal_job(store, &cand.origin, &cand.att, cand.job_id.as_deref()) else {
            summary.kept.push((cand.att, "no matching terminal job record in store".to_owned()));
            continue;
        };
        // Cold places of the job other than the tree being moved on: they stay on its record.
        let mut others: Vec<ArtifactLocation> = Vec::new();
        if let Some((ref root, _)) = cand.from {
            let held = artifact_places(&job);
            if !held.iter().any(|l| l.host == src_host && l.root.as_deref() == Some(root)) {
                summary.kept.push((cand.att, "the job's record does not name this cold tree".to_owned()));
                continue;
            }
            others = held.into_iter().filter(|l| l.volume.is_some() && !(l.host == src_host && l.root.as_deref() == Some(root))).collect();
        } else if job.extra.get(ARTIFACT_FAST_RETIRED_KEY).and_then(Value::as_bool) == Some(true) {
            summary.kept.push((cand.att, "already marked retired".to_owned()));
            continue;
        }

        let need_kib = cand.bytes.div_ceil(1024);
        let need_kib_s = need_kib.to_string();
        struct VerifiedReplica {
            loc: ArtifactLocation,
            vol_path: String,
            expected_sums: String,
            expected_meta: String,
            node_root: Option<String>,
            created: bool,
        }
        let mut verified_replicas: Vec<VerifiedReplica> = Vec::new();
        // A cold tree is not retired under the fast lock, so it needs no fingerprint.
        let mut src_fp: Option<String> = cand.from.as_ref().map(|_| String::new());
        let from_root = cand.from.as_ref().map(|(root, _)| root.as_str());
        let mut targets: Vec<&Target> = cold_vols.iter().filter(|t| !t.may_sleep || t.vol.host == cand.origin).collect();
        targets.sort_by_key(|t| (!t.vol.one_copy, t.vol.host != cand.origin));
        let mut cached_tar: Option<(Vec<u8>, VerifiedTar)> = None;
        let mut reject_reasons: Vec<String> = Vec::new();

        for Target { vol, root: vol_root, .. } in targets {
            let locs_only: Vec<ArtifactLocation> = verified_replicas.iter().map(|r| r.loc.clone()).collect();
            if quorum_met(&locs_only) {
                break;
            }
            let floor_kib_s = vol.keep_free_gb.saturating_mul(1024 * 1024).to_string();
            if vol.host == src_host && cand.from.is_none() {
                let copy_out = runner.ssh_in_root(
                    src_host,
                    src_root.as_deref(),
                    COLD_OUTPUTS_REMOTE_SH,
                    &["copy_local", &cand.att, &vol.path, &cand.origin, &floor_kib_s, &cand.manifest_sha, &need_kib_s, &grace_s_str],
                    SshCallOpts { timeout, ..SshCallOpts::default() },
                );
                match copy_out {
                    Ok(o) if o.rc == 0 => {
                        let line = o.stdout.lines().find(|l| l.starts_with("OK\t")).unwrap_or("");
                        let cols: Vec<&str> = line.split('\t').collect();
                        if cols.len() != 8 || cols[3] != cand.manifest_sha {
                            reject_reasons.push(format!("{}/{}: malformed copy_local proof", vol.host, vol.name));
                            continue;
                        }
                        let (dev, cold_root, sums, meta, fp, created) = (cols[1], cols[2], cols[4], cols[5], cols[6], cols[7]);
                        if dev == cand.src_dev {
                            reject_reasons.push(format!("{}/{}: same device as fast output", vol.host, vol.name));
                            continue;
                        }
                        if replica_already_on_device_or_root(&locs_only, &vol.host, dev, cold_root) {
                            if created == "1" && !locs_only.iter().any(|r| r.host == vol.host && r.root.as_deref() == Some(cold_root)) {
                                let _ = runner.ssh_in_root(
                                    &vol.host,
                                    vol_root.as_deref(),
                                    COLD_OUTPUTS_REMOTE_SH,
                                    &["cleanup_replica", &cand.att, &vol.path, &cand.origin],
                                    SshCallOpts { timeout, ..SshCallOpts::default() },
                                );
                            }
                            reject_reasons.push(format!("{}/{}: shares device {dev} or destination with existing replica", vol.host, vol.name));
                            continue;
                        }
                        // Prove same-box cold replica is fetchable through the exact job.artifacts tar path and
                        // matches both the manifest and fetch-visible tree_meta BEFORE retiring fast storage.
                        let fetch_check = valid_cold_out_root(cold_root).and_then(|_| {
                            match runner.fetch_artifacts_tar_raw(
                                &vol.host,
                                vol_root.as_deref(),
                                &cand.att,
                                Some(cold_root),
                                max_tar_bytes,
                            )? {
                                Some(bytes) => {
                                    let verified = verify_tar_against_manifest(
                                        &bytes,
                                        &cand.manifest_sha,
                                        &job.job_id,
                                        &cand.att,
                                    )?;
                                    if verified.tree_meta != meta {
                                        return Err(FabError::bad_request(
                                            "same-box cold fetch tree_meta mismatch",
                                        ));
                                    }
                                    Ok(())
                                }
                                None => Err(FabError::bad_request("same-box cold replica missing on fetch")),
                            }
                        });
                        if let Err(e) = fetch_check {
                            if created == "1" {
                                let _ = runner.ssh_in_root(
                                    &vol.host,
                                    vol_root.as_deref(),
                                    COLD_OUTPUTS_REMOTE_SH,
                                    &["cleanup_replica", &cand.att, &vol.path, &cand.origin],
                                    SshCallOpts { timeout, ..SshCallOpts::default() },
                                );
                            }
                            reject_reasons.push(format!("{}/{}: fetch verification failed: {}", vol.host, vol.name, e.message));
                            continue;
                        }
                        if src_fp.is_none() {
                            src_fp = Some(fp.to_owned());
                        }
                        verified_replicas.push(VerifiedReplica {
                            loc: ArtifactLocation {
                                host: vol.host.clone(),
                                key: cand.att.clone(),
                                root: Some(cold_root.to_owned()),
                                volume: Some(vol.name.clone()),
                                manifest_sha256: Some(cand.manifest_sha.clone()),
                                tree_meta_sha256: Some(meta.to_owned()),
                                device_id: Some(dev.to_owned()),
                                one_copy: vol.one_copy,
                                verified_ms: Some(now_ms()),
                            },
                            vol_path: vol.path.clone(),
                            expected_sums: sums.to_owned(),
                            expected_meta: meta.to_owned(),
                            node_root: vol_root.clone(),
                            created: created == "1",
                        });
                    }
                    Ok(o) => reject_reasons.push(format!("{}/{}: {}", vol.host, vol.name, o.stderr.trim())),
                    Err(e) => reject_reasons.push(format!("{}/{}: {}", vol.host, vol.name, e.message)),
                }
            } else {
                if src_fp.is_none() {
                    match runner.ssh_in_root(
                        src_host,
                        src_root.as_deref(),
                        COLD_OUTPUTS_REMOTE_SH,
                        &["fingerprint", &cand.att, &cand.manifest_sha, &grace_s_str],
                        SshCallOpts { timeout, ..SshCallOpts::default() },
                    ) {
                        Ok(o) if o.rc == 0 => {
                            if let Some(fp) = o.stdout.lines().find_map(|l| l.strip_prefix("OK\t")) {
                                src_fp = Some(fp.to_owned());
                            } else {
                                reject_reasons.push("origin fingerprint malformed".to_owned());
                                break;
                            }
                        }
                        Ok(o) => {
                            reject_reasons.push(format!("origin fingerprint failed: {}", o.stderr.trim()));
                            break;
                        }
                        Err(e) => {
                            reject_reasons.push(format!("origin fingerprint: {}", e.message));
                            break;
                        }
                    }
                }
                if cached_tar.is_none() {
                    match runner.fetch_artifacts_tar_raw(src_host, src_root.as_deref(), &cand.att, from_root, max_tar_bytes) {
                        Ok(Some(bytes)) => {
                            match verify_tar_against_manifest(&bytes, &cand.manifest_sha, &job.job_id, &cand.att) {
                                Ok(v) => cached_tar = Some((bytes, v)),
                                Err(e) => {
                                    reject_reasons.push(format!("origin tar verification failed: {}", e.message));
                                    break;
                                }
                            }
                        }
                        Ok(None) => {
                            reject_reasons.push("origin tar missing".to_owned());
                            break;
                        }
                        Err(e) => {
                            reject_reasons.push(format!("origin tar fetch: {}", e.message));
                            break;
                        }
                    }
                }
                let Some((ref tar_bytes, ref verified)) = cached_tar else { break };
                let unpack_out = runner.ssh_in_root(
                    &vol.host,
                    vol_root.as_deref(),
                    COLD_OUTPUTS_REMOTE_SH,
                    &[
                        "unpack_remote",
                        &cand.att,
                        &vol.path,
                        &cand.origin,
                        &floor_kib_s,
                        &cand.manifest_sha,
                        &need_kib_s,
                        &verified.tree_sums,
                        &verified.tree_meta,
                    ],
                    SshCallOpts { timeout, stdin_bytes: Some(tar_bytes), ..SshCallOpts::default() },
                );
                match unpack_out {
                    Ok(o) if o.rc == 0 => {
                        let line = o.stdout.lines().find(|l| l.starts_with("OK\t")).unwrap_or("");
                        let cols: Vec<&str> = line.split('\t').collect();
                        if cols.len() != 5 || cols[3] != cand.manifest_sha {
                            reject_reasons.push(format!("{}/{}: malformed unpack_remote proof", vol.host, vol.name));
                            continue;
                        }
                        let (dev, cold_root, created) = (cols[1], cols[2], cols[4] == "1");
                        if replica_already_on_device_or_root(&locs_only, &vol.host, dev, cold_root) {
                            if created && !locs_only.iter().any(|r| r.host == vol.host && r.root.as_deref() == Some(cold_root)) {
                                let _ = runner.ssh_in_root(
                                    &vol.host,
                                    vol_root.as_deref(),
                                    COLD_OUTPUTS_REMOTE_SH,
                                    &["cleanup_replica", &cand.att, &vol.path, &cand.origin],
                                    SshCallOpts { timeout, ..SshCallOpts::default() },
                                );
                            }
                            reject_reasons.push(format!("{}/{}: shares device {dev} or destination with existing replica", vol.host, vol.name));
                            continue;
                        }
                        verified_replicas.push(VerifiedReplica {
                            loc: ArtifactLocation {
                                host: vol.host.clone(),
                                key: cand.att.clone(),
                                root: Some(cold_root.to_owned()),
                                volume: Some(vol.name.clone()),
                                manifest_sha256: Some(cand.manifest_sha.clone()),
                                tree_meta_sha256: Some(verified.tree_meta.clone()),
                                device_id: Some(dev.to_owned()),
                                one_copy: vol.one_copy,
                                verified_ms: Some(now_ms()),
                            },
                            vol_path: vol.path.clone(),
                            expected_sums: verified.tree_sums.clone(),
                            expected_meta: verified.tree_meta.clone(),
                            node_root: vol_root.clone(),
                            created,
                        });
                    }
                    Ok(o) => reject_reasons.push(format!("{}/{}: {}", vol.host, vol.name, o.stderr.trim())),
                    Err(e) => reject_reasons.push(format!("{}/{}: {}", vol.host, vol.name, e.message)),
                }
            }
        }

        let final_locs: Vec<ArtifactLocation> = verified_replicas.iter().map(|r| r.loc.clone()).collect();
        if !quorum_met(&final_locs) || src_fp.is_none() {
            for r in verified_replicas.iter().filter(|r| r.created) {
                let _ = runner.ssh_in_root(
                    &r.loc.host,
                    r.node_root.as_deref(),
                    COLD_OUTPUTS_REMOTE_SH,
                    &["cleanup_replica", &cand.att, &r.vol_path, &cand.origin],
                    SshCallOpts { timeout, ..SshCallOpts::default() },
                );
            }
            let why = if reject_reasons.is_empty() {
                "cold quorum not met (untrusted disk needs 2 independent replicas)".to_owned()
            } else {
                reject_reasons.join("; ")
            };
            summary.kept.push((cand.att, why));
            continue;
        }

        // Step 4a: Live cold volume complete-tree read-back verification on EVERY verified replica BEFORE committing.
        let mut all_readback_ok = true;
        for r in &verified_replicas {
            let rb = runner.ssh_in_root(
                &r.loc.host,
                r.node_root.as_deref(),
                COLD_OUTPUTS_REMOTE_SH,
                &["readback", &cand.att, &r.vol_path, &cand.origin, &cand.manifest_sha, &r.expected_sums, &r.expected_meta],
                SshCallOpts { timeout, ..SshCallOpts::default() },
            );
            match rb {
                Ok(o) if o.rc == 0 && o.stdout.lines().any(|l| l == "OK") => {}
                Ok(o) => {
                    all_readback_ok = false;
                    summary.kept.push((cand.att.clone(), format!("cold read-back failed on {}: {}", r.loc.host, o.stderr.trim())));
                    break;
                }
                Err(e) => {
                    all_readback_ok = false;
                    summary.kept.push((cand.att.clone(), format!("cold read-back on {}: {}", r.loc.host, e.message)));
                    break;
                }
            }
        }
        if !all_readback_ok {
            continue;
        }

        others.retain(|o| !final_locs.iter().any(|l| l.host == o.host && l.root == o.root));
        let final_locs: Vec<ArtifactLocation> = others.into_iter().chain(final_locs).collect();

        // Step 4b: Durable commit to FabStore (keep fast_retired = false until after durable store read-back & locked retire).
        let encoded_locs = match serde_json::to_value(&final_locs) {
            Ok(v) => v,
            Err(e) => {
                summary.errors.push(format!("encode locations for {}: {e}", cand.att));
                continue;
            }
        };
        let commit_res = store.lock().map_err(|_| FabError::internal("store lock poisoned")).and_then(|mut g| {
            let mut updater = |j: &mut JobRecord| -> Result<(), FabError> {
                if !j.state.is_terminal() || j.assigned_host.as_deref() != Some(cand.origin.as_str()) || artifact_key(j) != Some(cand.att.as_str()) {
                    return Err(FabError::conflict("job changed before cold location commit"));
                }
                j.extra.insert(ARTIFACT_LOCATIONS_KEY.to_owned(), encoded_locs.clone());
                Ok(())
            };
            g.persist_job_extra(&job.job_id, &mut updater)
        });
        if let Err(e) = commit_res {
            summary.errors.push(format!("persist cold locations for {}: {}", cand.att, e.message));
            continue;
        }

        // Step 4c: Durable store read-back verification (proves the record survives restart on disk before fast retires).
        let store_readback_ok = store
            .lock()
            .map_err(|_| FabError::internal("store lock poisoned"))
            .and_then(|g| g.read_back_job(&job.job_id))
            .ok()
            .flatten()
            .is_some_and(|persisted| {
                let read_places = artifact_places(&persisted);
                final_locs.iter().all(|want| {
                    read_places.iter().any(|got| {
                        got.host == want.host
                            && got.key == want.key
                            && got.root == want.root
                            && got.manifest_sha256 == want.manifest_sha256
                            && got.tree_meta_sha256 == want.tree_meta_sha256
                    })
                })
            });
        if !store_readback_ok {
            summary.errors.push(format!("durable store read-back verification failed for {}", cand.att));
            continue;
        }
        summary.offloaded += 1;

        if let Some((_, ref vol_path)) = cand.from {
            let _ = runner.ssh_in_root(
                src_host,
                src_root.as_deref(),
                COLD_OUTPUTS_REMOTE_SH,
                &["cleanup_replica", &cand.att, vol_path, &cand.origin],
                SshCallOpts { timeout, ..SshCallOpts::default() },
            );
            summary.retired += 1;
            continue;
        }

        // Step 5: Retire fast storage under the output directory's exclusive lock (rechecking attempt, manifest, holds, receipt).
        let Some(ref fp) = src_fp else { continue };
        let retire_out = runner.ssh_in_root(
            src_host,
            src_root.as_deref(),
            COLD_OUTPUTS_REMOTE_SH,
            &["retire_fast", &cand.att, &cand.manifest_sha, fp, &grace_s_str],
            SshCallOpts { timeout, ..SshCallOpts::default() },
        );
        match retire_out {
            Ok(o) if o.rc == 0 && o.stdout.lines().any(|l| l.starts_with("RETIRED\t")) => {
                let mark_res = store.lock().map_err(|_| FabError::internal("store lock poisoned")).and_then(|mut g| {
                    let mut updater = |j: &mut JobRecord| -> Result<(), FabError> {
                        j.extra.insert(ARTIFACT_FAST_RETIRED_KEY.to_owned(), json!(true));
                        Ok(())
                    };
                    g.persist_job_extra(&job.job_id, &mut updater)
                });
                if let Err(e) = mark_res {
                    summary.errors.push(format!("mark fast_retired for {}: {}", cand.att, e.message));
                }
                summary.retired += 1;
            }
            Ok(o) if o.rc == 75 => {
                let why = o.stdout.lines().find_map(|l| l.strip_prefix("BUSY\t")).unwrap_or("busy or held");
                summary.kept.push((cand.att, format!("retire deferred: {why}")));
            }
            Ok(o) => {
                summary.errors.push(format!("retire_fast on {src_host} for {} exited {}: {}", cand.att, o.rc, o.stderr.trim()));
            }
            Err(e) => {
                summary.errors.push(format!("retire_fast on {src_host} for {}: {}", cand.att, e.message));
            }
        }
    }

    summary
}

/// Reap expired outputs on `node`'s declared cold volumes under each output directory's exclusive lock,
/// honoring `policy.gc_out_cold_keep_days` for unreceived outputs and `policy.gc_out_fetched_h` for received ones.
pub fn reap_node_cold_outputs(
    runner: &NodeRunner,
    node: &NodeRecord,
    policy: &NodeGcPolicy,
) -> ColdReapSummary {
    let mut summary = ColdReapSummary::default();
    let vols = cold_volumes_from_node(node);
    if vols.is_empty() {
        return summary;
    }
    let nr = node_root_of(node);
    let cold_days = policy.gc_out_cold_keep_days.to_string();
    let fetch_h = policy.gc_out_fetched_h.to_string();
    let idle_s = crate::node_gc::GC_IDLE_S.to_string();
    let timeout = Some(Duration::from_secs(policy.gc_timeout_s.min(600)));
    for vol in vols {
        match runner.ssh_in_root(
            &node.host,
            nr.as_deref(),
            COLD_OUTPUTS_REMOTE_SH,
            &["reap_cold", &vol.path, &cold_days, &fetch_h, &idle_s],
            SshCallOpts { timeout, ..SshCallOpts::default() },
        ) {
            Ok(o) if o.rc == 0 => {
                for line in o.stdout.lines() {
                    if let Some(rest) = line.strip_prefix("REAPED\t") {
                        let mut cols = rest.split('\t');
                        if let Some(b) = cols.next().and_then(|s| s.parse::<u64>().ok()) {
                            summary.reaped += 1;
                            summary.freed_bytes = summary.freed_bytes.saturating_add(b);
                        }
                    } else if let Some(rest) = line.strip_prefix("KEPT\t") {
                        let mut cols = rest.splitn(2, '\t');
                        if let (Some(att), Some(why)) = (cols.next(), cols.next()) {
                            summary.kept.push((att.to_owned(), why.to_owned()));
                        }
                    }
                }
            }
            Ok(o) => summary.errors.push(format!("reap_cold on {}/{}: rc {}: {}", node.host, vol.name, o.rc, o.stderr.trim())),
            Err(e) => summary.errors.push(format!("reap_cold on {}/{}: {}", node.host, vol.name, e.message)),
        }
    }
    summary
}
