//! Shared push-verdict NOTARY receipt verifier (gen3 `fleetd/notary.py` over `land/pushhook/verdictstore.py`).
//!
//! Reads and verifies existing receipts at `<git common dir>/fleet-push-verdicts/<sha>.json`, MAC-keyed by
//! `<fab home>/_global/push-verdict.key` (0600, reader's own uid, >= 32 bytes). Shared by `fleet notary SHA`
//! (`fleetd-front/src/notary/receipt.rs`) and `/landed` (`fleetd-console/src/estate_readers.rs`).

use crate::pyjson::{self, PyJson};
use std::path::Path;
use std::time::Duration;

pub const DISCLAIMER: &str = "Notary receipt shows the record unaltered, its origin, and what that executor saw; not that the work is right.";
const UNKNOWN: &str = "UNKNOWN";
const VERDICTS: &str = "fleet-push-verdicts";
const MAX_BYTES: u64 = 524_288;
const KEY_MAX: u64 = 256;
const GIT_WAIT: Duration = Duration::from_secs(30);
const BATCH_CHUNK: usize = 256;
const BATCH_OUT_CAP: usize = 64 * 1024;
/// land/pushhook/git.py SELECTION_ENV: a read of a repository that is not the pushing one drops these.
const SELECTION_ENV: [&str; 7] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_PREFIX",
];

/// gen3 `SHA`: forty or sixty four lowercase hexadecimal characters.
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

/// Resolve `<sha>^{tree}` for each SHA in `shas` against `common_dir` in at most ceil(n/256) git spawns.
fn batch_trees(common_dir: &Path, shas: &[&str]) -> Result<Vec<Option<String>>, String> {
    let mut out = Vec::with_capacity(shas.len());
    for chunk in shas.chunks(BATCH_CHUNK) {
        let mut stdin = String::with_capacity(chunk.len() * 72);
        for sha in chunk {
            stdin.push_str(sha);
            stdin.push_str("^{tree}\n");
        }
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
        for line in lines {
            let trimmed = line.trim();
            out.push(is_sha(trimmed).then(|| trimmed.to_owned()));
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

/// Every object in `v` names each field once (gen3's `object_pairs_hook`).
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
    let raw = match crate::fs::read_no_follow(&path, MAX_BYTES, false) {
        Ok((bytes, false)) => bytes,
        Ok((_, true)) => return PreTree::Done(Read::is("altered", "record too large")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return PreTree::Done(Read::is("absent", "no receipt")),
        // A present but non-regular path or a symlink is ALTERED; genuine I/O failures stay UNREADABLE.
        Err(e) if matches!(e.raw_os_error(), Some(libc::ELOOP) | Some(libc::EISDIR)) => {
            return PreTree::Done(Read::is("altered", "OSError"));
        }
        Err(e) if e.kind() == std::io::ErrorKind::InvalidInput => {
            return PreTree::Done(Read::is("altered", "not a regular file"));
        }
        Err(_) => return PreTree::Done(Read::is("unreadable", "OSError")),
    };
    let Ok(text) = String::from_utf8(raw) else {
        return PreTree::Done(Read::is("altered", "receipt is not UTF-8"));
    };
    let Some(record) = pyjson::loads(&text) else {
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
    PreTree::NeedTree { record, raw: text }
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

/// gen3 `read(repository, sha)`.
pub fn read(repository: &Path, sha: &str, fab_home: &Path) -> Read {
    if !is_sha(sha) {
        return Read::is("usage", "SHA must be forty or sixty four hexadecimal characters");
    }
    let (rc, common) = git(repository, &["rev-parse", "--path-format=absolute", "--git-common-dir"]);
    if rc != 0 || !Path::new(&common).is_absolute() {
        return Read::is("unreadable", "OSError");
    }
    let key = secret(fab_home);
    let (record, raw) = match verify_pre_tree(Path::new(&common), sha, key.as_deref()) {
        PreTree::Done(r) => return r,
        PreTree::NeedTree { record, raw } => (record, raw),
    };
    let (rc, tree) = git(repository, &["rev-parse", "--verify", "-q", &format!("{sha}^{{tree}}")]);
    if rc < 0 {
        return Read::is("unreadable", tree);
    }
    finish_post_tree(record, raw, (rc == 0).then_some(tree.as_str()))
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

/// gen3 `line`: the receipt's one text line.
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
    fn sha_is_gen3s_pattern() {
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
}
