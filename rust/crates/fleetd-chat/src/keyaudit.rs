
use crate::error::{ChatError, Result};
use crate::read::list_room_names;
use crate::rotate_flush::{is_gap_line, is_jend_line, parse_header_line, strip_journal_tail, JFRAME_HEAD};
use crate::store::{atomic_write, ChatStore};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::path::{Path, PathBuf};

/// Relative path under `<state_root>` where the daily keyed-post audit writes its latest reading.
pub const STATE_REL: &str = ".state/chat-post-key-audit.json";

/// Default recency window (24 h) separating new keyed posts from older historical rows.
pub const DEFAULT_WINDOW_S: f64 = 86_400.0;

/// Age (36 h) past which a saved daily audit reading is marked stale on `/health`.
pub const STALE_AFTER_S: f64 = 36.0 * 3600.0;

/// Matches `postop::POST_KEY_BYTES` (1 MiB) so legal large keyed-post records never read as unreadable.
const MAX_KEY_BYTES: u64 = 1 << 20;
const MAX_STATE_BYTES: u64 = 1 << 20;
const MAX_SAMPLES: usize = 20;
const MAX_KNOWN_MISSING: usize = 10_000;

/// One committed keyed post that stood in no live room and no disk journal (no message body).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MissingKeySample {
    pub id: String,
    pub room: String,
    pub ts: String,
    pub recent: bool,
}

/// Output of one daily keyed-post audit pass, saved at `<state_root>/.state/chat-post-key-audit.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KeyAuditReport {
    pub at: f64,
    pub window_s: f64,
    pub checked_total: usize,
    pub checked_recent: usize,
    pub uncommitted: usize,
    pub unreadable: usize,
    pub missing_recent: usize,
    pub missing_older: usize,
    pub missing_total: usize,
    pub missing_samples: Vec<MissingKeySample>,
    #[serde(default)]
    pub known_missing_ids: Vec<String>,
    pub line: String,
}

#[derive(Deserialize)]
struct IdOnly {
    id: Option<String>,
}

struct CommittedKey {
    id: String,
    room: String,
    ts: String,
    ts_epoch: Option<i64>,
    ts_day: Option<i64>,
    in_window: bool,
}

fn load_prior_report(path: &Path) -> Option<KeyAuditReport> {
    let raw = read_bounded_regular(path, MAX_STATE_BYTES).ok()?;
    serde_json::from_slice(&raw).ok()
}

fn read_bounded_regular(path: &Path, max_bytes: u64) -> std::io::Result<Vec<u8>> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    let file = fleetd_infra::fs::open_no_follow(path, &mut opts, true)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    let mut buf = Vec::new();
    file.take(max_bytes + 1).read_to_end(&mut buf)?;
    if buf.len() as u64 > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "file exceeds bound",
        ));
    }
    Ok(buf)
}

fn scan_room_ids(path: &Path, remaining: &mut BTreeMap<String, CommittedKey>) -> Result<()> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    let file = match fleetd_infra::fs::open_no_follow(path, &mut opts, true) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(ChatError::Io(e)),
    };
    if !file.metadata()?.is_file() {
        return Ok(());
    }
    let mut lines = fleetd_infra::lines::Lines::new(&file, 0);
    while let Some(line) = lines.next_line()? {
        if remaining.is_empty() {
            break;
        }
        let long = if line.over_long {
            match fleetd_infra::lines::read_span(&file, line.at, line.len) {
                Ok(b) => Some(b),
                Err(_) => continue,
            }
        } else {
            None
        };
        let raw = long
            .as_deref()
            .map_or(line.bytes(), |b| b.strip_suffix(b"\n").unwrap_or(b));
        if raw.iter().all(|b| b.is_ascii_whitespace()) {
            continue;
        }
        if let Ok(parsed) = serde_json::from_slice::<IdOnly>(raw) {
            if let Some(id) = parsed.id.as_deref() {
                remaining.remove(id);
            }
        }
    }
    Ok(())
}

/// Extract the row ID from the final line of a closed journal record (`{row:<canonical-json>}`
/// or `{event-id:<12-hex>}`, including trailing tags like `[unsigned]` or `{chain N}`).
fn journal_record_tail_id(line: &str) -> Option<String> {
    if line.ends_with('}') {
        if let Some(pos) = line.rfind(" {row:") {
            let json_part = &line[pos + 6..line.len() - 1];
            if let Ok(parsed) = serde_json::from_str::<IdOnly>(json_part) {
                if let Some(id) = parsed.id.filter(|s| !s.is_empty()) {
                    return Some(id);
                }
            }
        }
    }
    strip_journal_tail(line).1
}

/// Stream a disk journal file line-by-line (O(1) memory: keeps only the last line of the current
/// record) and remove every closed record's row ID from `remaining`.
///
/// Checking only the final line of each closed record guarantees that a message body mentioning
/// `{event-id:...}` or `{row:...}` on an interior line cannot spoof a missing row, and unclosed
/// torn records in framed journals do not count as durably journaled.
fn scan_journal_ids(path: &Path, remaining: &mut BTreeMap<String, CommittedKey>) -> Result<()> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    let file = match fleetd_infra::fs::open_no_follow(path, &mut opts, true) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(ChatError::Io(e)),
    };
    if !file.metadata()?.is_file() {
        return Ok(());
    }
    let mut lines = fleetd_infra::lines::Lines::new(&file, 0);
    let mut first = true;
    let mut framed = false;
    let mut in_record = false;
    let mut last_line = String::new();

    let commit_record = |in_record: &mut bool, last_line: &mut String, remaining: &mut BTreeMap<String, CommittedKey>| {
        if *in_record {
            if let Some(id) = journal_record_tail_id(last_line) {
                remaining.remove(&id);
            }
            *in_record = false;
            last_line.clear();
        }
    };

    while let Some(line) = lines.next_line()? {
        if remaining.is_empty() {
            break;
        }
        let long = if line.over_long {
            match fleetd_infra::lines::read_span(&file, line.at, line.len) {
                Ok(b) => Some(b),
                Err(_) => continue,
            }
        } else {
            None
        };
        let raw = long
            .as_deref()
            .map_or(line.bytes(), |b| b.strip_suffix(b"\n").unwrap_or(b));
        let Ok(text) = std::str::from_utf8(raw) else {
            if framed {
                in_record = false;
                last_line.clear();
            }
            continue;
        };
        let text = text.strip_suffix('\r').unwrap_or(text);
        if first {
            first = false;
            if text == JFRAME_HEAD {
                framed = true;
                continue;
            }
        }
        if is_gap_line(text) {
            if framed {
                // Unclosed framed record before a gap note is torn; do not count it.
                in_record = false;
                last_line.clear();
            } else {
                commit_record(&mut in_record, &mut last_line, remaining);
            }
            continue;
        }
        if framed {
            if is_jend_line(text).is_some() {
                commit_record(&mut in_record, &mut last_line, remaining);
                continue;
            }
            if parse_header_line(text).is_some() {
                // Starting a new header without a close marker discards any previous torn record.
                in_record = true;
                last_line.clear();
                last_line.push_str(text);
            } else if in_record {
                last_line.clear();
                last_line.push_str(text);
            }
        } else if parse_header_line(text).is_some() {
            commit_record(&mut in_record, &mut last_line, remaining);
            in_record = true;
            last_line.push_str(text);
        } else if in_record {
            last_line.clear();
            last_line.push_str(text);
        }
    }
    if !framed {
        commit_record(&mut in_record, &mut last_line, remaining);
    }
    Ok(())
}

fn journal_file_day(path: &Path) -> Option<i64> {
    let name = path.file_name()?.to_str()?;
    let date = name.strip_prefix("chat-")?.strip_suffix(".log")?;
    let b = date.as_bytes();
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    let y: i64 = date[0..4].parse().ok()?;
    let m: i64 = date[5..7].parse().ok()?;
    let d: i64 = date[8..10].parse().ok()?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    Some(fleetd_infra::time::days_from_civil(y, m, d))
}

fn list_journal_files(dir: &Path) -> Result<Vec<PathBuf>> {
    match fs::read_dir(dir) {
        Ok(entries) => {
            let mut out: Vec<PathBuf> = entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with("chat-") && n.ends_with(".log"))
                })
                .collect();
            out.sort();
            Ok(out)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(ChatError::Io(e)),
    }
}

/// Audit all committed keyed posts in `<store.global_dir>/chat-post-keys/` against live rooms and
/// disk journals, expanding the recency window to `max(window_s, now_s - prior.at)` and alarming on
/// IDs newly missing since the last saved pass while keeping already-known historical losses quiet.
/// Read-only over `chat-post-keys` and the saved state: never deletes or mutates key records.
pub fn audit_keyed_posts(store: &ChatStore, now_s: f64, window_s: f64) -> Result<KeyAuditReport> {
    let key_dir = store.global_dir.join("chat-post-keys");
    let prior = load_prior_report(&store.global_dir.join(STATE_REL));
    let mut remaining: BTreeMap<String, CommittedKey> = BTreeMap::new();
    let mut checked_total = 0usize;
    let mut checked_recent = 0usize;
    let mut uncommitted = 0usize;
    let mut unreadable = 0usize;
    let base_window_s = if window_s.is_finite() {
        window_s.max(0.0)
    } else {
        DEFAULT_WINDOW_S
    };
    let elapsed_s = prior
        .as_ref()
        .and_then(|p| (p.at.is_finite() && now_s.is_finite()).then(|| (now_s - p.at).max(0.0)))
        .unwrap_or(0.0);
    let effective_window_s = base_window_s.max(elapsed_s);
    let floor = now_s - effective_window_s;
    let base_floor = now_s - base_window_s;
    let prior_known: BTreeSet<String> = match &prior {
        Some(p) if !p.known_missing_ids.is_empty() => p.known_missing_ids.iter().cloned().collect(),
        Some(p) => p.missing_samples.iter().map(|s| s.id.clone()).collect(),
        None => BTreeSet::new(),
    };
    let has_complete_prior = prior
        .as_ref()
        .is_some_and(|p| p.missing_total == prior_known.len());

    match fs::read_dir(&key_dir) {
        Ok(entries) => {
            for entry in entries.flatten() {
                let path = entry.path();
                if !path.extension().is_some_and(|e| e == "json") {
                    continue;
                }
                let Ok(raw) = read_bounded_regular(&path, MAX_KEY_BYTES) else {
                    unreadable += 1;
                    continue;
                };
                let Ok(Value::Object(doc)) = serde_json::from_slice::<Value>(&raw) else {
                    unreadable += 1;
                    continue;
                };
                let Some(committed) = doc.get("committed") else {
                    uncommitted += 1;
                    continue;
                };
                if committed.is_null() {
                    uncommitted += 1;
                    continue;
                }
                let Some(cobj) = committed.as_object() else {
                    unreadable += 1;
                    continue;
                };
                let Some(row) = cobj.get("row").and_then(Value::as_object) else {
                    unreadable += 1;
                    continue;
                };
                let Some(id) = row
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                else {
                    unreadable += 1;
                    continue;
                };
                let room = cobj
                    .get("room")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let ts = row
                    .get("ts")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let ts_epoch = crate::meld::meeting::row_time(Some(ts.as_str()));
                let in_window = ts_epoch.is_none_or(|e| (e as f64) >= floor);
                let ts_day = ts_epoch.map(|e| e.div_euclid(86_400));
                if remaining
                    .insert(
                        id.to_string(),
                        CommittedKey {
                            id: id.to_string(),
                            room,
                            ts,
                            ts_epoch,
                            ts_day,
                            in_window,
                        },
                    )
                    .is_none()
                {
                    checked_total += 1;
                    if in_window {
                        checked_recent += 1;
                    }
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(ChatError::Io(e)),
    }

    if !remaining.is_empty() {
        for room in list_room_names(store, true)? {
            if remaining.is_empty() {
                break;
            }
            scan_room_ids(&store.room_path(&room), &mut remaining)?;
        }
    }

    if !remaining.is_empty() {
        let mut needed_days: BTreeSet<i64> = BTreeSet::new();
        let mut scan_all_journals = false;
        for k in remaining.values() {
            match k.ts_day {
                Some(d) => {
                    needed_days.insert(d - 1);
                    needed_days.insert(d);
                    needed_days.insert(d + 1);
                    needed_days.insert(d + 2);
                }
                None => scan_all_journals = true,
            }
        }
        let jdir = store.journal_dir();
        let mut journals = list_journal_files(&jdir)?;
        // Also scan pre-12-08 legacy `<state_root>/journal` when it is distinct from `journal_dir()`.
        let legacy = store.global_dir.join("journal");
        if fs::canonicalize(&legacy)
            .ok()
            .is_some_and(|l| fs::canonicalize(&jdir).ok().as_ref() != Some(&l))
        {
            journals.extend(list_journal_files(&legacy)?);
        }
        for jpath in journals {
            if remaining.is_empty() {
                break;
            }
            let take = scan_all_journals
                || match journal_file_day(&jpath) {
                    Some(day) => needed_days.contains(&day),
                    None => true,
                };
            if take {
                scan_journal_ids(&jpath, &mut remaining)?;
            }
        }
    }

    let known_missing_ids: Vec<String> = remaining
        .keys()
        .take(MAX_KNOWN_MISSING)
        .cloned()
        .collect();
    let mut missing: Vec<MissingKeySample> = remaining
        .into_values()
        .map(|k| {
            let was_known = prior_known.contains(&k.id);
            let recent = if was_known {
                // Already recorded on the prior pass: stay alarming only while still inside the
                // base 24 h recency window so an immediate re-run cannot clear an active alarm,
                // while prior-pass losses older than 24 h (including across a >24 h sleep) never
                // re-alarm.
                k.ts_epoch.is_some_and(|e| (e as f64) >= base_floor)
            } else if has_complete_prior {
                // Newly missing since the last pass, regardless of post age.
                true
            } else {
                // First run (or truncated prior state): alarm on posts within max(24 h, elapsed).
                k.in_window
            };
            MissingKeySample {
                id: k.id,
                room: k.room,
                ts: k.ts,
                recent,
            }
        })
        .collect();
    missing.sort_by(|a, b| {
        b.recent
            .cmp(&a.recent)
            .then_with(|| b.ts.cmp(&a.ts))
            .then_with(|| a.id.cmp(&b.id))
    });
    let missing_recent = missing.iter().filter(|m| m.recent).count();
    let missing_total = missing.len();
    let missing_older = missing_total.saturating_sub(missing_recent);
    missing.truncate(MAX_SAMPLES);

    let mut line = format!(
        "{missing_recent} new keyed post{} missing ({checked_recent} new, {checked_total} total checked",
        if missing_recent == 1 { "" } else { "s" }
    );
    if missing_older > 0 {
        line.push_str(&format!("; {missing_older} historical"));
    }
    if unreadable > 0 {
        line.push_str(&format!(
            "; {unreadable} unreadable key file{}",
            if unreadable == 1 { "" } else { "s" }
        ));
    }
    line.push(')');
    if missing_recent > 0 {
        let ids: Vec<&str> = missing
            .iter()
            .filter(|m| m.recent)
            .take(5)
            .map(|m| m.id.as_str())
            .collect();
        if !ids.is_empty() {
            line.push_str(&format!(": {}", ids.join(", ")));
        }
    }

    Ok(KeyAuditReport {
        at: now_s,
        window_s: effective_window_s,
        checked_total,
        checked_recent,
        uncommitted,
        unreadable,
        missing_recent,
        missing_older,
        missing_total,
        missing_samples: missing,
        known_missing_ids,
        line,
    })
}

/// Run [`audit_keyed_posts`] and atomically save the report to `<state_root>/.state/chat-post-key-audit.json`.
pub fn run_and_save(store: &ChatStore, now_s: f64, window_s: f64) -> Result<KeyAuditReport> {
    let report = audit_keyed_posts(store, now_s, window_s)?;
    let path = store.global_dir.join(STATE_REL);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    atomic_write(&path, &serde_json::to_vec(&report)?)?;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rotate_flush::{log_flush, window_retention};
    use serde_json::json;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn scratch(label: &str) -> (PathBuf, ChatStore) {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "fleetd-chat-keyaudit-{label}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("chat")).unwrap();
        fs::create_dir_all(root.join("global")).unwrap();
        let store = ChatStore::new(root.join("chat"), root.join("global"));
        store.ensure_dirs().unwrap();
        fs::write(
            root.join("global/settings.json"),
            br#"{"chat.room_window_min_drop_bytes": 0}"#,
        )
        .unwrap();
        (root, store)
    }

    fn write_key(store: &ChatStore, name: &str, committed: Value) {
        let dir = store.global_dir.join("chat-post-keys");
        fs::create_dir_all(&dir).unwrap();
        let doc = json!({
            "v": 1,
            "key_hash": "a".repeat(64),
            "request_hash": "b".repeat(64),
            "prepared": {"room": "ops", "row": {}, "sign_hex": ""},
            "committed": committed,
        });
        fs::write(dir.join(format!("{name}.json")), serde_json::to_vec(&doc).unwrap()).unwrap();
    }

    /// danger: lost-data: daily keyed-post audit must count committed posts standing in no room and no journal without false-positive text matches or >64 KiB key truncation
    #[test]
    fn audit_counts_live_journaled_historical_and_new_missing_without_text_false_positives() {
        let (root, store) = scratch("counts");
        let now = 1_798_156_800.0;
        let ts_new = "2026-12-24T22:00:00Z";
        let ts_old = "2026-12-22T12:00:00Z";

        // 1. Committed key standing in live room (unflushed), including a >64 KiB body (legal up to 1 MiB POST_KEY_BYTES).
        let big_body = "x".repeat(80_000);
        let live_row = json!({"id": "aa0000000001", "ts": ts_new, "from": "alice", "text": big_body});
        // 2. Committed key flushed to journal and then trimmed out of live room.
        let trimmed_row = json!({"id": "aa0000000002", "ts": ts_new, "from": "alice", "text": "in journal only", "ksig": {"v": 1, "pk": "00", "sig": "00"}});
        // 3. Multi-line row mentioning missing row IDs (even with `{event-id:...}` on an interior line!): must NOT count as found.
        let mention_row = json!({
            "id": "aa0000000003",
            "ts": ts_new,
            "from": "bob",
            "text": "investigating lost row aa0000000099 {event-id:aa0000000099}\nstill missing c7b5066f0a7d"
        });

        let rp = store.room_path("ops");
        fs::write(&rp, format!("{trimmed_row}\n{live_row}\n{mention_row}\n")).unwrap();
        log_flush(&store, Some("2026-12-24"), None).unwrap();
        // Trim trimmed_row out of the live room so it stands ONLY in the journal.
        let ret = window_retention(&store, "ops", 2).unwrap();
        assert_eq!(ret.dropped_rows, 1);

        // Also seed an unframed journal entry with trailing `[unsigned]` after `{event-id:...}`.
        let unframed_journal = store.journal_dir().join("chat-2026-12-23.log");
        fs::write(
            &unframed_journal,
            "2026-12-23T15:00:00Z [ops] alice: legacy row {event-id:aa0000000004} [unsigned]\n",
        )
        .unwrap();

        // Key files:
        write_key(&store, "k-live", json!({"room": "ops", "row": live_row}));
        write_key(&store, "k-trimmed", json!({"room": "ops", "row": trimmed_row}));
        write_key(
            &store,
            "k-unframed",
            json!({"room": "ops", "row": {"id": "aa0000000004", "ts": "2026-12-23T15:00:00Z", "from": "alice", "text": "legacy row"}}),
        );
        write_key(&store, "k-uncommitted", Value::Null);
        // Historical lost post (> 24h old):
        write_key(
            &store,
            "k-old-lost",
            json!({"room": "ops", "row": {"id": "c7b5066f0a7d", "ts": ts_old, "from": "seat-x", "text": "old lost"}}),
        );

        // Before adding a new missing key: missing_recent == 0, unreadable == 0, missing_older == 1!
        let rep0 = run_and_save(&store, now, DEFAULT_WINDOW_S).unwrap();
        assert_eq!(rep0.checked_total, 4);
        assert_eq!(rep0.checked_recent, 2);
        assert_eq!(rep0.uncommitted, 1);
        assert_eq!(rep0.unreadable, 0, "80 KiB key file must be readable: {rep0:?}");
        assert_eq!(rep0.missing_recent, 0, "new keyed posts must read 0 missing: {rep0:?}");
        assert_eq!(rep0.missing_older, 1);
        assert_eq!(rep0.missing_total, 1);
        assert!(store.global_dir.join(STATE_REL).is_file());

        // Now add a NEW missing key whose ID is mentioned inside mention_row's interior line: must STILL count as missing!
        write_key(
            &store,
            "k-new-lost",
            json!({"room": "ops", "row": {"id": "aa0000000099", "ts": ts_new, "from": "seat-y", "text": "dropped"}}),
        );
        let rep1 = audit_keyed_posts(&store, now, DEFAULT_WINDOW_S).unwrap();
        assert_eq!(rep1.missing_recent, 1, "interior text mention must not hide a missing row: {rep1:?}");
        assert_eq!(rep1.missing_older, 1);
        assert_eq!(rep1.missing_total, 2);
        assert_eq!(rep1.missing_samples[0].id, "aa0000000099");
        assert!(rep1.missing_samples[0].recent);
        assert!(rep1.line.contains("1 new keyed post missing"), "{}", rep1.line);

        let _ = fs::remove_dir_all(&root);
    }

    /// danger: lost-data: a hub that slept 48 h must alarm on keyed posts newly missing since the last pass (even if >24 h old) without re-alarming on already-known historical losses
    #[test]
    fn audit_after_48h_sleep_alarms_on_newly_missing_and_skips_prior_historical() {
        let (root, store) = scratch("sleep48h");
        let t0 = 1_798_156_800.0;
        let t1 = t0 + 48.0 * 3600.0;
        let t2 = t1 + 24.0 * 3600.0;

        let ts_hist = "2026-12-22T00:00:00Z"; // 72 h before t0
        let ts_vanished_old = "2026-12-22T06:00:00Z"; // 66 h before t0 (intact at t0, deleted before t1)
        let ts_during_sleep = "2026-12-25T12:00:00Z"; // 36 h before t1 (>24 h old at t1!)

        let old_live_row = json!({"id": "bb0000000001", "ts": ts_vanished_old, "from": "alice", "text": "present at t0"});
        let rp = store.room_path("ops");
        fs::write(&rp, format!("{old_live_row}\n")).unwrap();

        // At t0: one historical loss (>24 h old) and one intact old row.
        write_key(
            &store,
            "k-hist",
            json!({"room": "ops", "row": {"id": "c7b5066f0a7d", "ts": ts_hist, "from": "seat-x", "text": "old lost"}}),
        );
        write_key(&store, "k-old-live", json!({"room": "ops", "row": old_live_row}));

        let rep0 = run_and_save(&store, t0, DEFAULT_WINDOW_S).unwrap();
        assert_eq!(rep0.missing_recent, 0, "historical loss must not alarm on first pass: {rep0:?}");
        assert_eq!(rep0.missing_older, 1);
        assert_eq!(rep0.missing_total, 1);

        // Hub sleeps 48 h. During the sleep:
        // 1. A post committed 36 h before t1 is lost (older than 24 h at t1, but inside max(24h, 48h)!).
        write_key(
            &store,
            "k-sleep-lost",
            json!({"room": "dm-seat-alpha", "row": {"id": "aa0000000036", "ts": ts_during_sleep, "from": "seat-y", "text": "lost during sleep"}}),
        );
        // 2. The old post that WAS present at t0 disappears from the room (newly missing!).
        fs::write(&rp, "").unwrap();

        let rep1 = run_and_save(&store, t1, DEFAULT_WINDOW_S).unwrap();
        assert!(
            (rep1.window_s - 48.0 * 3600.0).abs() < 1.0,
            "effective window must expand to max(24h, elapsed=48h), got {}",
            rep1.window_s
        );
        assert_eq!(
            rep1.missing_recent, 2,
            "both the 36h-old loss and the newly vanished old post must alarm, while prior historical must not: {rep1:?}"
        );
        assert_eq!(rep1.missing_older, 1, "prior historical loss must stay historical: {rep1:?}");
        assert_eq!(rep1.missing_total, 3);
        let alarming_ids: BTreeSet<&str> = rep1
            .missing_samples
            .iter()
            .filter(|s| s.recent)
            .map(|s| s.id.as_str())
            .collect();
        assert_eq!(alarming_ids, BTreeSet::from(["aa0000000036", "bb0000000001"]));
        assert!(
            rep1.missing_samples
                .iter()
                .any(|s| s.id == "c7b5066f0a7d" && !s.recent),
            "prior historical loss must remain non-recent: {:?}",
            rep1.missing_samples
        );

        // Pass 3 (24 h later, no new losses): window returns to 24 h and previously seen losses (>24 h old) do not re-alarm.
        let rep2 = run_and_save(&store, t2, DEFAULT_WINDOW_S).unwrap();
        assert!((rep2.window_s - DEFAULT_WINDOW_S).abs() < 1.0, "{}", rep2.window_s);
        assert_eq!(rep2.missing_recent, 0, "previously seen losses >24h old must not re-alarm: {rep2:?}");
        assert_eq!(rep2.missing_older, 3);
        assert_eq!(rep2.missing_total, 3);

        // Fresh loss (6 h before t2): immediate re-run 5 min later must NOT silence an active <24 h alarm.
        write_key(
            &store,
            "k-fresh-lost",
            json!({"room": "ops", "row": {"id": "dd0000000006", "ts": "2026-12-27T18:00:00Z", "from": "seat-z", "text": "fresh loss"}}),
        );
        let rep3 = run_and_save(&store, t2 + 60.0, DEFAULT_WINDOW_S).unwrap();
        assert_eq!(rep3.missing_recent, 1, "fresh loss must alarm: {rep3:?}");
        let rep4 = run_and_save(&store, t2 + 360.0, DEFAULT_WINDOW_S).unwrap();
        assert_eq!(rep4.missing_recent, 1, "immediate re-run must keep active <24h loss alarming: {rep4:?}");

        let _ = fs::remove_dir_all(&root);
    }
}
