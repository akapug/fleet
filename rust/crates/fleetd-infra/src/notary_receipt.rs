//! Reads and verifies existing receipts at `<git common dir>/fleet-push-verdicts/<sha>.json`, MAC-keyed by
//! `<fab home>/_global/push-verdict.key` (0600, reader's own uid, >= 32 bytes). Shared by `fleet notary SHA`
//! (`fleetd-front/src/notary/receipt.rs`) and `/landed` (`fleetd-console/src/estate_readers.rs`).

use crate::pyjson::{self, PyJson};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

pub const DISCLAIMER: &str = "Notary receipt shows the record unaltered, its origin, and what that executor saw; not that the work is right.";
const UNKNOWN: &str = "UNKNOWN";
const VERDICTS: &str = "fleet-push-verdicts";
const MAX_BYTES: u64 = 524_288;
const KEY_MAX: u64 = 256;
const GIT_WAIT: Duration = Duration::from_secs(30);
const BATCH_CHUNK: usize = 256;
const BATCH_OUT_CAP: usize = 64 * 1024;
const TREE_OID_CACHE_CAP: usize = 2048;

#[derive(Default)]
struct TreeOidCache {
    seq: u64,
    entries: HashMap<(PathBuf, String), (u64, String)>,
}

static TREE_OID_CACHE: OnceLock<Mutex<TreeOidCache>> = OnceLock::new();

fn tree_oid_cache() -> &'static Mutex<TreeOidCache> {
    TREE_OID_CACHE.get_or_init(|| {
        crate::heap::register(|| {
            use crate::heap::Reading;
            let r = Reading::new(
                "infra.notary_receipt.tree_oid_cache",
                "notary_receipt.rs:TREE_OID_CACHE",
                "immutable commit->tree OID cache for verified push receipts",
            )
            .bound(TREE_OID_CACHE_CAP);
            let Some(held) = TREE_OID_CACHE.get() else {
                return Some(vec![r.entries(0)]);
            };
            Some(vec![r.read(held, |r, c| r.entries(c.entries.len()))])
        });
        Mutex::new(TreeOidCache::default())
    })
}

#[cfg(test)]
thread_local! {
    static THREAD_CAT_FILE_SPAWNS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}
const SELECTION_ENV: [&str; 7] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_PREFIX",
];

pub fn is_sha(word: &str) -> bool {
    (word.len() == 40 || word.len() == 64)
        && word.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// One receipt read: its state, the record when one was read and trusted enough to show, why, and the raw bytes when
/// the record is unaltered.
pub struct Read {
    pub state: &'static str,
    pub record: Option<PyJson>,
    pub reason: String,
    pub raw: Option<String>,
}

impl Read {
    fn is(state: &'static str, reason: impl Into<String>) -> Read {
        Read { state, record: None, reason: reason.into(), raw: None }
    }
}

/// (rc, stdout) of one git read in `repo`, its selection variables dropped; rc -1 when git did not run inside its wait.
fn git(repo: &Path, args: &[&str]) -> (i32, String) {
    let mut cmd = std::process::Command::new("git");
    cmd.arg("-C").arg(repo).args(args).env("GIT_TERMINAL_PROMPT", "0");
    for key in SELECTION_ENV {
        cmd.env_remove(key);
    }
    match crate::child::capped(&mut cmd, None, GIT_WAIT, BATCH_OUT_CAP) {
        Ok(done) => (done.code().unwrap_or(-1), done.out_text().trim().to_owned()),
        Err(e) => (-1, e.to_string()),
    }
}

/// Resolve `<sha>^{tree}` for each SHA in `shas` against `common_dir` in at most ceil(misses/256) git spawns,
/// reusing cached immutable `(canonical_common_dir, commit_sha) -> tree_oid` hits with zero spawns.
/// Only positive resolved tree OIDs are cached; missing objects and git errors are never cached.
fn batch_trees(common_dir: &Path, shas: &[&str]) -> Result<Vec<Option<String>>, String> {
    let repo_key = std::fs::canonicalize(common_dir).unwrap_or_else(|_| common_dir.to_path_buf());
    let mut out: Vec<Option<String>> = vec![None; shas.len()];
    let mut missing: Vec<(usize, &str)> = Vec::new();
    {
        let mut cache = tree_oid_cache().lock().unwrap_or_else(|p| p.into_inner());
        for (idx, &sha) in shas.iter().enumerate() {
            let key = (repo_key.clone(), sha.to_owned());
            if let Some(entry) = cache.entries.get(&key).map(|(_, v)| v.clone()) {
                cache.seq = cache.seq.wrapping_add(1);
                let seq = cache.seq;
                if let Some(slot) = cache.entries.get_mut(&key) {
                    slot.0 = seq;
                }
                out[idx] = Some(entry);
            } else {
                missing.push((idx, sha));
            }
        }
    }
    if missing.is_empty() {
        return Ok(out);
    }
    let mut fresh_hits: Vec<(String, String)> = Vec::new();
    for chunk in missing.chunks(BATCH_CHUNK) {
        let mut stdin = String::with_capacity(chunk.len() * 72);
        for &(_, sha) in chunk {
            stdin.push_str(sha);
            stdin.push_str("^{tree}\n");
        }
        #[cfg(test)]
        THREAD_CAT_FILE_SPAWNS.with(|c| c.set(c.get() + 1));
        let mut cmd = std::process::Command::new("git");
        cmd.args(crate::child::QUIET_GIT)
            .arg("--git-dir")
            .arg(common_dir)
            .args(["cat-file", "--batch-check=%(objectname)"])
            .env("GIT_TERMINAL_PROMPT", "0");
        for key in SELECTION_ENV {
            cmd.env_remove(key);
        }
        let done = crate::child::capped(&mut cmd, Some(stdin.as_bytes()), GIT_WAIT, BATCH_OUT_CAP)
            .map_err(|e| e.to_string())?;
        if done.code() != Some(0) || done.out.len() >= BATCH_OUT_CAP {
            let why = done.err_text().trim().to_owned();
            return Err(if why.is_empty() { "git cat-file failed".into() } else { why });
        }
        let text = done.out_text();
        let lines: Vec<&str> = text.lines().collect();
        if lines.len() != chunk.len() {
            return Err("git cat-file output length mismatch".into());
        }
        for (&(idx, sha), line) in chunk.iter().zip(lines) {
            let trimmed = line.trim();
            if is_sha(trimmed) {
                let tree = trimmed.to_owned();
                out[idx] = Some(tree.clone());
                fresh_hits.push((sha.to_owned(), tree));
            }
        }
    }
    if !fresh_hits.is_empty() {
        let mut cache = tree_oid_cache().lock().unwrap_or_else(|p| p.into_inner());
        for (sha, tree) in fresh_hits {
            let key = (repo_key.clone(), sha);
            if !cache.entries.contains_key(&key) && cache.entries.len() >= TREE_OID_CACHE_CAP {
                let mut by_age: Vec<(u64, (PathBuf, String))> = cache
                    .entries
                    .iter()
                    .map(|(k, (s, _))| (*s, k.clone()))
                    .collect();
                by_age.sort_unstable_by_key(|(s, _)| *s);
                let drop_n = by_age.len() / 2;
                for (_, old_key) in by_age.into_iter().take(drop_n) {
                    cache.entries.remove(&old_key);
                }
            }
            cache.seq = cache.seq.wrapping_add(1);
            let seq = cache.seq;
            cache.entries.insert(key, (seq, tree));
        }
    }
    Ok(out)
}

/// verdictstore._verdict_secret: the host's MAC key, or None when there is none a reader may trust.
pub fn secret(fab_home: &Path) -> Option<Vec<u8>> {
    use std::os::unix::fs::MetadataExt;
    let path = fab_home.join("_global").join("push-verdict.key");
    let (bytes, meta) = crate::fs::capture_no_follow(&path).ok()?;
    if !meta.file_type().is_file() || meta.mode() & 0o077 != 0 || meta.uid() != crate::peer::effective_uid() {
        return None;
    }
    let key: Vec<u8> = bytes.into_iter().take(KEY_MAX as usize).collect();
    (key.len() >= 32).then_some(key)
}

const KEY_GEN_BYTES: usize = 32;
const KEY_PRIVATE_MODE: u32 = 0o600;

/// Load the host's push-verdict MAC key at `<fab_home>/_global/push-verdict.key`, creating a fresh
/// 0600 32-byte key only when the file does not exist yet. Fails closed if an existing key path is
/// a symlink, non-regular, group/world-accessible, wrong owner, or shorter than 32 bytes.
pub fn ensure_secret(fab_home: &Path) -> Result<Vec<u8>, String> {
    let dir = fab_home.join("_global");
    let path = dir.join("push-verdict.key");
    match std::fs::symlink_metadata(&path) {
        Ok(_) => secret(fab_home).ok_or_else(|| {
            format!(
                "{}: existing push-verdict.key failed trust checks (regular file, 0600, own uid, >= {KEY_GEN_BYTES} bytes)",
                path.display()
            )
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir_all(&dir).map_err(|err| format!("mkdir {}: {err}", dir.display()))?;
            let key = crate::crypto::random_bytes::<KEY_GEN_BYTES>()
                .map_err(|err| format!("random push-verdict key: {err}"))?;
            crate::fs::replace_atomic(
                &path,
                &key,
                crate::fs::ReplaceOptions { mode: KEY_PRIVATE_MODE },
            )
            .map_err(|err| format!("write {}: {err}", path.display()))?;
            Ok(key.to_vec())
        }
        Err(e) => Err(format!("stat {}: {e}", path.display())),
    }
}

fn duplicate(v: &PyJson) -> Option<String> {
    match v {
        PyJson::Object(pairs) => pairs.iter().enumerate().find_map(|(i, (k, val))| {
            if pairs[..i].iter().any(|(seen, _)| seen == k) { Some(k.clone()) } else { duplicate(val) }
        }),
        PyJson::Array(items) => items.iter().find_map(duplicate),
        _ => None,
    }
}

/// verdictstore._verdict_mac: HMAC-SHA256 of the sha256 hex of the record (less its mac) in sorted compact UTF-8 JSON.
fn mac(key: &[u8], record: &PyJson) -> String {
    let PyJson::Object(pairs) = record else { return String::new() };
    let body = PyJson::Object(pairs.iter().filter(|(k, _)| k != "mac").cloned().collect());
    let digest = crate::crypto::sha256_hex(pyjson::dumps_canon(&body).as_bytes());
    crate::crypto::hmac_sha256_hex(key, digest.as_bytes())
}

/// Compute the v1 NOTARY receipt MAC over `record` (excluding any `"mac"` field).
pub fn sign_mac(key: &[u8], record: &PyJson) -> String {
    mac(key, record)
}

fn sha_field(record: &PyJson, field: &str) -> bool {
    record.get(field).and_then(PyJson::as_str).is_some_and(is_sha)
}

fn strings(v: Option<&PyJson>) -> bool {
    match v {
        None => true,
        Some(PyJson::Array(items)) => items.iter().all(|i| matches!(i, PyJson::Str(_))),
        Some(_) => false,
    }
}

enum PreTree {
    Done(Read),
    NeedTree { record: PyJson, raw: String },
}

/// Read, parse, and verify a receipt file's MAC and `head` before touching git for `sha^{tree}`.
fn verify_pre_tree(common_dir: &Path, sha: &str, key: Option<&[u8]>) -> PreTree {
    if !is_sha(sha) {
        return PreTree::Done(Read::is("usage", "SHA must be forty or sixty four hexadecimal characters"));
    }
    let path = common_dir.join(VERDICTS).join(format!("{sha}.json"));
    let raw = match crate::filecache::read_bounded(&path, MAX_BYTES) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return PreTree::Done(Read::is("absent", "no receipt")),
        Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
            return PreTree::Done(Read::is("altered", "record too large"));
        }
        // A present but non-regular path or a symlink is ALTERED; genuine I/O failures stay UNREADABLE.
        Err(e) if matches!(e.raw_os_error(), Some(libc::ELOOP) | Some(libc::EISDIR)) => {
            return PreTree::Done(Read::is("altered", "OSError"));
        }
        Err(e) if e.kind() == std::io::ErrorKind::InvalidInput => {
            return PreTree::Done(Read::is("altered", "not a regular file"));
        }
        Err(_) => return PreTree::Done(Read::is("unreadable", "OSError")),
    };
    let Ok(text) = std::str::from_utf8(&raw) else {
        return PreTree::Done(Read::is("altered", "receipt is not UTF-8"));
    };
    let Some(record) = pyjson::loads(text) else {
        return PreTree::Done(Read::is("altered", "receipt does not read as JSON"));
    };
    if let Some(field) = duplicate(&record) {
        return PreTree::Done(Read::is("altered", format!("duplicate field: {field}")));
    }
    let required = ["v", "remote", "ref", "base", "head", "base_tree", "tree", "verdict", "reds", "at", "mac"];
    let PyJson::Object(_) = &record else {
        return PreTree::Done(Read::is("altered", "receipt shape"));
    };
    if required.iter().any(|k| record.get(k).is_none()) || !matches!(record.get("v"), Some(PyJson::Int(n)) if n == "1") {
        return PreTree::Done(Read::is("altered", "receipt shape"));
    }
    let Some(stored) = record.get("mac").and_then(PyJson::as_str).map(str::to_owned) else {
        return PreTree::Done(Read::is("altered", "MAC"));
    };
    let Some(key) = key else {
        return PreTree::Done(Read {
            state: "unreadable",
            record: Some(record),
            reason: "the receipt's native key is unavailable".into(),
            raw: None,
        });
    };
    let want = mac(key, &record);
    if stored.len() != want.len() || stored.bytes().zip(want.bytes()).fold(0u8, |d, (a, b)| d | (a ^ b)) != 0 {
        return PreTree::Done(Read::is("altered", "MAC mismatch"));
    }
    if record.get("head").and_then(PyJson::as_str) != Some(sha) {
        return PreTree::Done(Read::is("altered", "record names another SHA"));
    }
    PreTree::NeedTree { record, raw: text.to_owned() }
}

/// Complete verification after checking the checkout's commit tree SHA.
fn finish_post_tree(record: PyJson, raw: String, checkout_tree: Option<&str>) -> Read {
    if checkout_tree.is_none() || record.get("tree").and_then(PyJson::as_str) != checkout_tree {
        return Read::is("altered", "tree did not match the checkout");
    }
    if !matches!(record.get("executor"), None | Some(PyJson::Null) | Some(PyJson::Str(_))) {
        return Read::is("altered", "executor shape");
    }
    for key in ["base", "base_tree"] {
        if !sha_field(&record, key) {
            return Read::is("altered", format!("{key} shape"));
        }
    }
    if !matches!(record.get("at"), Some(PyJson::Int(_) | PyJson::Float(_)))
        || !matches!(record.get("verdict"), Some(PyJson::Str(_)))
    {
        return Read::is("altered", "timestamp/verdict shape");
    }
    for field in ["modules", "ran", "reds"] {
        if !strings(record.get(field)) {
            return Read::is("altered", format!("{field} shape"));
        }
    }
    Read { state: "unaltered", record: Some(record), reason: String::new(), raw: Some(raw) }
}

pub fn read(repository: &Path, sha: &str, fab_home: &Path) -> Read {
    if !is_sha(sha) {
        return Read::is("usage", "SHA must be forty or sixty four hexadecimal characters");
    }
    let common_path = match crate::revlist_cache::gitdirs_no_spawn(repository) {
        Some((_, common)) if common.is_absolute() => common,
        _ => {
            let (rc, common) = git(repository, &["rev-parse", "--path-format=absolute", "--git-common-dir"]);
            if rc != 0 || !Path::new(&common).is_absolute() {
                return Read::is("unreadable", "OSError");
            }
            PathBuf::from(common)
        }
    };
    let key = secret(fab_home);
    let (record, raw) = match verify_pre_tree(&common_path, sha, key.as_deref()) {
        PreTree::Done(r) => return r,
        PreTree::NeedTree { record, raw } => (record, raw),
    };
    match batch_trees(&common_path, &[sha]) {
        Ok(mut trees) => {
            let tree = trees.pop().flatten();
            finish_post_tree(record, raw, tree.as_deref())
        }
        Err(why) => Read::is("unreadable", why),
    }
}

/// Verify many receipts in one resolved `common_dir` with one pre-loaded MAC key and at most one `git cat-file` spawn
/// per 256 MAC-verified receipts (zero spawns when all receipts are absent or fail before the tree check).
pub fn read_batch(common_dir: &Path, shas: &[&str], key: Option<&[u8]>) -> Vec<Read> {
    let mut results: Vec<Option<Read>> = (0..shas.len()).map(|_| None).collect();
    let mut pending: Vec<(usize, &str, PyJson, String)> = Vec::new();
    for (idx, sha) in shas.iter().enumerate() {
        match verify_pre_tree(common_dir, sha, key) {
            PreTree::Done(r) => results[idx] = Some(r),
            PreTree::NeedTree { record, raw } => pending.push((idx, *sha, record, raw)),
        }
    }
    if !pending.is_empty() {
        let pending_shas: Vec<&str> = pending.iter().map(|(_, sha, _, _)| *sha).collect();
        match batch_trees(common_dir, &pending_shas) {
            Ok(trees) => {
                for ((idx, _, record, raw), tree) in pending.into_iter().zip(trees) {
                    results[idx] = Some(finish_post_tree(record, raw, tree.as_deref()));
                }
            }
            Err(why) => {
                for (idx, _, _, _) in pending {
                    results[idx] = Some(Read::is("unreadable", why.clone()));
                }
            }
        }
    }
    results
        .into_iter()
        .map(|slot| slot.unwrap_or_else(|| Read::is("unreadable", "missing result")))
        .collect()
}

pub fn line(read: &Read) -> String {
    if read.state == "absent" {
        return "notary: no receipt".into();
    }
    let Some(record) = read.record.as_ref().filter(|_| read.state == "unaltered") else {
        return format!("notary: {} ({})", read.state, read.reason);
    };
    let names = |field: &str| match record.get(field) {
        None => UNKNOWN.to_owned(),
        Some(v) => {
            let items: Vec<String> = match v {
                PyJson::Array(items) => items.iter().filter_map(|i| i.as_str().map(str::to_owned)).collect(),
                _ => Vec::new(),
            };
            format!("{} [{}]", items.len(), items.join(", "))
        }
    };
    let actual = |field: &str| match record.get(field) {
        Some(PyJson::Int(n)) => n.clone(),
        Some(PyJson::Float(f)) => pyjson::float_repr(*f),
        Some(v) => pyjson::dumps_spaced_utf8(v),
        None => "None".into(),
    };
    let text = |field: &str| record.get(field).and_then(PyJson::as_str).unwrap_or("").to_owned();
    let executor = Some(text("executor")).filter(|e| !e.is_empty()).unwrap_or_else(|| UNKNOWN.to_owned());
    format!(
        "NOTARY executor={executor} when={} tree={} head={} selection={} executed={} result={} reds={}; {DISCLAIMER}",
        actual("at"),
        text("tree"),
        text("head"),
        names("modules"),
        names("ran"),
        actual("verdict"),
        actual("reds"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha_accepts_40_or_64_lowercase_hex_chars() {
        assert!(is_sha(&"a".repeat(40)) && is_sha(&"0".repeat(64)));
        for bad in ["", &"A".repeat(40), &"a".repeat(41), &"g".repeat(40)] {
            assert!(!is_sha(bad), "{bad}");
        }
    }

    #[test]
    fn read_batch_absent_needs_no_key_or_git_objects() {
        let dir = std::env::temp_dir().join(format!("g5notarybatch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sha = "a".repeat(40);
        let got = read_batch(&dir, &[sha.as_str(), "not-a-sha"], None);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].state, "absent");
        assert_eq!(got[1].state, "usage");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn batch_trees_caches_immutable_commit_tree_oids_and_registers_heap_census() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("fleet-notarycache-{}-{nanos}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let run = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false", "-C"])
                .arg(&dir)
                .args(args)
                .output()
                .expect("git");
            assert!(out.status.success(), "git {:?} failed", args);
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        run(&["init", "-q"]);
        std::fs::write(dir.join("a.txt"), "a\n").unwrap();
        run(&["add", "a.txt"]);
        run(&["commit", "-q", "-m", "c1"]);
        let c1 = run(&["rev-parse", "HEAD"]);
        let t1 = run(&["rev-parse", "HEAD^{tree}"]);
        std::fs::write(dir.join("b.txt"), "b\n").unwrap();
        run(&["add", "b.txt"]);
        run(&["commit", "-q", "-m", "c2"]);
        let c2 = run(&["rev-parse", "HEAD"]);
        let t2 = run(&["rev-parse", "HEAD^{tree}"]);
        let common = dir.join(".git");

        let s0 = THREAD_CAT_FILE_SPAWNS.with(std::cell::Cell::get);
        let first = batch_trees(&common, &[c1.as_str(), c2.as_str()]).unwrap();
        let s1 = THREAD_CAT_FILE_SPAWNS.with(std::cell::Cell::get);
        let second = batch_trees(&common, &[c1.as_str(), c2.as_str()]).unwrap();
        let s2 = THREAD_CAT_FILE_SPAWNS.with(std::cell::Cell::get);
        assert_eq!(first, vec![Some(t1.clone()), Some(t2.clone())]);
        assert_eq!(second, vec![Some(t1), Some(t2)]);
        assert_eq!(s1 - s0, 1, "cold batch must spawn exactly 1 git cat-file");
        assert_eq!(s2 - s1, 0, "warm batch must spawn 0 git cat-file");

        // Missing commit OID must NOT be cached negatively.
        let missing = "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef";
        let m0 = THREAD_CAT_FILE_SPAWNS.with(std::cell::Cell::get);
        assert_eq!(batch_trees(&common, &[missing]).unwrap(), vec![None]);
        assert_eq!(batch_trees(&common, &[missing]).unwrap(), vec![None]);
        let m1 = THREAD_CAT_FILE_SPAWNS.with(std::cell::Cell::get);
        assert_eq!(m1 - m0, 2, "missing commits must never be cached negatively");

        assert!(
            crate::heap::registered()
                .iter()
                .any(|r| r.owner == "infra.notary_receipt.tree_oid_cache"),
            "tree_oid_cache must be registered with heap census"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
