
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read as _, Seek as _, SeekFrom};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use fleetd_bones::work_passes::checks::saiddone_due_text;
use fleetd_chat::store::{dm_room, ChatStore};
use fleetd_infra::fs::{fadvise_dontneed, open_no_follow, COLD_FADVISE_BYTES};
use fleetd_infra::heap::Reading;
use fleetd_infra::json::{decode, py_float};
use fleetd_infra::lines::Lines;
use serde_json::Value;

/// `saiddone.remind_fresh_s`'s shipped default: how old a due row may be and still be delivered.
const FRESH_S_DEFAULT: f64 = 21_600.0;
/// `saiddone.window_days`' shipped default.
const WINDOW_DAYS_DEFAULT: i64 = 7;
/// `saiddone.sentence_chars`' shipped default: the clip on the quoted promise.
const WIDTH_DEFAULT: u64 = 220;
/// The machine sender the row is written from: duty 6's own subsystem sender (fleetd-chat `SUBSYSTEMS`, STATUS class).
const SENDER: &str = "seat-events";
/// Bounded LRU capacity for per-ledger incremental fold state (`hooks.saiddone.due_fold`).
const CACHE_CAP: usize = 16;
/// Trailing bytes verified at `parsed_end` to prove append-only continuity across racy/growing reads.
const PROBE_BYTES: usize = 64;
/// Git racy-clean settle window (2 s).
const RACY_S: f64 = 2.0;

type FileStamp = (u64, u64, u64, i128, i128, u32);

fn file_stamp(meta: &fs::Metadata) -> FileStamp {
    let mtime_ns = i128::from(meta.mtime()) * 1_000_000_000 + i128::from(meta.mtime_nsec());
    let ctime_ns = i128::from(meta.ctime()) * 1_000_000_000 + i128::from(meta.ctime_nsec());
    (meta.dev(), meta.ino(), meta.len(), mtime_ns, ctime_ns, meta.mode())
}

fn is_settled(stamp: FileStamp, now_wall: f64) -> bool {
    let mtime_s = stamp.3 as f64 * 1e-9;
    let ctime_s = stamp.4 as f64 * 1e-9;
    now_wall - mtime_s.max(ctime_s) >= RACY_S
}

fn wall_now_s() -> f64 {
    fleetd_infra::time::unix_now_ns().map_or(0.0, |ns| ns as f64 * 1e-9)
}

#[derive(Clone)]
struct DueRow {
    at: f64,
    id: String,
    row: Value,
}

#[derive(Clone)]
struct StartedRow {
    at: f64,
    seat: String,
    id: String,
}

#[derive(Clone)]
struct DueFoldEntry {
    stamp: FileStamp,
    file_len: u64,
    parsed_end: u64,
    tail_probe: Vec<u8>,
    due_rows: Vec<DueRow>,
    started_rows: Vec<StartedRow>,
    approx_bytes: usize,
}

static DUE_FOLD_CACHE: OnceLock<Mutex<Vec<(PathBuf, DueFoldEntry)>>> = OnceLock::new();

fn due_fold_cache() -> &'static Mutex<Vec<(PathBuf, DueFoldEntry)>> {
    DUE_FOLD_CACHE.get_or_init(Default::default)
}

fn approx_entry_bytes(path: &Path, due_rows: &[DueRow], started_rows: &[StartedRow]) -> usize {
    let due_bytes: usize = due_rows
        .iter()
        .map(|r| std::mem::size_of::<DueRow>() + r.id.capacity() + 256)
        .sum();
    let started_bytes: usize = started_rows
        .iter()
        .map(|r| std::mem::size_of::<StartedRow>() + r.seat.capacity() + r.id.capacity())
        .sum();
    std::mem::size_of::<DueFoldEntry>() + path.as_os_str().len() + PROBE_BYTES + due_bytes + started_bytes
}

/// Non-blocking heap census reading for `hooks.saiddone.due_fold`.
pub(crate) fn census() -> Vec<Reading> {
    let base = Reading::new(
        "hooks.saiddone.due_fold",
        "settle/saiddone/due.rs:DUE_FOLD_CACHE",
        "CACHE_CAP (16) stat-validated incremental fold caches over said-done.jsonl",
    )
    .bound(CACHE_CAP);
    let reading = match DUE_FOLD_CACHE.get() {
        Some(m) => base.read(m, |r, held| {
            let bytes: u64 = held
                .iter()
                .map(|(_, e)| e.approx_bytes as u64)
                .fold(0u64, u64::saturating_add);
            r.entries(held.len()).bytes(bytes)
        }),
        None => base.entries(0).bytes(0),
    };
    vec![reading]
}

fn lru_put(held: &mut Vec<(PathBuf, DueFoldEntry)>, path: PathBuf, entry: DueFoldEntry) {
    held.retain(|(p, _)| p != &path);
    while held.len() >= CACHE_CAP {
        held.remove(0);
    }
    held.push((path, entry));
}

fn evict_path(path: &Path) {
    if let Some(c) = DUE_FOLD_CACHE.get() {
        c.lock().unwrap_or_else(|e| e.into_inner()).retain(|(p, _)| p != path);
    }
}

fn read_probe(file: &mut File, end: u64, len: usize) -> std::io::Result<Vec<u8>> {
    if len == 0 || end < len as u64 {
        return Ok(Vec::new());
    }
    file.seek(SeekFrom::Start(end - len as u64))?;
    let mut buf = vec![0u8; len];
    file.read_exact(&mut buf)?;
    Ok(buf)
}

fn verify_probe(file: &mut File, end: u64, expected: &[u8]) -> bool {
    if expected.is_empty() {
        return end == 0;
    }
    read_probe(file, end, expected.len()).is_ok_and(|got| got == expected)
}

fn probe_len_for(end: u64) -> usize {
    usize::try_from(end.min(PROBE_BYTES as u64)).unwrap_or(PROBE_BYTES)
}

fn fold_saiddone_line(line: &str, due_rows: &mut Vec<DueRow>, started_rows: &mut Vec<StartedRow>) {
    let Ok(row) = decode::<Value>(line.as_bytes()) else {
        return;
    };
    let (Some(kind), Some(id), Some(seat), Some(at)) = (
        row.get("kind").and_then(Value::as_str),
        row.get("id").and_then(Value::as_str),
        row.get("seat").and_then(Value::as_str),
        py_float(row.get("at")).filter(|t| t.is_finite()),
    ) else {
        return;
    };
    match kind {
        "due" => due_rows.push(DueRow {
            at,
            id: id.to_string(),
            row,
        }),
        "started" => started_rows.push(StartedRow {
            at,
            seat: seat.to_string(),
            id: id.to_string(),
        }),
        _ => {}
    }
}

/// Stream complete newline-terminated lines from `from` through EOF using one bounded reader.
/// Half-written trailing lines (`!line.terminated`) leave `parsed_end` before them so a later
/// append parses them once finished; `line.over_long` lines advance `parsed_end` past their
/// newline without buffering them so oversized ledgers never stall or fail behind a byte cap.
fn stream_fold_from(
    file: &mut File,
    from: u64,
    due_rows: &mut Vec<DueRow>,
    started_rows: &mut Vec<StartedRow>,
) -> std::io::Result<u64> {
    file.seek(SeekFrom::Start(from))?;
    let mut parsed_end = from;
    Lines::new(&*file, from).for_each(|line| {
        if !line.terminated {
            return;
        }
        parsed_end = line.at.saturating_add(line.len);
        if line.over_long {
            return;
        }
        let text = String::from_utf8_lossy(line.bytes());
        fold_saiddone_line(text.trim_end_matches('\r'), due_rows, started_rows);
    })?;
    Ok(parsed_end)
}

fn load_folded_ledger(ledger: &Path) -> Result<DueFoldEntry, (&'static str, String)> {
    let now_wall = wall_now_s();
    let cached = {
        let mut held = due_fold_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = held.iter().position(|(p, _)| p == ledger) {
            let entry = held[pos].1.clone();
            if pos + 1 < held.len() {
                let hit = held.remove(pos);
                held.push(hit);
            }
            Some(entry)
        } else {
            None
        }
    };

    // Fast path 1: settled unchanged regular file -> 0 opens, 0 bytes read.
    if let Some(entry) = cached.as_ref() {
        if let Ok(meta) = fs::symlink_metadata(ledger) {
            if meta.file_type().is_file() {
                let stamp = file_stamp(&meta);
                if stamp == entry.stamp && is_settled(stamp, now_wall) {
                    return Ok(entry.clone());
                }
            }
        }
    }

    let mut file = open_no_follow(ledger, OpenOptions::new().read(true), true).map_err(|e| {
        evict_path(ledger);
        ("OSError", format!("UNKNOWN: {} did not read ({e})", ledger.display()))
    })?;
    let meta = file.metadata().map_err(|e| {
        evict_path(ledger);
        ("OSError", format!("UNKNOWN: {} did not read ({e})", ledger.display()))
    })?;
    if !meta.is_file() {
        evict_path(ledger);
        return Err(("OSError", format!("UNKNOWN: {} is not a regular file", ledger.display())));
    }
    let stamp = file_stamp(&meta);
    let file_len = stamp.2;

    if let Some(mut entry) = cached {
        let same_file = entry.stamp.0 == stamp.0 && entry.stamp.1 == stamp.1;
        // Fast path 2: unchanged length (including racy window) with intact tail probe -> <=64 B read.
        if same_file
            && file_len == entry.file_len
            && (entry.parsed_end == file_len || stamp == entry.stamp)
            && verify_probe(&mut file, entry.parsed_end, &entry.tail_probe)
        {
            entry.stamp = stamp;
            let mut held = due_fold_cache().lock().unwrap_or_else(|e| e.into_inner());
            lru_put(&mut held, ledger.to_path_buf(), entry.clone());
            return Ok(entry);
        }
        // Fast path 3: append-only growth -> stream only bytes past `parsed_end` (no whole-file cap).
        if same_file
            && file_len >= entry.file_len
            && file_len > entry.parsed_end
            && verify_probe(&mut file, entry.parsed_end, &entry.tail_probe)
        {
            let new_end = stream_fold_from(&mut file, entry.parsed_end, &mut entry.due_rows, &mut entry.started_rows)
                .map_err(|e| ("OSError", format!("UNKNOWN: {} did not read ({e})", ledger.display())))?;
            let new_probe = if new_end > entry.parsed_end {
                read_probe(&mut file, new_end, probe_len_for(new_end))
                    .map_err(|e| ("OSError", format!("UNKNOWN: {} did not read ({e})", ledger.display())))?
            } else {
                entry.tail_probe
            };
            if file_len >= COLD_FADVISE_BYTES {
                fadvise_dontneed(&file);
            }
            entry.stamp = stamp;
            entry.file_len = file_len;
            entry.parsed_end = new_end;
            entry.tail_probe = new_probe;
            entry.approx_bytes = approx_entry_bytes(ledger, &entry.due_rows, &entry.started_rows);
            let mut held = due_fold_cache().lock().unwrap_or_else(|e| e.into_inner());
            lru_put(&mut held, ledger.to_path_buf(), entry.clone());
            return Ok(entry);
        }
    }

    // Cold path / truncation / trim / rotation / probe mismatch: stream complete newline-terminated
    // lines from byte 0 so a half-written trailing line is skipped and oversized ledgers never fail
    // behind a whole-file byte cap.
    let mut due_rows = Vec::new();
    let mut started_rows = Vec::new();
    let parsed_end = stream_fold_from(&mut file, 0, &mut due_rows, &mut started_rows)
        .map_err(|e| ("OSError", format!("UNKNOWN: {} did not read ({e})", ledger.display())))?;
    let tail_probe = read_probe(&mut file, parsed_end, probe_len_for(parsed_end))
        .map_err(|e| ("OSError", format!("UNKNOWN: {} did not read ({e})", ledger.display())))?;
    if file_len >= COLD_FADVISE_BYTES {
        fadvise_dontneed(&file);
    }
    let approx_bytes = approx_entry_bytes(ledger, &due_rows, &started_rows);
    let entry = DueFoldEntry {
        stamp,
        file_len,
        parsed_end,
        tail_probe,
        due_rows,
        started_rows,
        approx_bytes,
    };
    let mut held = due_fold_cache().lock().unwrap_or_else(|e| e.into_inner());
    lru_put(&mut held, ledger.to_path_buf(), entry.clone());
    Ok(entry)
}

/// One pass of the tick: fold the record at `now` and deliver one keyed line per fresh, unstarted due promise.
/// Returns how many promises were reminded (a row already under its key counts as said, never as a second line).
/// A fault is a breadcrumb in the global dir's `swallowed.jsonl`, never the Stop's: the turn already ended.
pub fn tick(global_dir: &Path, chat_dir: &Path, now: f64) -> usize {
    let settings = crate::facts::load_effective_settings(global_dir);
    tick_with_settings(global_dir, chat_dir, &settings, now)
}

/// Like [`tick`], reusing the caller's already-loaded effective settings.
pub fn tick_with_settings(
    global_dir: &Path,
    chat_dir: &Path,
    settings: &BTreeMap<String, Value>,
    now: f64,
) -> usize {
    let ledger = global_dir.join(".state").join("said-done.jsonl");
    if !ledger.is_file() {
        return 0;
    }
    match run(global_dir, chat_dir, settings, &ledger, now) {
        Ok(sent) => sent,
        Err((exc, msg)) => {
            super::swallow(global_dir, "saiddone.due", exc, &msg);
            0
        }
    }
}

fn collect_due_candidates(
    entry: &DueFoldEntry,
    now: f64,
    window_s: f64,
    fresh_s: f64,
) -> Vec<&Value> {
    let mut started: HashSet<(&str, &str)> = HashSet::new();
    for s in &entry.started_rows {
        if (now - s.at) <= window_s {
            started.insert((s.seat.as_str(), s.id.as_str()));
        }
    }
    let mut due_latest: BTreeMap<&str, &Value> = BTreeMap::new();
    for d in &entry.due_rows {
        if (now - d.at) <= window_s {
            due_latest.insert(d.id.as_str(), &d.row);
        }
    }
    let mut rows: Vec<&Value> = due_latest.into_values().collect();
    rows.sort_by(|a, b| py_float(a.get("at")).partial_cmp(&py_float(b.get("at"))).unwrap_or(std::cmp::Ordering::Equal));
    rows.into_iter()
        .filter(|row| {
            let Some(seat) = row.get("seat").and_then(Value::as_str).filter(|s| !s.is_empty()) else { return false };
            let Some(id) = row.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) else { return false };
            let Some(at) = py_float(row.get("at")).filter(|t| t.is_finite()) else { return false };
            if now - at > fresh_s {
                return false;
            }
            !started.contains(&(seat, id))
        })
        .collect()
}

fn run(
    global_dir: &Path,
    chat_dir: &Path,
    settings: &BTreeMap<String, Value>,
    ledger: &Path,
    now: f64,
) -> Result<usize, (&'static str, String)> {
    let get = |key: &str| settings.get(key);
    let fresh_s = get("saiddone.remind_fresh_s").and_then(Value::as_f64).filter(|f| f.is_finite()).unwrap_or(FRESH_S_DEFAULT);
    let width = get("saiddone.sentence_chars").and_then(Value::as_u64).unwrap_or(WIDTH_DEFAULT) as usize;
    let window_s = get("saiddone.window_days").and_then(Value::as_i64).unwrap_or(WINDOW_DAYS_DEFAULT).max(1) as f64 * 86_400.0;

    let entry = load_folded_ledger(ledger)?;
    let rows = collect_due_candidates(&entry, now, window_s, fresh_s);
    if rows.is_empty() {
        return Ok(0);
    }

    let store = ChatStore::new(chat_dir, global_dir);
    let seed = fleetd_chat::agreement::load_machine_seed(&store).map_err(|e| ("OSError", format!("the machine key does not read: {e}")))?;
    let mut sent = 0;
    for row in rows {
        let Some(seat) = row.get("seat").and_then(Value::as_str).filter(|s| !s.is_empty()) else { continue };
        let Some(id) = row.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) else { continue };
        let turns = row.get("turns").and_then(Value::as_i64).unwrap_or(0);
        let sentence = row.get("sentence").and_then(Value::as_str).unwrap_or("");
        let text = saiddone_due_text(turns, sentence, width);
        let key = format!("said-done/{id}");
        match fleetd_chat::post::machine_row(&store, &dm_room(seat), SENDER, &text, seed.as_ref(), Some(&key)) {
            Ok(_) | Err(fleetd_chat::error::ChatError::KeyReused(_)) => sent += 1,
            Err(e) => {
                super::swallow(global_dir, "saiddone.due", "DeliveryError", &format!("{seat}: {e}"));
            }
        }
    }
    Ok(sent)
}

#[cfg(test)]
mod tests {
    use super::*;
    use fleetd_bones::work_passes::checks::{apply_saiddone_line, SaidDoneState};
    use std::io::Write as _;

    fn fresh_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!("g5-saiddone-due-cache-{tag}-{}-{nanos}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn full_file_due_ids(path: &Path, now: f64, window_s: f64, fresh_s: f64) -> Vec<String> {
        let bytes = fs::read(path).unwrap();
        let text = String::from_utf8_lossy(&bytes);
        let complete = text.rfind('\n').map_or("", |i| &text[..i]);
        let mut state = SaidDoneState::default();
        for line in complete.lines() {
            apply_saiddone_line(&mut state, line, now, window_s);
        }
        let mut rows: Vec<&Value> = state.due.values().collect();
        rows.sort_by(|a, b| py_float(a.get("at")).partial_cmp(&py_float(b.get("at"))).unwrap_or(std::cmp::Ordering::Equal));
        rows.into_iter()
            .filter_map(|row| {
                let seat = row.get("seat").and_then(Value::as_str).filter(|s| !s.is_empty())?;
                let id = row.get("id").and_then(Value::as_str).filter(|s| !s.is_empty())?;
                let at = py_float(row.get("at")).filter(|t| t.is_finite())?;
                if now - at > fresh_s {
                    return None;
                }
                if state.seats.get(seat).and_then(|m| m.get(id)).is_some_and(|it| it.started_at.is_some()) {
                    return None;
                }
                Some(id.to_string())
            })
            .collect()
    }

    #[test]
    fn g2_saiddone_due_incremental_append_shrink_symlink_and_parity() {
        let dir = fresh_dir("parity");
        let ledger = dir.join("said-done.jsonl");
        let now = 1_797_600_000.0;
        let window_s = 7.0 * 86_400.0;
        let fresh_s = 21_600.0;

        {
            let mut f = File::create(&ledger).unwrap();
            let pad = "p".repeat(300);
            for i in 0..3_200 {
                writeln!(
                    f,
                    "{}",
                    serde_json::json!({"kind": "said", "id": format!("s-{i}"), "seat": "seat-a", "at": now - 1000.0, "sentence": &pad})
                )
                .unwrap();
            }
            writeln!(
                f,
                "{}",
                serde_json::json!({"kind": "due", "id": "d-1", "seat": "seat-a", "at": now - 120.0, "turns": 3, "sentence": "ship fix"})
            )
            .unwrap();
            writeln!(
                f,
                "{}",
                serde_json::json!({"kind": "due", "id": "d-2", "seat": "seat-a", "at": now - 60.0, "turns": 4, "sentence": "already started"})
            )
            .unwrap();
            writeln!(
                f,
                "{}",
                serde_json::json!({"kind": "started", "id": "d-2", "seat": "seat-a", "at": now - 30.0, "turns_later": 1})
            )
            .unwrap();
        }
        let file_len = fs::metadata(&ledger).unwrap().len();
        assert!(file_len > 1_000_000, "test ledger must exceed 1 MB, got {file_len}");

        // Cold load + exact parity with full-file apply_saiddone_line.
        let cold = load_folded_ledger(&ledger).unwrap();
        let got_cold: Vec<String> = collect_due_candidates(&cold, now, window_s, fresh_s)
            .into_iter()
            .filter_map(|v| v.get("id").and_then(Value::as_str).map(str::to_string))
            .collect();
        assert_eq!(got_cold, full_file_due_ids(&ledger, now, window_s, fresh_s));
        assert_eq!(got_cold, vec!["d-1"]);

        // 5 repeat calls must read >10x fewer bytes than file_len.
        let r0 = fleetd_infra::proc::thread_read_bytes().unwrap_or(0);
        for _ in 0..5 {
            let hit = load_folded_ledger(&ledger).unwrap();
            let ids: Vec<String> = collect_due_candidates(&hit, now, window_s, fresh_s)
                .into_iter()
                .filter_map(|v| v.get("id").and_then(Value::as_str).map(str::to_string))
                .collect();
            assert_eq!(ids, vec!["d-1"]);
        }
        let repeat_bytes = fleetd_infra::proc::thread_read_bytes().unwrap_or(0).saturating_sub(r0);
        assert!(
            repeat_bytes * 10 < file_len,
            "5 repeat calls must read <1/10 of file ({file_len} B), read {repeat_bytes} B"
        );

        // Append a new due row and a started row for d-1: delta read must be >10x smaller and exact.
        {
            let mut f = OpenOptions::new().append(true).open(&ledger).unwrap();
            writeln!(
                f,
                "{}",
                serde_json::json!({"kind": "started", "id": "d-1", "seat": "seat-a", "at": now - 10.0, "turns_later": 2})
            )
            .unwrap();
            writeln!(
                f,
                "{}",
                serde_json::json!({"kind": "due", "id": "d-3", "seat": "seat-b", "at": now - 5.0, "turns": 5, "sentence": "verify"})
            )
            .unwrap();
        }
        let r1 = fleetd_infra::proc::thread_read_bytes().unwrap_or(0);
        let appended = load_folded_ledger(&ledger).unwrap();
        let append_bytes = fleetd_infra::proc::thread_read_bytes().unwrap_or(0).saturating_sub(r1);
        assert!(
            append_bytes * 10 < file_len,
            "incremental append must read <1/10 of file ({file_len} B), read {append_bytes} B"
        );
        let got_appended: Vec<String> = collect_due_candidates(&appended, now, window_s, fresh_s)
            .into_iter()
            .filter_map(|v| v.get("id").and_then(Value::as_str).map(str::to_string))
            .collect();
        assert_eq!(got_appended, full_file_due_ids(&ledger, now, window_s, fresh_s));
        assert_eq!(got_appended, vec!["d-3"]);

        // Truncate/rewrite (simulating trim_jsonl_tail) must invalidate cache and reload exact content.
        fs::write(
            &ledger,
            format!(
                "{}\n",
                serde_json::json!({"kind": "due", "id": "d-trimmed", "seat": "seat-c", "at": now - 2.0, "turns": 2, "sentence": "after trim"})
            ),
        )
        .unwrap();
        let trimmed = load_folded_ledger(&ledger).unwrap();
        let got_trimmed: Vec<String> = collect_due_candidates(&trimmed, now, window_s, fresh_s)
            .into_iter()
            .filter_map(|v| v.get("id").and_then(Value::as_str).map(str::to_string))
            .collect();
        assert_eq!(got_trimmed, full_file_due_ids(&ledger, now, window_s, fresh_s));
        assert_eq!(got_trimmed, vec!["d-trimmed"]);

        // Symlink replacement must fail closed and never serve stale cached entries.
        let decoy = dir.join("decoy.jsonl");
        fs::write(&decoy, "").unwrap();
        fs::remove_file(&ledger).unwrap();
        std::os::unix::fs::symlink(&decoy, &ledger).unwrap();
        assert!(load_folded_ledger(&ledger).is_err(), "symlinked ledger must fail closed");

        // heap_census must report hooks.saiddone.due_fold.
        let hc = crate::heap_census();
        assert!(
            hc.iter().any(|r| r.owner == "hooks.saiddone.due_fold"),
            "heap_census must report hooks.saiddone.due_fold"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn g2_saiddone_due_streams_over_64_mib_and_incremental_appends() {
        let dir = fresh_dir("over64m");
        let ledger = dir.join("said-done.jsonl");
        let now = 1_797_600_000.0;
        let window_s = 7.0 * 86_400.0;
        let fresh_s = 21_600.0;

        {
            let mut f = File::create(&ledger).unwrap();
            f.set_len(64 << 20).unwrap();
            f.seek(SeekFrom::End(0)).unwrap();
            writeln!(
                f,
                "\n{}",
                serde_json::json!({"kind": "due", "id": "d-over-1", "seat": "seat-a", "at": now - 60.0, "turns": 3, "sentence": "stream past 64 MiB"})
            )
            .unwrap();
        }

        // Cold stream over 64 MiB must find the trailing due row without capping at 64 MiB.
        let cold = load_folded_ledger(&ledger).unwrap();
        let got_cold: Vec<String> = collect_due_candidates(&cold, now, window_s, fresh_s)
            .into_iter()
            .filter_map(|v| v.get("id").and_then(Value::as_str).map(str::to_string))
            .collect();
        assert_eq!(got_cold, vec!["d-over-1"]);

        // 5 repeat calls must read only tiny tail probes, never re-streaming 64 MiB.
        let r0 = fleetd_infra::proc::thread_read_bytes().unwrap_or(0);
        for _ in 0..5 {
            let hit = load_folded_ledger(&ledger).unwrap();
            let ids: Vec<String> = collect_due_candidates(&hit, now, window_s, fresh_s)
                .into_iter()
                .filter_map(|v| v.get("id").and_then(Value::as_str).map(str::to_string))
                .collect();
            assert_eq!(ids, vec!["d-over-1"]);
        }
        let repeat_bytes = fleetd_infra::proc::thread_read_bytes().unwrap_or(0).saturating_sub(r0);
        assert!(repeat_bytes < 4096, "5 repeat calls over >64 MiB must read <4 KiB, read {repeat_bytes} B");

        // Append past 64 MiB must stream only the delta past parsed_end.
        {
            let mut f = OpenOptions::new().append(true).open(&ledger).unwrap();
            writeln!(
                f,
                "{}",
                serde_json::json!({"kind": "started", "id": "d-over-1", "seat": "seat-a", "at": now - 10.0, "turns_later": 1})
            )
            .unwrap();
            writeln!(
                f,
                "{}",
                serde_json::json!({"kind": "due", "id": "d-over-2", "seat": "seat-b", "at": now - 5.0, "turns": 2, "sentence": "delta past 64 MiB"})
            )
            .unwrap();
        }
        let r1 = fleetd_infra::proc::thread_read_bytes().unwrap_or(0);
        let appended = load_folded_ledger(&ledger).unwrap();
        let append_bytes = fleetd_infra::proc::thread_read_bytes().unwrap_or(0).saturating_sub(r1);
        assert!(append_bytes < 4096, "delta append past >64 MiB must read <4 KiB, read {append_bytes} B");
        let got_appended: Vec<String> = collect_due_candidates(&appended, now, window_s, fresh_s)
            .into_iter()
            .filter_map(|v| v.get("id").and_then(Value::as_str).map(str::to_string))
            .collect();
        assert_eq!(got_appended, vec!["d-over-2"]);
        let _ = fs::remove_dir_all(&dir);
    }
}