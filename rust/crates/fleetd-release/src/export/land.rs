//! The one private-names measure at the land boundary: how many private-name occurrences a commit adds to every tracked file a base does not hold, the tests and fixtures the export omits included.
//!
//! `fab release export <tip> --check --onto <main>` runs it on the merge of the tip onto main, and
//! `scripts/land-gate --export` reads that one answer, so a builder's green is the batch's green. It was two
//! checks: the builder's export check read only the export tree of the tip, and land-gate ran its own Go copy
//! (checks/private_land.go) over the merge, so two tips passed the first and failed the second with 4 and 7 names.
//!
//! The names come from the hub's names table (the export's own loader, `scrub::names_for_keys`) under the keys the
//! base's checks/settings.json names (`leak.names_keys`); the base supplies the allow rows (`leak.allow_file`) and the
//! folders no scan reads (`unscanned_dirs`). Nothing it returns carries a name: a count, and each path with its names
//! masked to their entry numbers.

use super::blobcache;
use super::scrub::{mask_name_spans, name_parts, names_for_keys_from_bytes, word_name_spans};
use super::{git_cmd, read_git_tree, stream_git_objects, ResourceLimits};
use fleetd_infra::crypto::sha256_hex;
use fleetd_infra::fs::read_regular;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

/// What a merge adds: the total, and per path (masked) its count.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct PrivateLand {
    pub added: usize,
    pub paths: Vec<(String, usize)>,
}

/// One row of the allow file (`leak.allow_file`): a finding an id admits at its path.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AllowRow {
    code: String,
    path: String,
    #[serde(default)]
    token: String,
    #[serde(default)]
    id: String,
    why: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AllowDoc {
    rows: Vec<AllowRow>,
}

struct LeakPolicy {
    names_keys: Vec<String>,
    allow_file: String,
    id_len: usize,
    unscanned_dirs: Vec<String>,
}

fn is_full_hex_sha(s: &str) -> bool {
    fleetd_infra::crypto::is_lower_hex(s, 40)
}

fn git_out(repo: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let ran = git_cmd(repo, args, None, &[]).map_err(|e| e.to_string())?;
    if !ran.ok() {
        return Err(format!("git {} exited {:?}", args.first().copied().unwrap_or(""), ran.code()));
    }
    Ok(ran.out)
}

/// The blob at `rev:path`; Ok(None) when the tree does not hold that path.
fn read_at(repo: &Path, rev: &str, path: &str) -> Result<Option<Vec<u8>>, String> {
    let listed = git_out(repo, &["ls-tree", "-z", "--full-tree", "--end-of-options", rev, path])?;
    if listed.is_empty() {
        return Ok(None);
    }
    let spec = format!("{rev}:{path}");
    git_out(repo, &["cat-file", "blob", &spec]).map(Some)
}

fn leak_policy_with_raw(repo: &Path, base: &str) -> Result<(LeakPolicy, Vec<u8>), String> {
    let raw = read_at(repo, base, "checks/settings.json")?.ok_or("the base holds no checks/settings.json")?;
    let doc: serde_json::Value = serde_json::from_slice(&raw).map_err(|_| "the base's checks/settings.json does not parse")?;
    let leak = doc.get("leak").ok_or("checks/settings.json names no leak section")?;
    let strings = |v: Option<&serde_json::Value>| -> Vec<String> {
        v.and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_owned)).collect()).unwrap_or_default()
    };
    let names_keys = strings(leak.get("names_keys"));
    let allow_file = leak.get("allow_file").and_then(|v| v.as_str()).unwrap_or("").to_owned();
    let id_len = leak.get("id_len").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
    if names_keys.is_empty() || allow_file.is_empty() {
        return Err("checks/settings.json leak names no names_keys or allow_file".to_owned());
    }
    Ok((LeakPolicy { names_keys, allow_file, id_len, unscanned_dirs: strings(doc.get("unscanned_dirs")) }, raw))
}

/// The first `n` hex digits of the sha256 of the lower-cased token (checks' leakIDRaw): an allow row's id.
fn leak_id(token: &str, n: usize) -> String {
    let h = sha256_hex(token.to_ascii_lowercase().as_bytes());
    if n == 0 || n > h.len() { h } else { h[..n].to_owned() }
}

fn read_allow_with_raw(repo: &Path, base: &str, p: &LeakPolicy) -> Result<(Vec<AllowRow>, Option<Vec<u8>>), String> {
    let Some(raw) = read_at(repo, base, &p.allow_file)? else { return Ok((Vec::new(), None)) };
    let doc: AllowDoc = serde_json::from_slice(&raw).map_err(|_| format!("{} does not parse", p.allow_file))?;
    let min = p.id_len.max(8);
    for (k, a) in doc.rows.iter().enumerate() {
        let bad = if a.code.is_empty() || a.path.is_empty() || a.why.trim().is_empty() {
            "needs code, path and why"
        } else if a.token.is_empty() == a.id.is_empty() {
            "needs exactly one of token and id"
        } else if a.code == "PRIVATE_NAME" && !a.token.is_empty() {
            "admits a private name by its id, never the name (first 12 hex digits of sha256 of the word in small letters: printf NAME | sha256sum | cut -c1-12)"
        } else if !a.id.is_empty() && (a.id.len() < min || a.id.len() > 64 || !a.id.bytes().all(|b| b.is_ascii_hexdigit())) {
            "has an id that is not hex of the policy's length"
        } else {
            ""
        };
        if !bad.is_empty() {
            return Err(format!("{} row {} {bad}", p.allow_file, k + 1));
        }
    }
    Ok((doc.rows, Some(raw)))
}

fn admitted(allow: &[AllowRow], path: &str, token: &str) -> bool {
    allow.iter().any(|a| {
        a.code == "PRIVATE_NAME"
            && (path == a.path || (a.path.ends_with('/') && path.starts_with(&a.path)))
            && ((!a.token.is_empty() && a.token.eq_ignore_ascii_case(token))
                || (!a.id.is_empty() && a.id.eq_ignore_ascii_case(&leak_id(token, a.id.len()))))
    })
}

/// True when the path passes through a folder of one of these names (checks' inAny).
fn in_any(rel: &str, dirs: &[String]) -> bool {
    let parts: Vec<&str> = rel.split('/').collect();
    parts[..parts.len().saturating_sub(1)].iter().any(|p| dirs.iter().any(|d| d == p))
}

/// Occurrences per names entry in one text, not per spelling or line. A picture that may not ship is counted whole.
fn entry_counts(text: &[u8], parts: &[Vec<String>]) -> BTreeMap<usize, i64> {
    let mut counts: BTreeMap<usize, i64> = BTreeMap::new();
    let readable = super::picture::readable(text).and_then(Result::ok);
    for line in readable.as_deref().unwrap_or(text).split(|b| *b == b'\n') {
        for (_, _, entry) in word_name_spans(line, parts) {
            *counts.entry(entry).or_default() += 1;
        }
    }
    counts
}

/// What `after` adds over `before` at `path`, per names entry: a decrease cannot pay for another name, another file, or a
/// hit in the other surface (path or body).
fn added_over(path: &str, before: &BTreeMap<usize, i64>, after: &BTreeMap<usize, i64>, names: &[String], allow: &[AllowRow]) -> usize {
    let mut delta = after.clone();
    for (entry, n) in before {
        *delta.entry(*entry).or_default() -= n;
    }
    delta
        .into_iter()
        .filter(|(entry, n)| *n > 0 && !admitted(allow, path, &names[*entry - 1]))
        .map(|(_, n)| n as usize)
        .sum()
}

/// What `path`'s text adds over `before`, per names entry (allow rows subtracted): the one-line measure a commit's
/// private-name rung (fleetd-gates rail_private_name) reads a changed line with, so the commit and the land count a
/// name the same way.
pub fn increases(path: &str, before: &[u8], after: &[u8], names: &[String], parts: &[Vec<String>], allow: &[AllowRow]) -> usize {
    added_over(path, &entry_counts(before, parts), &entry_counts(after, parts), names, allow)
}

/// A side of a changed path in `diff-tree --raw`: its blob, or Err for a submodule or an id that names no object.
fn side_blob(mode: &str, oid: &str) -> Result<String, String> {
    if mode == "160000" {
        return Err("a changed path is a submodule, which this measure does not read".to_owned());
    }
    if oid.is_empty() || !oid.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()) || oid.bytes().all(|b| b == b'0') {
        return Err("the diff does not read".to_owned());
    }
    Ok(oid.to_owned())
}

struct ScanInputs {
    policy: LeakPolicy,
    names: Vec<String>,
    parts: Vec<Vec<String>>,
    allow: Vec<AllowRow>,
    policy_digest: String,
}

fn scan_inputs(repo: &Path, base: &str, names_path: &Path) -> Result<ScanInputs, String> {
    let (policy, settings_raw) = leak_policy_with_raw(repo, base)?;
    let names_raw = read_regular(names_path)
        .map_err(|_| "the names table cannot be read; a scan with no list is not clean".to_owned())?;
    let names = names_for_keys_from_bytes(&names_raw, &policy.names_keys)?;
    let parts = name_parts(&names);
    if parts.iter().any(Vec::is_empty) {
        return Err("a names entry holds no word".to_owned());
    }
    let (allow, allow_raw) = read_allow_with_raw(repo, base, &policy)?;
    let policy_digest = blobcache::name_counts_policy_digest(&names_raw, &settings_raw, allow_raw.as_deref());
    Ok(ScanInputs { policy, names, parts, allow, policy_digest })
}

/// Private names `tip` adds over `base`, in every tracked file (both full commit ids). Err when anything is unread:
/// the policy, the names table, the allow rows, the diff or a blob; an unread measure is never a zero.
pub fn private_names_added(repo: &Path, base: &str, tip: &str, names_path: &Path) -> Result<PrivateLand, String> {
    if !is_full_hex_sha(base) || !is_full_hex_sha(tip) {
        return Err("base and tip must be full commit ids".to_owned());
    }
    let revs = git_out(repo, &["rev-parse", &format!("{base}^{{commit}}"), &format!("{tip}^{{commit}}")])?;
    if String::from_utf8_lossy(&revs) != format!("{base}\n{tip}\n") {
        return Err("base and tip must name commits".to_owned());
    }
    let ScanInputs { policy, names, parts, allow, .. } = scan_inputs(repo, base, names_path)?;
    let raw = git_out(repo, &["diff-tree", "-r", "--no-commit-id", "--no-renames", "--ignore-submodules=none", "--raw", "--no-abbrev", "-z", base, tip, "--"])?;
    // -z --raw: ":OLD_MODE NEW_MODE OLD_OID NEW_OID STATUS" NUL PATH NUL, per changed path.
    let mut fields = raw.split(|b| *b == 0);
    // (path, the base's blob for a modified path, the tip's blob)
    let mut changed: Vec<(String, Option<String>, String)> = Vec::new();
    while let Some(meta) = fields.next().filter(|s| !s.is_empty()) {
        let path = fields.next().filter(|p| !p.is_empty()).ok_or("the diff does not read")?;
        let path = std::str::from_utf8(path).map_err(|_| "a changed path is not UTF-8")?.to_owned();
        let meta = std::str::from_utf8(meta).ok().and_then(|m| m.strip_prefix(':')).ok_or("the diff does not read")?;
        let [old_mode, new_mode, old_oid, new_oid, status] = meta.split(' ').collect::<Vec<_>>()[..] else {
            return Err("the diff does not read".to_owned());
        };
        if status == "D" || in_any(&path, &policy.unscanned_dirs) {
            continue;
        }
        // Only an addition has a new path; a rename is a deletion and an addition, so neither path nor body gets credit
        // from the old file.
        let old = match status {
            "A" => None,
            "M" | "T" => Some(side_blob(old_mode, old_oid)?),
            _ => return Err("the diff names a status this measure does not read".to_owned()),
        };
        changed.push((path, old, side_blob(new_mode, new_oid)?));
    }
    let wanted: std::collections::BTreeSet<String> =
        changed.iter().flat_map(|(_, old, new)| old.iter().chain(std::iter::once(new)).cloned()).collect();
    let mut counted: BTreeMap<String, BTreeMap<usize, i64>> = BTreeMap::new();
    stream_git_objects(repo, &wanted, &ResourceLimits::default(), |oid, kind, body| {
        if kind == "blob" {
            counted.insert(oid.to_owned(), entry_counts(&body, &parts));
        }
    })
    .map_err(|_| "a changed blob does not read")?;
    let none = BTreeMap::new();
    let mut out = PrivateLand::default();
    for (path, old, new) in changed {
        let after = counted.get(&new).ok_or("a changed path is not a blob in the tip")?;
        let (mut n, before) = match &old {
            None => (increases(&path, b"", path.as_bytes(), &names, &parts, &allow), &none),
            Some(o) => (0, counted.get(o).ok_or("a modified path is not a blob in the base")?),
        };
        n += added_over(&path, before, after, &names, &allow);
        if n > 0 {
            out.added += n;
            out.paths.push((mask_name_spans(&path, &parts), n));
        }
    }
    Ok(out)
}

/// The backlog at one commit, not a merge delta. Only counts and safe top-level prefixes leave this scan.
/// Uses `NameCountsCache` bounded by `verdict_cache_entries` (`0` disables caching); when `disk_dir` is
/// `Some` the per-blob counts are also read from and written to the disk verdict cache under it, under the same fail-closed gate
/// (the names table, policy and allow rows all read cleanly before any cache is consulted).
pub fn private_names_by_prefix_with_disk(
    repo: &Path,
    rev: &str,
    names_path: &Path,
    verdict_cache_entries: usize,
    disk_dir: Option<&Path>,
) -> Result<BTreeMap<String, usize>, String> {
    let resolved = git_out(repo, &["rev-parse", "--verify", "--end-of-options", &format!("{rev}^{{commit}}")])
        .map_err(|_| "cannot resolve the revision")?;
    let commit = std::str::from_utf8(&resolved).ok().and_then(|s| s.strip_suffix('\n'))
        .filter(|s| !rev.is_empty() && is_full_hex_sha(s)).ok_or("invalid commit id")?;
    // Fail-closed BEFORE touching any cache: an unreadable names table, policy, or allow file returns Err (UNKNOWN).
    let ScanInputs { policy, names, parts, allow, policy_digest } = scan_inputs(repo, commit, names_path)
        .map_err(|_| "cannot read the scan inputs")?;
    let limits = ResourceLimits::default();
    let tree = read_git_tree(repo, commit, &limits).map_err(|_| "cannot read the tracked tree")?;
    // The policy just read from this commit must also be present in the recursive listing.
    if !tree.contains_key("checks/settings.json") {
        return Err("incomplete tracked tree".to_owned());
    }
    let mut tracked: Vec<(String, String)> = Vec::new();
    for (path, entry) in tree {
        // The shared reader decodes lossily. Even a literal replacement character is ambiguous here.
        if path.is_empty() || path.contains(char::REPLACEMENT_CHARACTER) {
            return Err("a tracked path is not unambiguous UTF-8".to_owned());
        }
        if in_any(&path, &policy.unscanned_dirs) {
            continue;
        }
        if entry.kind != "blob" {
            return Err("a tracked entry is not a blob".to_owned());
        }
        tracked.push((entry.oid, path));
    }

    let repo_key = blobcache::repo_cache_key(repo);
    let disk = disk_dir.and_then(super::verdictdisk::VerdictDisk::open);
    let lookup_pairs: Vec<(&str, &str)> = tracked
        .iter()
        .map(|(oid, path)| (oid.as_str(), path.as_str()))
        .collect();
    let cached = blobcache::name_counts_get_many(&repo_key, &policy_digest, &lookup_pairs, verdict_cache_entries, disk.as_ref());

    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut record_bucket = |path: &str, n: usize| {
        if n == 0 { return; }
        let prefix = path.find('/').map_or("/", |i| &path[..=i]);
        // Never let an allow row authorize printing a name, including one embedded in a longer word.
        let folded = prefix.to_ascii_lowercase();
        let private = names.iter().any(|name| folded.contains(name.as_str())) || !word_name_spans(prefix.as_bytes(), &parts).is_empty();
        let key = if private { "<redacted>" } else { prefix };
        *counts.entry(key.to_owned()).or_default() += n;
    };

    let mut paths_by_oid: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (oid, path) in tracked {
        if let Some(&body_n) = cached.get(&(oid.clone(), path.clone())) {
            let n = increases(&path, b"", path.as_bytes(), &names, &parts, &allow) + body_n;
            record_bucket(&path, n);
        } else {
            paths_by_oid.entry(oid).or_default().push(path);
        }
    }

    // Stream ONLY cache-miss blobs, counting each at every path (both allow rows and buckets depend on path).
    if !paths_by_oid.is_empty() {
        let oids = paths_by_oid.keys().cloned().collect();
        let mut computed: Vec<(String, String, usize)> = Vec::new();
        stream_git_objects(repo, &oids, &limits, |oid, kind, body| {
            if kind != "blob" { return; } // Leave it pending so the scan fails below.
            let Some(paths) = paths_by_oid.remove(oid) else { return };
            for path in paths {
                let body_n = increases(&path, b"", &body, &names, &parts, &allow);
                let n = increases(&path, b"", path.as_bytes(), &names, &parts, &allow) + body_n;
                record_bucket(&path, n);
                computed.push((oid.to_owned(), path, body_n));
            }
        }).map_err(|_| "cannot read the tracked blobs")?;
        if !paths_by_oid.is_empty() {
            return Err("not every tracked object was read as a blob".to_owned());
        }
        blobcache::name_counts_insert_many(&repo_key, &policy_digest, computed, verdict_cache_entries, disk.as_ref());
    }
    Ok(counts)
}
