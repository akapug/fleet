//! Per-room incremental tip-prefix and last-post index kept between reach passes.
//!
//! Reroute checks `reviewer_at_work` / `chat_verdict` for every overdue review ask on each pass, each ask naming
//! a distinct commit `tip`. Keying the index by room path alone (with a 7-char lowercase hex prefix -> line span
//! map) ensures each room file is scanned once and then only incrementally on append, regardless of how many
//! distinct tips are queried. Matching candidate rows are materialized on demand via bounded `read_span`.

use crate::error::Result;
use crate::types::ChatRow;
use crate::store::ChatStore;
use fleetd_infra::heap::{peek, Reading};
use std::collections::{BTreeMap, HashMap};
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

/// Rooms held at once; the one unasked longest goes first.
const MAX_HELD: usize = 64;
/// Byte ceiling across all held per-room indexes.
const MAX_HELD_BYTES: usize = 16 << 20;

/// One row whose text names the tip.
pub(crate) struct Said {
    pub(crate) from: String,
    pub(crate) at: Option<i64>,
    pub(crate) text: String,
}

/// Read-only view passed to callers of [`of`].
pub(crate) struct RoomSaid<'a> {
    /// Each sender's newest post, in epoch seconds.
    pub(crate) last: &'a BTreeMap<String, i64>,
    pub(crate) named: Vec<Said>,
}

#[derive(Default)]
struct RoomIndex {
    dev: u64,
    ino: u64,
    /// Read through here: always the end of a whole line.
    off: u64,
    probe: Vec<u8>,
    last: BTreeMap<String, i64>,
    /// 7-byte lowercase ASCII hex prefix -> ascending `(line_at, line_len)` spans in the room file.
    by_hex7: HashMap<[u8; 7], Vec<(u64, u64)>>,
    bytes: usize,
}

impl RoomIndex {
    fn recompute_bytes(&mut self, path_len: usize) {
        let last_b: usize = self.last.keys().map(|k| k.len() + 40).sum();
        let hex_b: usize = self
            .by_hex7
            .values()
            .map(|v| 48 + v.capacity() * std::mem::size_of::<(u64, u64)>())
            .sum();
        self.bytes = 128 + path_len + self.probe.capacity() + last_b + hex_b;
    }

    fn index_text(&mut self, text: &str, at: u64, len: u64) {
        for w in text.split(|c: char| !c.is_ascii_hexdigit()) {
            if w.len() < 7 {
                continue;
            }
            let b = w.as_bytes();
            let key = [
                b[0].to_ascii_lowercase(),
                b[1].to_ascii_lowercase(),
                b[2].to_ascii_lowercase(),
                b[3].to_ascii_lowercase(),
                b[4].to_ascii_lowercase(),
                b[5].to_ascii_lowercase(),
                b[6].to_ascii_lowercase(),
            ];
            let spans = self.by_hex7.entry(key).or_default();
            if spans.last() != Some(&(at, len)) {
                spans.push((at, len));
            }
        }
    }

    fn candidate_spans(&self, tip: &str) -> Vec<(u64, u64)> {
        if tip.is_empty() {
            return Vec::new();
        }
        let low = tip.to_ascii_lowercase();
        let lb = low.as_bytes();
        if lb.len() >= 7 {
            let key: [u8; 7] = [lb[0], lb[1], lb[2], lb[3], lb[4], lb[5], lb[6]];
            return self.by_hex7.get(&key).cloned().unwrap_or_default();
        }
        let mut out = Vec::new();
        for (k, spans) in &self.by_hex7 {
            if k.starts_with(lb) {
                out.extend_from_slice(spans);
            }
        }
        out.sort_unstable();
        out.dedup();
        out
    }
}

#[derive(Default)]
struct Held {
    rooms: HashMap<PathBuf, (RoomIndex, u64)>,
    total_bytes: usize,
    tick: u64,
}

impl Held {
    fn remove(&mut self, path: &PathBuf) -> Option<RoomIndex> {
        let (idx, _) = self.rooms.remove(path)?;
        self.total_bytes = self.total_bytes.saturating_sub(idx.bytes);
        Some(idx)
    }

    fn insert(&mut self, path: PathBuf, idx: RoomIndex) {
        self.remove(&path);
        if idx.bytes > MAX_HELD_BYTES {
            return;
        }
        while self.rooms.len() >= MAX_HELD || self.total_bytes.saturating_add(idx.bytes) > MAX_HELD_BYTES {
            let Some(oldest) = self.rooms.iter().min_by_key(|(_, (_, used))| *used).map(|(k, _)| k.clone()) else {
                break;
            };
            self.remove(&oldest);
        }
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        self.total_bytes = self.total_bytes.saturating_add(idx.bytes);
        self.rooms.insert(path, (idx, tick));
    }
}

fn held() -> &'static Mutex<Held> {
    static HELD: OnceLock<Mutex<Held>> = OnceLock::new();
    HELD.get_or_init(Mutex::default)
}

fn materialize_named(file: &std::fs::File, spans: &[(u64, u64)], tip: &str) -> Vec<Said> {
    let mut named = Vec::new();
    for &(at, len) in spans {
        let Ok(raw) = fleetd_infra::lines::read_span(file, at, len) else { continue };
        let raw = raw.strip_suffix(b"\n").unwrap_or(&raw);
        let Ok(text_line) = std::str::from_utf8(raw) else { continue };
        let Ok(row) = serde_json::from_str::<ChatRow>(text_line) else { continue };
        let Some(text) = row.text.filter(|t| crate::reach::names_tip(t, tip)) else { continue };
        let ts = fleetd_infra::time::strict_ts_epoch(&row.ts).map(|e| e as i64);
        named.push(Said { from: row.from, at: ts, text });
    }
    named
}

/// `ask` over what `room` says of `tip` (lower-case hex; empty names no row), read up to its last whole line.
pub(crate) fn of<T>(store: &ChatStore, room: &str, tip: &str, ask: impl FnOnce(&RoomSaid<'_>) -> T) -> Result<T> {
    let path = store.room_path(&store.resolve_dm_target(room)?);
    let mut all = held().lock().unwrap_or_else(|e| e.into_inner());
    // Taken out while it is read, so a read that fails leaves nothing half read behind.
    let before = all.remove(&path);
    let Some(file) = crate::read::open_room(&path)? else {
        let empty = BTreeMap::new();
        return Ok(ask(&RoomSaid { last: &empty, named: Vec::new() }));
    };
    let meta = file.metadata()?;
    let mut idx = before
        .filter(|s| {
            (s.dev, s.ino) == (meta.dev(), meta.ino())
                && s.off <= meta.len()
                && crate::search_cache::file_probe(&file, s.off).as_ref() == Some(&s.probe)
        })
        .unwrap_or_else(|| RoomIndex { dev: meta.dev(), ino: meta.ino(), ..RoomIndex::default() });
    if meta.len() > idx.off {
        let new_off = crate::read::each_row_span_from(&file, idx.off, |line_at, line_len, line| {
            let crate::read::Line::Row(row) = line else { return };
            let at = fleetd_infra::time::strict_ts_epoch(&row.ts).map(|e| e as i64);
            if let Some(at) = at {
                let newest = idx.last.entry(row.from).or_insert(at);
                *newest = at.max(*newest);
            }
            if let Some(text) = row.text {
                idx.index_text(&text, line_at, line_len);
            }
        })?;
        idx.off = new_off;
        idx.probe = crate::search_cache::file_probe(&file, idx.off).unwrap_or_default();
        idx.recompute_bytes(path.as_os_str().len());
    }
    let spans = idx.candidate_spans(tip);
    let named = materialize_named(&file, &spans, tip);
    let answer = ask(&RoomSaid { last: &idx.last, named });
    all.insert(path, idx);
    Ok(answer)
}

/// Heap census reading of what is held (`chat.reach.said`).
pub(crate) fn census() -> Vec<Reading> {
    let reading = Reading::new("chat.reach.said", "reachsaid.rs:HELD", "MAX_HELD / MAX_HELD_BYTES")
        .bound(MAX_HELD)
        .bound_bytes(MAX_HELD_BYTES as u64);
    vec![match peek(held()) {
        Ok(all) => reading.entries(all.rooms.len()).bytes(all.total_bytes as u64),
        Err(why) => reading.skipped(why),
    }]
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Write;

    #[test]
    fn reachsaid_many_tips_on_one_room_scans_room_once_not_per_tip() {
        let dir = std::env::temp_dir().join(format!("g5-reachsaid-tips-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = ChatStore::new(dir.join("chat"), &dir);
        store.ensure_dirs().unwrap();
        let room_name = "work-room";
        let room_path = store.room_path(room_name);

        let pad = "w".repeat(1400);
        {
            let mut f = std::fs::File::create(&room_path).unwrap();
            for i in 0..2000 {
                writeln!(
                    f,
                    "{}",
                    json!({
                        "id": format!("r{i:06x}"),
                        "ts": "2026-12-23T10:00:00Z",
                        "from": "seat-a",
                        "room": room_name,
                        "text": format!("chatter {i} {pad}")
                    })
                )
                .unwrap();
            }
            writeln!(
                f,
                "{}",
                json!({
                    "id": "hit001",
                    "ts": "2026-12-23T10:05:00Z",
                    "from": "seat-b",
                    "room": room_name,
                    "text": "VERDICT CONCUR on deadbeef0005"
                })
            )
            .unwrap();
        }
        let file_len = std::fs::metadata(&room_path).unwrap().len();
        assert!(file_len > 2_800_000, "fixture too small: {file_len}");

        // Cold call with tip 0 scans the room once.
        let (last_a, named_0) = of(&store, room_name, "deadbeef0000", |s| {
            (s.last.get("seat-a").copied(), s.named.len())
        })
        .unwrap();
        assert!(last_a.is_some());
        assert_eq!(named_0, 0);

        // 19 more distinct tips against the same 3 MiB room must NOT re-read the room (< 256 KiB total).
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for i in 1..=19 {
            let tip = format!("deadbeef{i:04x}");
            let hits = of(&store, room_name, &tip, |s| s.named.len()).unwrap();
            assert_eq!(hits, usize::from(i == 5), "tip {tip}");
        }
        let warm_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert!(
            warm_rchar < 256 * 1024,
            "19 distinct tips on {file_len}-byte room read {warm_rchar} B (must be < 256 KiB)"
        );

        // Appending a new row naming a new tip is visible incrementally.
        {
            let mut f = std::fs::OpenOptions::new().append(true).open(&room_path).unwrap();
            writeln!(
                f,
                "{}",
                json!({
                    "id": "hit002",
                    "ts": "2026-12-23T10:06:00Z",
                    "from": "seat-c",
                    "room": room_name,
                    "text": "AGREED on cafebabe1234"
                })
            )
            .unwrap();
        }
        let (has_c, hits_c) = of(&store, room_name, "cafebabe1234", |s| {
            (s.last.contains_key("seat-c"), s.named.len())
        })
        .unwrap();
        assert!(has_c && hits_c == 1);

        // Truncation/rewrite resets cleanly.
        std::fs::write(
            &room_path,
            format!(
                "{}\n",
                json!({"id":"rnew","ts":"2026-12-23T10:07:00Z","from":"seat-d","room":room_name,"text":"clean"})
            ),
        )
        .unwrap();
        let (has_a, has_d, hits_old) = of(&store, room_name, "deadbeef0005", |s| {
            (s.last.contains_key("seat-a"), s.last.contains_key("seat-d"), s.named.len())
        })
        .unwrap();
        assert!(!has_a && has_d && hits_old == 0);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
