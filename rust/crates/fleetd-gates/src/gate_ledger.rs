//! Gate receipt ledger compaction, sibling gen1 archive, tree-keyed index, and FLCHAIN2 cut receipt
//! (gen3 dd33f1b4c333, c775ab7ef6ab, fbb5ec07712f, 08dfc5a889b8, fded6032b122).

use crate::gate::is_full_commit_sha;
use fleetd_infra::crypto::{hex_encode, sha256, sha256_hex};
use fleetd_infra::duty::CliAnswer;
use fleetd_infra::fs::{chain, open_no_follow, read_regular, replace_atomic, ReplaceOptions};
use fleetd_infra::time::UtcTimestamp;
use serde_json::{json, Map, Value};
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const LEDGER_NAME: &str = "gate-receipts.jsonl";
const ARCHIVE_SUFFIX: &str = ".gen1-archive.jsonl";
const INDEX_SUFFIX: &str = ".tree-index.json";
const CUT_SUFFIX: &str = ".gen1-archive.cut.json";
const INDEX_VERSION: i64 = 1;
const LOCK_WAIT_S: u64 = 30;
const COMPACT_USAGE: &str =
    "usage: fab gate compact [--json]\nMove legacy fragment/reference rows into the sibling archive sidecar and re-seal the hot ledger.";

pub(crate) fn ledger_path(fab_home: &Path) -> PathBuf {
    fab_home.join("_global").join(LEDGER_NAME)
}

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let s = path.to_string_lossy();
    let base = s.strip_suffix(".jsonl").unwrap_or(&s);
    PathBuf::from(format!("{base}{suffix}"))
}

fn archive_path(path: &Path) -> PathBuf {
    sidecar(path, ARCHIVE_SUFFIX)
}

fn index_path(path: &Path) -> PathBuf {
    sidecar(path, INDEX_SUFFIX)
}

fn cut_path(path: &Path) -> PathBuf {
    sidecar(path, CUT_SUFFIX)
}

fn is_gen1_event(event: Option<&str>) -> bool {
    matches!(event, Some("gate-receipt-fragment" | "gate-receipt-reference"))
}

fn stat_sig(path: &Path) -> Option<Vec<i64>> {
    let m = fs::symlink_metadata(path).ok().filter(|m| m.file_type().is_file())?;
    let mtime_ns = m.mtime().saturating_mul(1_000_000_000).saturating_add(m.mtime_nsec());
    Some(vec![m.dev() as i64, m.ino() as i64, m.len() as i64, mtime_ns])
}

fn prefix_marks(file: &File, offset: u64) -> (String, String) {
    if offset == 0 {
        return (String::new(), String::new());
    }
    let len = offset.min(128) as usize;
    let mut head = vec![0u8; len];
    let mut tail = vec![0u8; len];
    let _ = file.read_exact_at(&mut head, 0);
    let _ = file.read_exact_at(&mut tail, offset - len as u64);
    (hex_encode(&head), hex_encode(&tail))
}

fn base64_decode(input: &str) -> Result<Vec<u8>, String> {
    let val = |b: u8| -> Result<u8, String> {
        match b {
            b'A'..=b'Z' => Ok(b - b'A'),
            b'a'..=b'z' => Ok(b - b'a' + 26),
            b'0'..=b'9' => Ok(b - b'0' + 52),
            b'+' => Ok(62),
            b'/' => Ok(63),
            _ => Err("invalid base64 byte".into()),
        }
    };
    let clean: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if !clean.len().is_multiple_of(4) {
        return Err("base64 length not multiple of 4".into());
    }
    let mut out = Vec::with_capacity(clean.len() / 4 * 3);
    let chunks = clean.as_chunks::<4>().0;
    for (idx, chunk) in chunks.iter().enumerate() {
        let last = idx + 1 == chunks.len();
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        out.push((a << 2) | (b >> 4));
        if chunk[2] == b'=' {
            if !last || chunk[3] != b'=' {
                return Err("invalid base64 padding".into());
            }
        } else {
            let c = val(chunk[2])?;
            out.push((b << 4) | (c >> 2));
            if chunk[3] == b'=' {
                if !last {
                    return Err("invalid base64 padding".into());
                }
            } else {
                let d = val(chunk[3])?;
                out.push((c << 6) | d);
            }
        }
    }
    Ok(out)
}

fn restore_reference(reference: &Map<String, Value>, frags: &HashMap<String, Value>) -> Result<Value, String> {
    let want_bytes = reference
        .get("bytes")
        .and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok())
        .ok_or("missing bytes")?;
    let want_sha = reference.get("sha256").and_then(Value::as_str).ok_or("missing sha256")?;
    let ids = reference.get("fragments").and_then(Value::as_array).ok_or("missing fragments")?;
    let mut raw = Vec::new();
    for fid_val in ids {
        let fid = fid_val.as_str().ok_or("fragment id not str")?;
        let frag = frags.get(fid).ok_or("missing fragment")?;
        let data = frag.get("data").and_then(Value::as_str).ok_or("fragment missing data")?;
        let decoded = base64_decode(data)?;
        if raw.len().saturating_add(decoded.len()) > want_bytes {
            return Err("restored fragment exceeds declared bytes".into());
        }
        raw.extend_from_slice(&decoded);
    }
    if raw.len() != want_bytes || sha256_hex(&raw) != want_sha {
        return Err("restored fragment digest mismatch".into());
    }
    serde_json::from_slice::<Value>(&raw).map_err(|e| format!("restored JSON invalid: {e}"))
}

/// Read logical `gate` rows from `path` (plain rows and reassembled gen1 fragment references), newest first.
fn receipt_rows(path: &Path, strict: bool) -> Result<Vec<Value>, String> {
    let raw = match read_regular(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let mut lines: Vec<&[u8]> = raw.split(|b| *b == b'\n').collect();
    if raw.ends_with(b"\n") {
        lines.pop();
    } else if !raw.is_empty() && !lines.is_empty() {
        lines.pop(); // unfinished tail is not an event
    }
    lines.reverse();

    struct Slot {
        reference: Option<Map<String, Value>>,
        missing: BTreeSet<String>,
        fragments: HashMap<String, Value>,
        row: Option<Value>,
        error: Option<String>,
        ready: bool,
    }
    let mut ordered: VecDeque<Slot> = VecDeque::new();
    let mut out = Vec::new();
    let drain = |ordered: &mut VecDeque<Slot>, out: &mut Vec<Value>| -> Result<(), String> {
        while ordered.front().is_some_and(|s| s.ready) {
            let slot = ordered.pop_front().unwrap();
            if strict {
                if let Some(err) = slot.error {
                    return Err(err);
                }
            }
            if let Some(r) = slot.row {
                if r.get("event").and_then(Value::as_str) == Some("gate") {
                    out.push(r);
                }
            }
        }
        Ok(())
    };

    for line in lines {
        if line.iter().all(|b| b.is_ascii_whitespace()) {
            continue;
        }
        let row = match serde_json::from_slice::<Value>(line) {
            Ok(Value::Object(m)) => m,
            _ => {
                ordered.push_back(Slot {
                    reference: None,
                    missing: BTreeSet::new(),
                    fragments: HashMap::new(),
                    row: None,
                    error: Some("ledger contains an unreadable complete event".into()),
                    ready: true,
                });
                drain(&mut ordered, &mut out)?;
                continue;
            }
        };
        match row.get("event").and_then(Value::as_str) {
            Some("gate") => {
                ordered.push_back(Slot {
                    reference: None,
                    missing: BTreeSet::new(),
                    fragments: HashMap::new(),
                    row: Some(Value::Object(row)),
                    error: None,
                    ready: true,
                });
            }
            Some("gate-receipt-reference") => {
                let ids: Option<BTreeSet<String>> = row
                    .get("fragments")
                    .and_then(Value::as_array)
                    .filter(|a| !a.is_empty())
                    .and_then(|a| a.iter().map(|v| v.as_str().map(str::to_owned)).collect());
                match ids {
                    Some(missing) => ordered.push_back(Slot {
                        reference: Some(row),
                        missing,
                        fragments: HashMap::new(),
                        row: None,
                        error: None,
                        ready: false,
                    }),
                    None => ordered.push_back(Slot {
                        reference: None,
                        missing: BTreeSet::new(),
                        fragments: HashMap::new(),
                        row: None,
                        error: Some("receipt has unreadable fragments".into()),
                        ready: true,
                    }),
                }
            }
            Some("gate-receipt-fragment") => {
                if let Some(fid) = row.get("id").and_then(Value::as_str) {
                    let fval = Value::Object(row.clone());
                    for slot in ordered.iter_mut().filter(|s| !s.ready && s.missing.contains(fid)) {
                        slot.fragments.insert(fid.to_owned(), fval.clone());
                        slot.missing.remove(fid);
                        if slot.missing.is_empty() {
                            if let Some(ref_map) = slot.reference.as_ref() {
                                match restore_reference(ref_map, &slot.fragments) {
                                    Ok(restored) => slot.row = Some(restored),
                                    Err(e) => slot.error = Some(e),
                                }
                            }
                            slot.fragments.clear();
                            slot.ready = true;
                        }
                    }
                }
            }
            _ => {}
        }
        drain(&mut ordered, &mut out)?;
    }
    for slot in ordered {
        if !slot.ready && strict {
            return Err("receipt has incomplete fragments".into());
        }
        if strict {
            if let Some(err) = slot.error {
                return Err(err);
            }
        }
        if let Some(r) = slot.row {
            if r.get("event").and_then(Value::as_str) == Some("gate") {
                out.push(r);
            }
        }
    }
    Ok(out)
}

fn empty_index() -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("version".into(), json!(INDEX_VERSION));
    m.insert("ledger".into(), Value::Null);
    m.insert("ledger_offset".into(), json!(0));
    m.insert("ledger_head".into(), json!(""));
    m.insert("ledger_tail".into(), json!(""));
    m.insert("ledger_error_offset".into(), json!(-1));
    m.insert("ledger_has_fragments".into(), json!(false));
    m.insert("trees".into(), json!({}));
    m.insert("ledger_fragment_trees".into(), json!({}));
    m.insert("archive".into(), Value::Null);
    m.insert("archive_trees".into(), json!({}));
    m
}

fn read_index(idx: &Path) -> Map<String, Value> {
    // fail-open-allow: a missing or stale tree index cache is rebuilt cleanly from the ledger
    let Ok(raw) = read_regular(idx) else { return empty_index() };
    let Ok(Value::Object(m)) = serde_json::from_slice::<Value>(&raw) else { return empty_index() };
    if m.get("version").and_then(Value::as_i64) != Some(INDEX_VERSION)
        || !m.get("trees").is_some_and(Value::is_object)
        || !m.get("archive_trees").is_some_and(Value::is_object)
    {
        return empty_index();
    }
    let mut base = empty_index();
    base.extend(m);
    base
}

fn scan_ledger_delta(path: &Path, state: &mut Map<String, Value>) -> Result<bool, String> {
    let file = match open_no_follow(path, OpenOptions::new().read(true), true) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if state.get("ledger").is_none_or(Value::is_null) {
                return Ok(false);
            }
            let arch = state.get("archive").cloned();
            let arch_trees = state.get("archive_trees").cloned();
            *state = empty_index();
            if let Some(a) = arch {
                state.insert("archive".into(), a);
            }
            if let Some(t) = arch_trees {
                state.insert("archive_trees".into(), t);
            }
            return Ok(true);
        }
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let meta = file.metadata().map_err(|e| format!("stat {}: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("{}: not a regular file", path.display()));
    }
    let sig = vec![
        meta.dev() as i64,
        meta.ino() as i64,
        meta.len() as i64,
        meta.mtime().saturating_mul(1_000_000_000).saturating_add(meta.mtime_nsec()),
    ];
    let prev: Option<Vec<i64>> = state
        .get("ledger")
        .and_then(Value::as_array)
        .and_then(|a| a.iter().map(Value::as_i64).collect());
    let offset = state.get("ledger_offset").and_then(Value::as_u64).unwrap_or(0);
    let same_file = prev.as_ref().is_some_and(|p| p.len() == 4 && p[0] == sig[0] && p[1] == sig[1]);
    if same_file && prev.as_ref() == Some(&sig) && meta.len() == offset {
        return Ok(false);
    }
    let can_resume = same_file && meta.len() >= offset && {
        let (h, t) = prefix_marks(&file, offset);
        state.get("ledger_head").and_then(Value::as_str) == Some(h.as_str())
            && state.get("ledger_tail").and_then(Value::as_str) == Some(t.as_str())
    };
    let mut reader = BufReader::new(&file);
    if can_resume {
        reader.seek(SeekFrom::Start(offset)).map_err(|e| format!("seek: {e}"))?;
    } else {
        state.insert("ledger_offset".into(), json!(0));
        state.insert("ledger_head".into(), json!(""));
        state.insert("ledger_tail".into(), json!(""));
        state.insert("ledger_error_offset".into(), json!(-1));
        state.insert("ledger_has_fragments".into(), json!(false));
        state.insert("trees".into(), json!({}));
        state.insert("ledger_fragment_trees".into(), json!({}));
    }
    let mut saw_frag = false;
    let mut line = Vec::new();
    let mut cur_offset = if can_resume { offset } else { 0 };
    loop {
        line.clear();
        let pos = cur_offset;
        let n = reader.read_until(b'\n', &mut line).map_err(|e| format!("read: {e}"))?;
        if n == 0 || !line.ends_with(b"\n") {
            break;
        }
        cur_offset += n as u64;
        if line.iter().all(|b| b.is_ascii_whitespace()) {
            continue;
        }
        match serde_json::from_slice::<Value>(&line) {
            Ok(Value::Object(row)) => match row.get("event").and_then(Value::as_str) {
                Some("gate") => {
                    if let Some(tree) = row.get("tree").and_then(Value::as_str).filter(|t| is_full_commit_sha(t)) {
                        if let Some(trees) = state.get_mut("trees").and_then(Value::as_object_mut) {
                            let arr = trees.entry(tree.to_owned()).or_insert_with(|| json!([]));
                            if let Some(v) = arr.as_array_mut() {
                                v.push(json!(pos));
                            }
                        }
                    }
                }
                ev if is_gen1_event(ev) => {
                    state.insert("ledger_has_fragments".into(), json!(true));
                    saw_frag = true;
                }
                _ => {}
            },
            _ => {
                state.insert("ledger_error_offset".into(), json!(pos as i64));
            }
        }
    }
    let (h, t) = prefix_marks(&file, cur_offset);
    state.insert("ledger_offset".into(), json!(cur_offset));
    state.insert("ledger_head".into(), json!(h));
    state.insert("ledger_tail".into(), json!(t));
    state.insert("ledger".into(), json!(sig));

    if saw_frag || (state.get("ledger_has_fragments").and_then(Value::as_bool) == Some(true)
        && state.get("ledger_fragment_trees").and_then(Value::as_object).is_none_or(Map::is_empty))
    {
        let mut frag_trees = Map::new();
        for r in receipt_rows(path, false)? {
            if let Some(tree) = r.get("tree").and_then(Value::as_str).filter(|t| is_full_commit_sha(t)) {
                frag_trees.insert(tree.to_owned(), json!(true));
            }
        }
        state.insert("ledger_fragment_trees".into(), Value::Object(frag_trees));
    }
    Ok(true)
}

fn scan_archive_if_changed(arch: &Path, state: &mut Map<String, Value>) -> Result<bool, String> {
    let sig = stat_sig(arch);
    let Some(sig) = sig else {
        if state.get("archive").is_none_or(Value::is_null) {
            return Ok(false);
        }
        state.insert("archive".into(), Value::Null);
        state.insert("archive_trees".into(), json!({}));
        return Ok(true);
    };
    let prev: Option<Vec<i64>> = state
        .get("archive")
        .and_then(Value::as_array)
        .and_then(|a| a.iter().map(Value::as_i64).collect());
    if prev.as_ref() == Some(&sig) {
        return Ok(false);
    }
    let mut arch_trees = Map::new();
    for r in receipt_rows(arch, false)? {
        if let Some(tree) = r.get("tree").and_then(Value::as_str).filter(|t| is_full_commit_sha(t)) {
            arch_trees.insert(tree.to_owned(), json!(true));
        }
    }
    state.insert("archive".into(), json!(sig));
    state.insert("archive_trees".into(), Value::Object(arch_trees));
    Ok(true)
}

fn load_tree_index(path: &Path) -> Result<Map<String, Value>, String> {
    let idx = index_path(path);
    let mut state = read_index(&idx);
    let d1 = scan_ledger_delta(path, &mut state)?;
    let d2 = scan_archive_if_changed(&archive_path(path), &mut state)?;
    if (d1 || d2) && (!state.get("ledger").is_none_or(Value::is_null) || !state.get("archive").is_none_or(Value::is_null)) {
        let bytes = fleetd_infra::pyjson::dumps_value(&Value::Object(state.clone()), None, true);
        let _ = replace_atomic(&idx, bytes.as_bytes(), ReplaceOptions { mode: 0o600 });
    }
    Ok(state)
}

/// Logical gate rows for `tree` (newest first). Never opens the archive on a hot hit or total miss.
pub(crate) fn rows_for_tree(path: &Path, tree: &str, strict: bool) -> Result<Vec<Value>, String> {
    if !is_full_commit_sha(tree) {
        return Err("tree must be a full 40-hex tree sha".into());
    }
    let state = load_tree_index(path)?;
    if state.get("ledger").is_none_or(Value::is_null) && state.get("archive").is_none_or(Value::is_null) {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    if !state.get("ledger").is_none_or(Value::is_null) {
        if state.get("ledger_has_fragments").and_then(Value::as_bool) == Some(true) {
            for r in receipt_rows(path, strict)? {
                if r.get("tree").and_then(Value::as_str) == Some(tree) {
                    out.push(r);
                }
            }
        } else {
            let err_off = state.get("ledger_error_offset").and_then(Value::as_i64).unwrap_or(-1);
            let offsets: Vec<u64> = state
                .get("trees")
                .and_then(|t| t.get(tree))
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_u64).collect())
                .unwrap_or_default();
            if !offsets.is_empty() {
                let file = open_no_follow(path, OpenOptions::new().read(true), true)
                    .map_err(|e| format!("{}: {e}", path.display()))?;
                if !file.metadata().map_err(|e| format!("stat {}: {e}", path.display()))?.is_file() {
                    return Err(format!("{}: not a regular file", path.display()));
                }
                let mut reader = BufReader::new(file);
                for off in offsets.into_iter().rev() {
                    if strict && err_off > off as i64 {
                        return Err("ledger unreadable: malformed event after receipt".into());
                    }
                    reader.seek(SeekFrom::Start(off)).map_err(|e| format!("seek: {e}"))?;
                    let mut buf = Vec::new();
                    reader.read_until(b'\n', &mut buf).map_err(|e| format!("read: {e}"))?;
                    if let Ok(Value::Object(row)) = serde_json::from_slice::<Value>(&buf) {
                        if row.get("event").and_then(Value::as_str) == Some("gate")
                            && row.get("tree").and_then(Value::as_str) == Some(tree)
                        {
                            out.push(Value::Object(row));
                        }
                    }
                }
            }
            if strict && err_off >= 0 {
                return Err("ledger unreadable: malformed complete event".into());
            }
        }
    }
    if state.get("archive_trees").and_then(|m| m.get(tree)).is_some() {
        // Compaction moved the gen1 rows out of the hot ledger and kept no order between them and the rows it left: a tree
        // with rows on both sides has no newest row a strict reader can name, so it refuses rather than guess one.
        if strict && !out.is_empty() {
            return Err(format!(
                "receipt order for tree {tree} is UNKNOWN: it has rows both in the hot ledger and in its archive, and compaction kept no append order across them"
            ));
        }
        for r in receipt_rows(&archive_path(path), strict)? {
            if r.get("tree").and_then(Value::as_str) == Some(tree) {
                out.push(r);
            }
        }
    }
    Ok(out)
}

fn seal_fresh_chain(path: &Path) -> Result<(Vec<i64>, String), String> {
    let file = open_no_follow(path, OpenOptions::new().read(true), true)
        .map_err(|e| format!("open {}: {e}", path.display()))?;
    let meta = file.metadata().map_err(|e| format!("stat: {e}"))?;
    if !meta.is_file() {
        return Err(format!("{}: not a regular file", path.display()));
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    (&file).read_to_end(&mut bytes).map_err(|e| format!("read: {e}"))?;
    let seed = chain::seed();
    let seal = sha256(&[&seed, &bytes]);
    let mut payload = Vec::with_capacity(chain::MAGIC.len() + chain::RECORD);
    payload.extend_from_slice(chain::MAGIC);
    for w in [meta.dev(), meta.ino(), 0u64, meta.len()] {
        payload.extend_from_slice(&w.to_le_bytes());
    }
    payload.extend_from_slice(&seed);
    payload.extend_from_slice(&seal);
    let cpath = chain::chain_path(path);
    replace_atomic(&cpath, &payload, ReplaceOptions { mode: 0o600 }).map_err(|e| format!("write chain: {e}"))?;
    let f2 = open_no_follow(path, OpenOptions::new().read(true), true).map_err(|e| format!("reopen: {e}"))?;
    chain::verify(&f2, path, &cpath)?;
    Ok((vec![meta.dev() as i64, meta.ino() as i64, meta.len() as i64], hex_encode(&seal)))
}

fn write_cut_receipt(cut_file: &Path, entry: Value) -> Result<(), String> {
    let mut doc = match read_regular(cut_file) {
        Ok(raw) => match serde_json::from_slice::<Value>(&raw) {
            Ok(Value::Object(m))
                if m.get("version").and_then(Value::as_i64) == Some(1) && m.get("cuts").is_some_and(Value::is_array) =>
            {
                m
            }
            _ => {
                let mut d = Map::new();
                d.insert("version".into(), json!(1));
                d.insert("cuts".into(), json!([]));
                d
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let mut d = Map::new();
            d.insert("version".into(), json!(1));
            d.insert("cuts".into(), json!([]));
            d
        }
        Err(e) => return Err(format!("read {}: {e}", cut_file.display())),
    };
    if let Some(cuts) = doc.get_mut("cuts").and_then(Value::as_array_mut) {
        cuts.push(entry);
    }
    let bytes = fleetd_infra::pyjson::dumps_value(&Value::Object(doc), None, true);
    replace_atomic(cut_file, bytes.as_bytes(), ReplaceOptions { mode: 0o600 })
        .map_err(|e| format!("write {}: {e}", cut_file.display()))
}

fn archive_gen1_rows(path: &Path) -> Result<Value, String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
    }
    let _lock = chain::lock(path, Instant::now() + Duration::from_secs(LOCK_WAIT_S), Duration::from_millis(10))
        .map_err(|e| format!("lock {}: {e}", path.display()))?;
    let arch = archive_path(path);
    let cut_file = cut_path(path);
    let raw = match read_regular(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let _ = load_tree_index(path)?;
            let arch_bytes = fs::metadata(&arch).map(|m| m.len()).unwrap_or(0);
            return Ok(json!({
                "moved": 0, "kept": 0, "hot_bytes": 0, "archive_bytes": arch_bytes,
                "old_chain_head": Value::Null, "new_chain_head": Value::Null,
                "cut_path": cut_file.to_string_lossy(),
            }));
        }
        Err(e) => return Err(format!("read {}: {e}", path.display())),
    };
    if !raw.is_empty() && !raw.ends_with(b"\n") {
        return Err("the ledger has an unterminated tail; nothing was compacted".into());
    }
    let old_meta = fs::metadata(path).map_err(|e| format!("stat {}: {e}", path.display()))?;
    let old_ident = vec![old_meta.dev() as i64, old_meta.ino() as i64, old_meta.len() as i64];
    let cpath = chain::chain_path(path);
    let old_chain_head = if fs::symlink_metadata(&cpath).is_ok() {
        let f = open_no_follow(path, OpenOptions::new().read(true), true).map_err(|e| format!("open: {e}"))?;
        let seal = chain::verify(&f, path, &cpath)?;
        Some(hex_encode(&seal.mark))
    } else {
        None
    };

    let mut hot_out = Vec::new();
    let mut arch_new = Vec::new();
    let (mut moved, mut kept) = (0u64, 0u64);
    for raw_line in raw.split_inclusive(|b| *b == b'\n') {
        let is_gen1 = serde_json::from_slice::<Value>(raw_line)
            .ok()
            .and_then(|v| v.get("event").and_then(Value::as_str).map(str::to_owned))
            .is_some_and(|ev| is_gen1_event(Some(&ev)));
        if is_gen1 {
            arch_new.extend_from_slice(raw_line);
            moved += 1;
        } else {
            hot_out.extend_from_slice(raw_line);
            kept += 1;
        }
    }

    let mut new_chain_head = None;
    if moved > 0 {
        let mut arch_bytes = match read_regular(&arch) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(format!("read {}: {e}", arch.display())),
        };
        arch_bytes.extend_from_slice(&arch_new);
        let arch_sha = sha256_hex(&arch_bytes);
        replace_atomic(&arch, &arch_bytes, ReplaceOptions { mode: 0o600 }).map_err(|e| format!("write archive: {e}"))?;
        let mut old_chain_saved = None;
        if old_chain_head.is_some() {
            let saved_bytes = read_regular(&cpath).map_err(|e| format!("read chain: {e}"))?;
            let saved_path = chain::chain_path(&arch);
            replace_atomic(&saved_path, &saved_bytes, ReplaceOptions { mode: 0o600 })
                .map_err(|e| format!("save old chain: {e}"))?;
            old_chain_saved = Some(saved_path.to_string_lossy().into_owned());
        }
        replace_atomic(path, &hot_out, ReplaceOptions { mode: 0o600 }).map_err(|e| format!("write hot ledger: {e}"))?;
        let (new_ident, new_head) = seal_fresh_chain(path)?;
        new_chain_head = Some(new_head.clone());
        let at = UtcTimestamp::now().map(|t| t.format_utc_seconds()).unwrap_or_else(|| "1970-01-01T00:00:00Z".into());
        write_cut_receipt(
            &cut_file,
            json!({
                "at": at,
                "old_identity": old_ident,
                "old_chain_head": old_chain_head,
                "old_chain_saved": old_chain_saved,
                "new_identity": new_ident,
                "new_chain_head": new_head,
                "moved": moved,
                "kept": kept,
                "archive_path": arch.to_string_lossy(),
                "archive_sha256": arch_sha,
            }),
        )?;
    }

    let _ = load_tree_index(path)?;
    let hot_bytes = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    let archive_bytes = fs::metadata(&arch).map(|m| m.len()).unwrap_or(0);
    Ok(json!({
        "moved": moved,
        "kept": kept,
        "hot_bytes": hot_bytes,
        "archive_bytes": archive_bytes,
        "old_chain_head": old_chain_head,
        "new_chain_head": new_chain_head,
        "cut_path": cut_file.to_string_lossy(),
    }))
}

/// gen3 fabd/gateread.py `tree_named`: `Some(false)` when no receipt in the ledger or gen1 archive names `tree`,
/// `Some(true)` when one does, `None` on a read failure. Backed by the same sibling tree-keyed index, so the lander's
/// declared-gate pre-check answers in O(1) without parsing the ledger.
pub(crate) fn tree_named(fab_home: &Path, tree: &str) -> Option<bool> {
    if !is_full_commit_sha(tree) {
        return None;
    }
    let state = load_tree_index(&ledger_path(fab_home)).ok()?;
    if state.get("ledger").is_none_or(Value::is_null) && state.get("archive").is_none_or(Value::is_null) {
        return Some(false);
    }
    let named = |key: &str| {
        state
            .get(key)
            .and_then(Value::as_object)
            .is_some_and(|m| m.contains_key(tree))
    };
    if named("trees") || named("archive_trees") || named("ledger_fragment_trees") {
        return Some(true);
    }
    if state.get("ledger_error_offset").and_then(Value::as_i64).unwrap_or(-1) >= 0 {
        return None;
    }
    Some(false)
}

fn qualifying(rows: &[Value], tree: &str, head: Option<&str>) -> Option<Value> {
    rows.iter()
        .find(|r| {
            r.get("status").and_then(Value::as_str) == Some("OK")
                && r.get("rc").and_then(Value::as_i64) == Some(0)
                && r.get("dirty").and_then(Value::as_bool) == Some(false)
                && r.get("dirty_after").and_then(Value::as_bool) == Some(false)
                && r.get("tree").and_then(Value::as_str) == Some(tree)
                && r.get("tree_after").and_then(Value::as_str) == Some(tree)
                && head.is_none_or(|h| r.get("head").and_then(Value::as_str) == Some(h))
        })
        .cloned()
}

/// Dispatch `fab gate <subverb> ...` (called by `LandDuty::call` for verb `"gate"`).
pub(crate) fn answer_gate(fab_home: &Path, args: &[String]) -> CliAnswer {
    let Some(sub) = args.first().map(String::as_str) else {
        return CliAnswer { lines: Vec::new(), notes: vec![COMPACT_USAGE.into()], rc: 2 };
    };
    let rest = &args[1..];
    match sub {
        "compact" => cmd_compact(fab_home, rest),
        "find" => cmd_lookup(fab_home, rest, false),
        "qualify" => cmd_lookup(fab_home, rest, true),
        "-h" | "--help" | "help" => CliAnswer::out(0, vec![COMPACT_USAGE.into()]),
        other => CliAnswer {
            lines: Vec::new(),
            notes: vec![format!("fab gate: unknown subcommand {other:?}\n{COMPACT_USAGE}")],
            rc: 2,
        },
    }
}

fn cmd_compact(fab_home: &Path, rest: &[String]) -> CliAnswer {
    if rest.iter().any(|a| a == "--help" || a == "-h") {
        return CliAnswer::out(0, vec![COMPACT_USAGE.into()]);
    }
    if let Some(bad) = rest.iter().find(|a| a.as_str() != "--json") {
        return CliAnswer {
            lines: Vec::new(),
            notes: vec![format!("fab gate compact: unknown argument {bad:?} (usage: fab gate compact [--json])")],
            rc: 2,
        };
    }
    let as_json = rest.iter().any(|a| a == "--json");
    match archive_gen1_rows(&ledger_path(fab_home)) {
        Ok(summary) => {
            let line = if as_json {
                fleetd_infra::pyjson::dumps_value(&summary, None, true)
            } else {
                format!(
                    "compacted ledger: moved={} archived rows, kept={} hot rows, hot={} B, archive={} B",
                    summary["moved"].as_u64().unwrap_or(0),
                    summary["kept"].as_u64().unwrap_or(0),
                    summary["hot_bytes"].as_u64().unwrap_or(0),
                    summary["archive_bytes"].as_u64().unwrap_or(0),
                )
            };
            CliAnswer::out(0, vec![line])
        }
        Err(why) => CliAnswer { lines: Vec::new(), notes: vec![format!("fab gate compact: {why}")], rc: 1 },
    }
}

fn cmd_lookup(fab_home: &Path, rest: &[String], require_qualifying: bool) -> CliAnswer {
    let (mut tree, mut head, mut as_json) = (None::<String>, None::<String>, false);
    let mut i = 0;
    while i < rest.len() {
        match (rest[i].as_str(), rest.get(i + 1)) {
            ("--tree", Some(v)) => {
                tree = Some(v.clone());
                i += 2;
            }
            ("--head", Some(v)) => {
                head = Some(v.clone());
                i += 2;
            }
            ("--json", _) => {
                as_json = true;
                i += 1;
            }
            (other, _) => {
                return CliAnswer { lines: Vec::new(), notes: vec![format!("fab gate: unknown argument {other:?}")], rc: 2 };
            }
        }
    }
    let Some(tree) = tree else {
        return CliAnswer { lines: Vec::new(), notes: vec!["fab gate: --tree SHA required".into()], rc: 2 };
    };
    let rows = match rows_for_tree(&ledger_path(fab_home), &tree, require_qualifying) {
        Ok(r) => r,
        Err(why) => return CliAnswer { lines: Vec::new(), notes: vec![format!("fab gate: {why}")], rc: 1 },
    };
    let hit = if require_qualifying {
        qualifying(&rows, &tree, head.as_deref())
    } else {
        rows.into_iter().next()
    };
    match hit {
        Some(row) => {
            let line = if as_json {
                fleetd_infra::pyjson::dumps_value(&row, None, true)
            } else {
                format!("receipt {} ({})", row["id"].as_str().unwrap_or("?"), row["status"].as_str().unwrap_or("?"))
            };
            CliAnswer::out(0, vec![line])
        }
        None => CliAnswer { lines: Vec::new(), notes: vec![format!("no receipt for tree {tree}")], rc: 1 },
    }
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn restore_reference_rejects_huge_declared_bytes_without_panicking() {
        let mut ref_map = Map::new();
        ref_map.insert("bytes".into(), json!(u64::MAX));
        ref_map.insert("sha256".into(), json!("0".repeat(64)));
        ref_map.insert("fragments".into(), json!(["f1"]));
        let mut frags = HashMap::new();
        frags.insert("f1".to_owned(), json!({"id": "f1", "data": "e30="}));
        let res = restore_reference(&ref_map, &frags);
        assert!(res.is_err(), "expected digest/size error, got {res:?}");
    }

    #[test]
    fn scan_ledger_delta_refuses_fifo_fail_closed() {
        let dir = std::env::temp_dir().join(format!(
            "fleetd-gates-ledger-fifo-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create dir");
        let fifo = dir.join("gate-receipts.jsonl");
        let status = Command::new("mkfifo").arg(&fifo).status().expect("spawn mkfifo");
        assert!(status.success(), "mkfifo failed");
        let mut state = empty_index();
        let res = scan_ledger_delta(&fifo, &mut state);
        let _ = fs::remove_dir_all(&dir);
        assert!(res.is_err(), "scan_ledger_delta accepted FIFO as empty regular ledger: {res:?}");
    }

    #[test]
    fn base64_decode_rejects_malformed_and_midstream_padding() {
        assert_eq!(base64_decode("e30=").expect("valid base64"), b"{}");
        assert!(base64_decode("AA=A").is_err(), "accepted malformed padding AA=A");
        assert!(base64_decode("AA==AAAA").is_err(), "accepted midstream padding AA==AAAA");
    }
}
