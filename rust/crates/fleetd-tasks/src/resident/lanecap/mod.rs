//!   tick `lane-capacity`  every `bones.lanecap.sample_s`: the resident's free-slots memos (fresh counts lanes, a stale one
//!   is UNKNOWN, a gone one is left out), each seat's family from duty 2's register, the capacity
//!   modes, the seat verdicts (the turn bit) and the plan controller's measured share, as one row
//!   appended to `<global>/.state/lane-capacity.jsonl` (the ring trims past
//!   `bones.lanecap.max_bytes`). The alert beside it is duty 5's (`lane_passes::idle_families`).
//!
//! The row builder and the ring are duty 5's (`fleetd_bones::lanecap_sample`, tested there); this module is only the tick
//! and the memo adapter that feeds it. An input that does not read FAILS the pass (nothing is appended), never a row of
//! zeros: a ledger row of empty counts would read as "no lanes run" and is worse than no row.

use super::{safe_duration, values_arc};
use fleetd_bones::clock::{Body, Ctx, Mount, Outcome};
use fleetd_bones::lane_passes::{idle_families, lanecap_offer_text, offer_sig, LaneCapOffer};
use fleetd_bones::lanecap_sample::{record, sample, SampleInput, SampleSeat, LEDGER};
use fleetd_bones::Bones;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub const TICK: &str = "timer:kernel:tick:lane-capacity";
pub const MEMO_PREFIX: &str = "stopguard-slots-";
const IDLE_WINDOW_S_KEY: &str = "bones.lanecap.idle_window_s";
const IDLE_SHARE_KEY: &str = "bones.lanecap.idle_share";
const OFFER_ESCALATE_S_KEY: &str = "bones.lanecap.offer_escalate_s";
const ALERT_REPEAT_S_KEY: &str = "bones.lanecap.alert_repeat_s";
const HEADROOM_RAISE_SHARE_KEY: &str = "planpace.headroom_raise_share";
const INCIDENTS_LEAD_KEY: &str = "incidents.lead_seat";
const DEFAULT_IDLE_WINDOW_S: f64 = 900.0;
const DEFAULT_IDLE_SHARE: f64 = 0.5;
const DEFAULT_OFFER_ESCALATE_S: f64 = 1800.0;
const DEFAULT_ALERT_REPEAT_S: f64 = 3600.0;
const FOLLOW_CAP_BYTES: u64 = 8 << 20;
const FOLLOW_PROBE_BYTES: usize = 128;
const FOLLOW_RACY_NS: i128 = 2_000_000_000;
const MAX_OFFERS: usize = 400;
const OFFER_SENDER: &str = "bones";

type DeliverFn = Arc<dyn Fn(&str, &str, &str) -> Result<(), String> + Send + Sync>;

#[derive(Clone, Debug)]
struct OfferEntry {
    at: f64,
    rows: Vec<String>,
    escalated: bool,
    posted: bool,
}

#[derive(Default)]
struct IdleAlertState {
    recent: VecDeque<Value>,
    told: BTreeMap<String, f64>,
    offers: BTreeMap<(String, String, String), OfferEntry>,
    meta_told: BTreeSet<String>,
}

/// One registered seat as the sample reads it, from duty 2: its state verdict (the turn bit) and its record's family.
pub struct SeatFacts {
    pub verdict: Result<String, String>,
    pub family: Option<String>,
}
/// Every registered seat's facts; Err: the register did not read.
pub type Seats = Arc<dyn Fn() -> Result<BTreeMap<String, SeatFacts>, String> + Send + Sync>;
/// The capacity modes' rows in their own order, `(key, mode, lanes)`; Err: the modes did not read.
pub type Modes = Arc<dyn Fn(f64) -> Result<Vec<(String, String, Option<i64>)>, String> + Send + Sync>;
/// `{seat: measured per-minute share}`; empty when nothing was measured this minute.
pub type Pace = Arc<dyn Fn() -> BTreeMap<String, f64> + Send + Sync>;

const FAMILY_MEMO_S: f64 = 600.0;
const MEMO_RACY_S: f64 = 2.0;
type MemoStamp = (u64, u64, u64, u32, i128, i128);
type MemoRow = (String, i64, i64, f64);

struct Tick {
    global: PathBuf,
    seats: Seats,
    modes: Modes,
    pace: Pace,
    labels: Mutex<BTreeMap<String, (String, f64)>>,
    memos: BTreeMap<String, (MemoStamp, Option<MemoRow>)>,
    unclaimed: UnclaimedCache,
    idle: IdleAlertState,
    deliver: DeliverFn,
}

fn num(v: &Value, fallback: f64) -> f64 { v.as_f64().unwrap_or(fallback) }

fn dm_deliver(global: PathBuf) -> DeliverFn {
    Arc::new(move |seat: &str, text: &str, key: &str| {
        let state_root = global.join("fleetd-front");
        let chat_dir = state_root.join("chat");
        if !chat_dir.is_dir() {
            return Ok(());
        }
        let store = fleetd_chat::store::ChatStore::new(&chat_dir, &state_root)
            .with_settings_root(&global);
        let room = store
            .resolve_dm_target(&fleetd_chat::store::dm_room(seat))
            .map_err(|e| e.to_string())?;
        let seed = fleetd_chat::agreement::load_machine_seed(&store)
            .ok()
            .flatten();
        fleetd_chat::post::machine_row(&store, &room, OFFER_SENDER, text, seed.as_ref(), Some(key))
            .map(|_| ())
            .map_err(|e| e.to_string())
    })
}

/// Compact parsed record from one `follow.jsonl` line: only the fields needed for unclaimed-row indexing.
#[derive(Clone, Debug)]
struct FollowRow {
    id: String,
    unclaimed_project: Option<String>,
}

#[derive(Clone, Debug)]
struct FollowLine {
    start: u64,
    row: FollowRow,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FollowStamp {
    dev: u64,
    ino: u64,
    len: u64,
    mtime_ns: i128,
    ctime_ns: i128,
}

impl FollowStamp {
    #[cfg(unix)]
    fn from_meta(m: &std::fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        Self {
            dev: m.dev(),
            ino: m.ino(),
            len: m.len(),
            mtime_ns: i128::from(m.mtime()) * 1_000_000_000 + i128::from(m.mtime_nsec()),
            ctime_ns: i128::from(m.ctime()) * 1_000_000_000 + i128::from(m.ctime_nsec()),
        }
    }

    fn is_settled(&self) -> bool {
        fleetd_infra::time::unix_now_ns()
            .is_some_and(|now| now - self.mtime_ns.max(self.ctime_ns) >= FOLLOW_RACY_NS)
    }
}

/// Incremental sliding-window cache for unclaimed rows in `<global>/follow.jsonl`:
/// seeks from the prior line-boundary offset on appends (verifying a 128-byte boundary probe to catch
/// in-place rewrites) and resets cleanly on truncation, inode rotation, oversized appends, or probe mismatch.
#[derive(Default)]
struct UnclaimedCache {
    stamp: Option<FollowStamp>,
    cap: u64,
    offset: u64,
    head_probe: Vec<u8>,
    tail_probe: Vec<u8>,
    lines: VecDeque<FollowLine>,
    trailing: Option<(u64, FollowRow)>,
    by_project: BTreeMap<String, Vec<String>>,
}

fn parse_follow_line(raw_line: &[u8]) -> Option<FollowRow> {
    let text = String::from_utf8_lossy(raw_line);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let Ok(Value::Object(obj)) = fleetd_infra::json::decode::<Value>(trimmed.as_bytes()) else {
        return None;
    };
    let id = obj
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?
        .to_owned();
    let state = obj.get("state").and_then(Value::as_str).unwrap_or("");
    let unclaimed_project = if matches!(state, "done" | "closed" | "archived" | "abandoned") {
        None
    } else {
        let claimed = obj
            .get("refs")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .any(|r| r.to_ascii_lowercase().starts_with("claimed:"));
        let owned = obj
            .get("owner")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
        if claimed || owned {
            None
        } else {
            Some(
                obj.get("project")
                    .or_else(|| obj.get("about"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("fleet")
                    .to_owned(),
            )
        }
    };
    Some(FollowRow { id, unclaimed_project })
}

fn build_unclaimed_map(
    lines: &VecDeque<FollowLine>,
    trailing: Option<&(u64, FollowRow)>,
) -> BTreeMap<String, Vec<String>> {
    let mut latest: BTreeMap<&str, Option<&str>> = BTreeMap::new();
    for entry in lines {
        latest.insert(entry.row.id.as_str(), entry.row.unclaimed_project.as_deref());
    }
    if let Some((_, row)) = trailing {
        latest.insert(row.id.as_str(), row.unclaimed_project.as_deref());
    }
    let mut by_project: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (id, proj) in latest {
        if let Some(proj) = proj {
            by_project.entry(proj.to_owned()).or_default().push(id.to_owned());
        }
    }
    by_project
}

fn push_complete_follow_lines(data: &[u8], base_offset: u64, out: &mut VecDeque<FollowLine>) {
    let mut pos = 0usize;
    for raw in data.split_inclusive(|&b| b == b'\n') {
        let line_start = base_offset + pos as u64;
        pos += raw.len();
        let line = raw.strip_suffix(b"\n").unwrap_or(raw);
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if let Some(row) = parse_follow_line(line) {
            out.push_back(FollowLine { start: line_start, row });
        }
    }
}

fn read_probe_at(file: &mut std::fs::File, at: u64) -> Option<Vec<u8>> {
    use std::io::{Read as _, Seek as _, SeekFrom};
    let len = at.min(FOLLOW_PROBE_BYTES as u64);
    if len == 0 {
        return Some(Vec::new());
    }
    file.seek(SeekFrom::Start(at - len)).ok()?;
    let mut buf = vec![0u8; len as usize];
    file.read_exact(&mut buf).ok()?;
    Some(buf)
}

fn read_head_probe_file(file: &mut std::fs::File, file_len: u64) -> Option<Vec<u8>> {
    use std::io::{Read as _, Seek as _, SeekFrom};
    let len = file_len.min(FOLLOW_PROBE_BYTES as u64) as usize;
    if len == 0 {
        return Some(Vec::new());
    }
    file.seek(SeekFrom::Start(0)).ok()?;
    let mut buf = vec![0u8; len];
    file.read_exact(&mut buf).ok()?;
    Some(buf)
}

#[cfg(test)]
fn parse_unclaimed_rows(bytes: &[u8], cut: bool) -> BTreeMap<String, Vec<String>> {
    let slice = if cut {
        match bytes.iter().position(|&b| b == b'\n') {
            Some(pos) => &bytes[pos + 1..],
            None => return BTreeMap::new(),
        }
    } else {
        bytes
    };
    let mut lines = VecDeque::new();
    push_complete_follow_lines(slice, 0, &mut lines);
    build_unclaimed_map(&lines, None)
}

/// Unclaimed open rows by project read from the active tail of `<global>/follow.jsonl` (bounded, no-follow).
/// Unchanged settled files cost 0 bytes; appends read only the appended delta (verified against a 128-byte
/// boundary probe before `offset`); truncation, rotation, oversized appends, or probe mismatch re-read the
/// bounded tail cleanly without ever scanning from byte 0 on multi-hundred-MB ledgers.
fn unclaimed_rows_by_project_cached(
    global: &Path,
    cap: u64,
    cache: &mut UnclaimedCache,
) -> BTreeMap<String, Vec<String>> {
    use std::io::{Read as _, Seek as _, SeekFrom};

    let path = global.join("follow.jsonl");
    #[cfg(not(unix))]
    {
        let Ok((bytes, start)) = fleetd_infra::filecache::read_tail(&path, cap) else {
            *cache = UnclaimedCache::default();
            return BTreeMap::new();
        };
        let slice = if start > 0 {
            match bytes.iter().position(|&b| b == b'\n') {
                Some(pos) => &bytes[pos + 1..],
                None => return BTreeMap::new(),
            }
        } else {
            &bytes
        };
        let mut lines = VecDeque::new();
        push_complete_follow_lines(slice, 0, &mut lines);
        let parsed = build_unclaimed_map(&lines, None);
        cache.by_project = parsed.clone();
        return parsed;
    }

    #[cfg(unix)]
    {
        let pre_meta = match std::fs::symlink_metadata(&path) {
            Ok(m) if m.file_type().is_file() => m,
            _ => {
                *cache = UnclaimedCache::default();
                return BTreeMap::new();
            }
        };
        let pre_stamp = FollowStamp::from_meta(&pre_meta);
        if pre_stamp.is_settled() && cache.stamp == Some(pre_stamp) && cache.cap == cap {
            return cache.by_project.clone();
        }

        let mut opts = std::fs::OpenOptions::new();
        opts.read(true);
        // fail-open-allow: an absent, symlinked, or unreadable follow.jsonl yields no unclaimed rows so the lane-capacity tick still records its sample row.
        let Ok(mut file) = fleetd_infra::fs::open_no_follow(&path, &mut opts, true) else {
            *cache = UnclaimedCache::default();
            return BTreeMap::new();
        };
        let Ok(fmeta) = file.metadata() else {
            *cache = UnclaimedCache::default();
            return BTreeMap::new();
        };
        if !fmeta.is_file() {
            *cache = UnclaimedCache::default();
            return BTreeMap::new();
        }
        let cur_stamp = FollowStamp::from_meta(&fmeta);
        let file_len = cur_stamp.len;

        // Incremental append fast path: same inode, grew past prior complete-line offset within `cap`,
        // and the 128-byte boundary probe ending at `cache.offset` matches verbatim.
        let can_append = cache
            .stamp
            .is_some_and(|s| s.dev == cur_stamp.dev && s.ino == cur_stamp.ino)
            && cache.cap == cap
            && file_len > cache.offset
            && file_len - cache.offset <= cap
            && cache.offset >= cache.tail_probe.len() as u64
            && (cache.offset == 0 || !cache.tail_probe.is_empty());

        if can_append {
            let head_ok = if cache.head_probe.is_empty() {
                true
            } else {
                let mut head = vec![0u8; cache.head_probe.len()];
                file.seek(SeekFrom::Start(0)).is_ok()
                    && file.read_exact(&mut head).is_ok()
                    && head == cache.head_probe
            };
            let probe_len = cache.tail_probe.len();
            let read_start = cache.offset - probe_len as u64;
            let want = file_len - read_start;
            let mut buf = Vec::new();
            if head_ok
                && file.seek(SeekFrom::Start(read_start)).is_ok()
                && (&mut file).take(want).read_to_end(&mut buf).is_ok()
                && buf.len() >= probe_len
                && buf[..probe_len] == cache.tail_probe[..]
            {
                if cache.head_probe.len() < FOLLOW_PROBE_BYTES {
                    cache.head_probe = read_head_probe_file(&mut file, file_len).unwrap_or_default();
                }
                let delta = &buf[probe_len..];
                let complete_len = delta
                    .iter()
                    .rposition(|&b| b == b'\n')
                    .map_or(0, |i| i + 1);
                if complete_len > 0 {
                    push_complete_follow_lines(&delta[..complete_len], cache.offset, &mut cache.lines);
                    let new_offset = cache.offset + complete_len as u64;
                    let end_in_buf = probe_len + complete_len;
                    let keep = FOLLOW_PROBE_BYTES.min(end_in_buf);
                    cache.tail_probe = buf[end_in_buf - keep..end_in_buf].to_vec();
                    cache.offset = new_offset;
                }
                let rest = &delta[complete_len..];
                let trimmed_rest = rest.strip_suffix(b"\r").unwrap_or(rest);
                cache.trailing = parse_follow_line(trimmed_rest).map(|r| (cache.offset, r));

                let keep_floor = if file_len > cap {
                    file_len - cap + 1
                } else {
                    0
                };
                while cache.lines.front().is_some_and(|l| l.start < keep_floor) {
                    cache.lines.pop_front();
                }
                if cache.trailing.as_ref().is_some_and(|(s, _)| *s < keep_floor) {
                    cache.trailing = None;
                }
                cache.by_project = build_unclaimed_map(&cache.lines, cache.trailing.as_ref());
                let stable = std::fs::symlink_metadata(&path)
                    .is_ok_and(|post| post.file_type().is_file() && FollowStamp::from_meta(&post) == cur_stamp);
                cache.stamp = stable.then_some(cur_stamp);
                return cache.by_project.clone();
            }
        }

        // Cold / reset path: seek directly to the last `cap` bytes and rebuild the bounded window.
        let start = file_len.saturating_sub(cap);
        let mut buf = Vec::new();
        if file.seek(SeekFrom::Start(start)).is_err()
            || (&mut file).take(file_len - start).read_to_end(&mut buf).is_err()
        {
            *cache = UnclaimedCache::default();
            return BTreeMap::new();
        }
        if file_len >= fleetd_infra::fs::COLD_FADVISE_BYTES {
            fleetd_infra::fs::fadvise_dontneed(&file);
        }
        let cut = start > 0;
        let slice_start = if cut {
            match buf.iter().position(|&b| b == b'\n') {
                Some(pos) => pos + 1,
                None => {
                    *cache = UnclaimedCache::default();
                    return BTreeMap::new();
                }
            }
        } else {
            0
        };
        let base_off = start + slice_start as u64;
        let slice = &buf[slice_start..];
        let complete_len = slice
            .iter()
            .rposition(|&b| b == b'\n')
            .map_or(0, |i| i + 1);
        let mut lines = VecDeque::new();
        if complete_len > 0 {
            push_complete_follow_lines(&slice[..complete_len], base_off, &mut lines);
        }
        let new_offset = base_off + complete_len as u64;
        let rest = &slice[complete_len..];
        let trimmed_rest = rest.strip_suffix(b"\r").unwrap_or(rest);
        let trailing = parse_follow_line(trimmed_rest).map(|r| (new_offset, r));
        let end_in_buf = slice_start + complete_len;
        let tail_probe = if end_in_buf >= FOLLOW_PROBE_BYTES || new_offset <= end_in_buf as u64 {
            let keep = FOLLOW_PROBE_BYTES.min(end_in_buf);
            buf[end_in_buf - keep..end_in_buf].to_vec()
        } else {
            read_probe_at(&mut file, new_offset).unwrap_or_default()
        };
        let head_probe = if start == 0 {
            let keep = FOLLOW_PROBE_BYTES.min(buf.len());
            buf[..keep].to_vec()
        } else {
            read_head_probe_file(&mut file, file_len).unwrap_or_default()
        };
        let by_project = build_unclaimed_map(&lines, trailing.as_ref());
        let stable = std::fs::symlink_metadata(&path)
            .is_ok_and(|post| post.file_type().is_file() && FollowStamp::from_meta(&post) == cur_stamp);
        *cache = UnclaimedCache {
            stamp: stable.then_some(cur_stamp),
            cap,
            offset: new_offset,
            head_probe,
            tail_probe,
            lines,
            trailing,
            by_project: by_project.clone(),
        };
        by_project
    }
}

fn escalate_text(seat: &str, rows: &[String], fam: &str, offered_at: f64, now: f64) -> String {
    let mins = ((now - offered_at).max(0.0) / 60.0).round() as u64;
    let preview: Vec<&str> = rows.iter().take(8).map(String::as_str).collect();
    format!(
        "[ACT] idle-lane offer escalation: {seat} ({fam}) has {} offered unclaimed row(s) sitting unclaimed for {mins} min: {}.",
        rows.len(),
        preview.join(", ")
    )
}

impl IdleAlertState {
    #[cfg(test)]
    fn evaluate(
        &mut self,
        row: Value,
        now: f64,
        settings: &Map<String, Value>,
        unclaimed: &BTreeMap<String, Vec<String>>,
        deliver: &DeliverFn,
    ) {
        self.evaluate_with_unclaimed(row, now, settings, || unclaimed.clone(), deliver);
    }

    fn evaluate_with_unclaimed(
        &mut self,
        row: Value,
        now: f64,
        settings: &Map<String, Value>,
        mut load_unclaimed: impl FnMut() -> BTreeMap<String, Vec<String>>,
        deliver: &DeliverFn,
    ) {
        let window_s = num(
            settings.get(IDLE_WINDOW_S_KEY).unwrap_or(&Value::Null),
            DEFAULT_IDLE_WINDOW_S,
        )
        .max(0.0);
        let share = num(
            settings.get(IDLE_SHARE_KEY).unwrap_or(&Value::Null),
            DEFAULT_IDLE_SHARE,
        )
        .clamp(0.0, 1.0);
        let escalate_s = num(
            settings.get(OFFER_ESCALATE_S_KEY).unwrap_or(&Value::Null),
            DEFAULT_OFFER_ESCALATE_S,
        )
        .max(0.0);
        let repeat_s = num(
            settings.get(ALERT_REPEAT_S_KEY).unwrap_or(&Value::Null),
            DEFAULT_ALERT_REPEAT_S,
        )
        .max(0.0);
        let pace_line = settings
            .get(HEADROOM_RAISE_SHARE_KEY)
            .and_then(Value::as_f64)
            .filter(|x| x.is_finite() && *x > 0.0);
        let meta_lead = settings
            .get(INCIDENTS_LEAD_KEY)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());

        self.recent.push_back(row);
        while self
            .recent
            .front()
            .and_then(|r| r.get("at"))
            .and_then(Value::as_f64)
            .is_some_and(|at| now - at > window_s + 120.0)
        {
            self.recent.pop_front();
        }
        if window_s <= 0.0 {
            return;
        }

        let recent_slice = self.recent.make_contiguous();
        let idle = idle_families(recent_slice, window_s, share, now, pace_line);
        let mut loaded_unclaimed: Option<BTreeMap<String, Vec<String>>> = None;
        let mut seat_projects: BTreeMap<String, String> = BTreeMap::new();
        for (fam, got) in &idle {
            for (seat, project, _, _) in &got.seats {
                seat_projects.insert(seat.clone(), project.clone());
            }
            if got.seats.is_empty()
                || self.told.get(fam).is_some_and(|&prev| now - prev < repeat_s)
            {
                continue;
            }
            let unclaimed = loaded_unclaimed.get_or_insert_with(&mut load_unclaimed);
            let named: Vec<(&str, i64, i64, &[String])> = got
                .seats
                .iter()
                .filter_map(|(seat, project, run, eff)| {
                    let rows = unclaimed.get(project.as_str())?;
                    (!rows.is_empty()).then_some((seat.as_str(), *run, *eff, rows.as_slice()))
                })
                .collect();
            if named.is_empty() {
                continue;
            }
            self.told.insert(fam.clone(), now);
            for (seat, running, effective, rows) in named {
                let sig = offer_sig(rows);
                let key = (fam.clone(), seat.to_owned(), sig.clone());
                let entry = self.offers.entry(key).or_insert_with(|| OfferEntry {
                    at: now,
                    rows: rows.to_vec(),
                    escalated: false,
                    posted: false,
                });
                if !entry.posted {
                    let text = lanecap_offer_text(&LaneCapOffer {
                        seat,
                        fam,
                        pct: got.pct,
                        mode: got.mode.as_deref(),
                        running,
                        effective,
                        rows,
                        window_s: window_s as u64,
                        escalate_s: escalate_s as u64,
                    });
                    let dm_key = format!("lanes-idle-offer/{fam}/{seat}/{sig}");
                    if deliver(seat, &text, &dm_key).is_ok() {
                        entry.posted = true;
                    }
                }
            }
            while self.offers.len() > MAX_OFFERS {
                if let Some(oldest) = self
                    .offers
                    .iter()
                    .min_by(|a, b| a.1.at.total_cmp(&b.1.at))
                    .map(|(k, _)| k.clone())
                {
                    self.offers.remove(&oldest);
                } else {
                    break;
                }
            }
        }

        // Sweep offers: drop claimed/closed rows, escalate once past offer_escalate_s.
        if self.offers.is_empty() {
            self.meta_told.clear();
            return;
        }
        let unclaimed = loaded_unclaimed.get_or_insert_with(&mut load_unclaimed);
        let all_unclaimed: BTreeSet<&str> = unclaimed
            .values()
            .flat_map(|v| v.iter().map(String::as_str))
            .collect();
        let mut keys: Vec<(String, String, String)> = self.offers.keys().cloned().collect();
        keys.sort_by(|a, b| self.offers[a].at.total_cmp(&self.offers[b].at));
        for key in keys {
            let (fam, seat, sig) = (&key.0, &key.1, &key.2);
            let current_for_seat: Option<&[String]> = seat_projects
                .get(seat)
                .and_then(|p| unclaimed.get(p).map(Vec::as_slice));
            let still: Vec<String> = self.offers[&key]
                .rows
                .iter()
                .filter(|r| match current_for_seat {
                    Some(list) => list.iter().any(|x| x == *r),
                    None => all_unclaimed.contains(r.as_str()),
                })
                .cloned()
                .collect();
            if still.is_empty() {
                self.offers.remove(&key);
                continue;
            }
            let entry = self.offers.get_mut(&key).expect("key exists");
            entry.rows = still.clone();
            if entry.escalated || now - entry.at < escalate_s {
                continue;
            }
            entry.escalated = true;
            if let Some(lead) = meta_lead {
                if !self.meta_told.contains(fam) {
                    self.meta_told.insert(fam.clone());
                    let text = escalate_text(seat, &still, fam, entry.at, now);
                    let dm_key = format!("lanes-idle-escalate/{fam}/{seat}/{sig}/{lead}");
                    let _ = deliver(lead, &text, &dm_key);
                }
            }
        }
        self.meta_told
            .retain(|fam| self.offers.keys().any(|(f, _, _)| f == fam));
    }
}

fn memo_stat(path: &Path) -> Option<(MemoStamp, bool)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let m = std::fs::symlink_metadata(path).ok()?;
        if !m.is_file() {
            return None;
        }
        let mtime_ns = i128::from(m.mtime()) * 1_000_000_000 + i128::from(m.mtime_nsec());
        let ctime_ns = i128::from(m.ctime()) * 1_000_000_000 + i128::from(m.ctime_nsec());
        let now = fleetd_infra::time::unix_now_ns().map_or(0.0, |ns| ns as f64 * 1e-9);
        let changed = (m.mtime() as f64 + m.mtime_nsec() as f64 * 1e-9)
            .max(m.ctime() as f64 + m.ctime_nsec() as f64 * 1e-9);
        Some(((m.dev(), m.ino(), m.len(), m.mode(), mtime_ns, ctime_ns), now - changed >= MEMO_RACY_S))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

/// One seat's memo `(project, lanes running, lanes it may run, memo time)`, or None when the memo does not read
/// (absent, unparsable, or no counts). Read through the same no-follow bounded reader the capacity board's memo fold
/// uses; the seat's own hooks write the file. Stat-keyed per tick so unchanged memos avoid redundant reads/parses.
fn memo_of(
    global: &Path,
    seat: &str,
    cache: &mut BTreeMap<String, (MemoStamp, Option<MemoRow>)>,
) -> Option<MemoRow> {
    let path = global.join(".state").join(format!("{MEMO_PREFIX}{seat}.json"));
    let before = memo_stat(&path);
    if let Some((stamp, true)) = before {
        if let Some((cached_stamp, cached_row)) = cache.get(seat) {
            if *cached_stamp == stamp {
                return cached_row.clone();
            }
        }
    }
    let parsed = (|| -> Option<MemoRow> {
        let bytes = fleetd_infra::fs::read_regular(&path).ok()?;
        let doc: Value = fleetd_infra::json::decode(&bytes).ok()?;
        let int = |v: Option<&Value>| v.and_then(Value::as_i64);
        let project = doc.get("project").and_then(Value::as_str).filter(|p| !p.is_empty()).unwrap_or("-").to_string();
        Some((project, int(doc.get("running"))?, int(doc.get("effective"))?, doc.get("at").and_then(Value::as_f64)?))
    })();
    if let Some((stamp, true)) = before {
        if memo_stat(&path).is_some_and(|(after, settled)| settled && after == stamp) {
            cache.insert(seat.to_owned(), (stamp, parsed.clone()));
        } else {
            cache.remove(seat);
        }
    } else {
        cache.remove(seat);
    }
    parsed
}

impl Body for Tick {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let now = fleetd_bones::kernel::secs(ctx.now);
        let v = values_arc(&self.global);
        let every = num(v.get("bones.lanecap.sample_s").unwrap_or(&Value::Null), 60.0).max(1.0);
        ctx.wake_in(safe_duration(every));
        if v.get("bones.lanecap.enabled").and_then(Value::as_bool) == Some(false) {
            return Outcome::Unchanged;
        }
        let memo_s = num(v.get("stopguard.slots_memo_s").unwrap_or(&Value::Null), 300.0);
        let gone = num(v.get("bones.lanecap.gone_after_s").unwrap_or(&Value::Null), 0.0);
        let max_bytes = num(v.get("bones.lanecap.max_bytes").unwrap_or(&Value::Null), 16_777_216.0).max(1024.0) as u64;
        let seats = match (self.seats)() {
            Ok(s) => s,
            Err(why) => return Outcome::Failed(format!("the seat register did not read: {why}")),
        };
        let families = match (self.modes)(now) {
            Ok(f) => f,
            Err(why) => return Outcome::Failed(format!("the capacity modes did not read: {why}")),
        };
        let verdict = |seat: &str| seats.get(seat).and_then(|f| f.verdict.clone().ok());
        self.memos.retain(|seat, _| seats.contains_key(seat));
        let mut held = self.labels.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut rows: Vec<SampleSeat> = Vec::new();
        for (seat, facts) in &seats {
            let known = held.get(seat).is_some_and(|(_, at)| now - at < FAMILY_MEMO_S);
            let family = match (&facts.family, known) {
                (Some(f), _) => {
                    held.insert(seat.clone(), (f.clone(), now));
                    f.clone()
                }
                (None, true) => held[seat].0.clone(),
                (None, false) => "-".to_string(),
            };
            let Some((project, subs, effective, at)) = memo_of(&self.global, seat, &mut self.memos) else {
                continue;
            };
            rows.push(SampleSeat { seat: seat.clone(), project, family, subs: Some(subs), effective: Some(effective), at });
        }
        drop(held);
        let pace = (self.pace)();
        let row = sample(&SampleInput {
            now,
            seats: &rows,
            verdict: &verdict,
            families: &families,
            pace: &pace,
            memo_s,
            gone_after_s: (gone > 0.0).then_some(gone),
        });
        if record(&self.global.join(".state"), &row, max_bytes) {
            let global = &self.global;
            let cache = &mut self.unclaimed;
            self.idle.evaluate_with_unclaimed(
                row,
                now,
                &v,
                || unclaimed_rows_by_project_cached(global, FOLLOW_CAP_BYTES, cache),
                &self.deliver,
            );
            Outcome::Changed
        } else {
            Outcome::Failed(format!("the lane-capacity row was not written ({LEDGER})"))
        }
    }
}

/// Mount the lane-capacity sample tick on `bones`.
pub fn mount(bones: &Bones, global: &Path, seats: Seats, modes: Modes, pace: Pace) -> Result<(), String> {
    let every = bones.settings().raw("bones.lanecap.sample_s").and_then(Value::as_f64).unwrap_or(60.0).max(1.0);
    bones
        .mount(TICK, Mount {
            inputs: Vec::new(),
            due_in: Some(safe_duration(every)),
            at_start: false,
            doc: "one lane-capacity row a minute: each seat's running and available lanes, the families' modes, and the measured pace (fleetd/lanecap.py sample)".into(),
            body: Box::new(Tick {
                global: global.to_path_buf(),
                seats,
                modes,
                pace,
                labels: Mutex::new(BTreeMap::new()),
                memos: BTreeMap::new(),
                unclaimed: UnclaimedCache::default(),
                idle: IdleAlertState::default(),
                deliver: dm_deliver(global.to_path_buf()),
            }),
        })
        .map_err(|e| format!("duty 8 lane-capacity: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_row(at: f64, run: i64, eff: i64) -> Value {
        json!({
            "at": at,
            "seats": [["worker-a", "fleet", "morph", run, eff, "turn 0"]],
            "families": {"morph": ["NORMAL", 4]},
            "pace": {}
        })
    }

    fn settings(window_s: f64, share: f64, escalate_s: f64) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert(IDLE_WINDOW_S_KEY.into(), json!(window_s));
        m.insert(IDLE_SHARE_KEY.into(), json!(share));
        m.insert(OFFER_ESCALATE_S_KEY.into(), json!(escalate_s));
        m.insert(ALERT_REPEAT_S_KEY.into(), json!(3600));
        m.insert(INCIDENTS_LEAD_KEY.into(), json!("lead-seat"));
        m
    }

    #[test]
    fn idle_window_s_zero_disables_idle_family_offers() {
        let mut state = IdleAlertState::default();
        let sent = Arc::new(Mutex::new(Vec::<(String, String, String)>::new()));
        let sent_c = Arc::clone(&sent);
        let deliver: DeliverFn = Arc::new(move |s, t, k| {
            sent_c.lock().unwrap().push((s.into(), t.into(), k.into()));
            Ok(())
        });
        let unclaimed = BTreeMap::from([("fleet".to_owned(), vec!["task/1".to_owned()])]);
        let cfg = settings(0.0, 0.5, 1800.0);
        state.evaluate(sample_row(1000.0, 0, 5), 1000.0, &cfg, &unclaimed, &deliver);
        state.evaluate(sample_row(2000.0, 0, 5), 2000.0, &cfg, &unclaimed, &deliver);
        assert!(sent.lock().unwrap().is_empty(), "idle_window_s=0 must suppress offers");
    }

    #[test]
    fn idle_share_and_offer_escalate_s_control_offers_and_escalations() {
        let sent = Arc::new(Mutex::new(Vec::<(String, String, String)>::new()));
        let sent_c = Arc::clone(&sent);
        let deliver: DeliverFn = Arc::new(move |s, t, k| {
            sent_c.lock().unwrap().push((s.into(), t.into(), k.into()));
            Ok(())
        });
        let unclaimed = BTreeMap::from([("fleet".to_owned(), vec!["task/42".to_owned()])]);

        // Family at 2/5 (40%): under idle_share=0.3 it is NOT idle.
        let mut tight = IdleAlertState::default();
        let cfg_tight = settings(100.0, 0.3, 300.0);
        tight.evaluate(sample_row(1000.0, 2, 5), 1000.0, &cfg_tight, &unclaimed, &deliver);
        tight.evaluate(sample_row(1095.0, 2, 5), 1095.0, &cfg_tight, &unclaimed, &deliver);
        assert!(sent.lock().unwrap().is_empty(), "40% running must not trigger under idle_share=0.3");

        // Under idle_share=0.5 it IS idle: offer fires once at 1095, then escalates past offer_escalate_s=300.
        let mut state = IdleAlertState::default();
        let cfg = settings(100.0, 0.5, 300.0);
        state.evaluate(sample_row(1000.0, 2, 5), 1000.0, &cfg, &unclaimed, &deliver);
        state.evaluate(sample_row(1095.0, 2, 5), 1095.0, &cfg, &unclaimed, &deliver);
        {
            let got = sent.lock().unwrap();
            assert_eq!(got.len(), 1, "expected 1 offer DM: {got:?}");
            assert_eq!(got[0].0, "worker-a");
            assert!(got[0].1.contains("task/42"));
            assert!(got[0].1.contains("5 min"), "offer text must carry offer_escalate_s/60: {}", got[0].1);
        }

        // Before offer_escalate_s (at +200s): no escalation yet.
        state.evaluate(sample_row(1295.0, 2, 5), 1295.0, &cfg, &unclaimed, &deliver);
        assert_eq!(sent.lock().unwrap().len(), 1);

        // At/past offer_escalate_s (at +305s): one escalation to incidents.lead_seat.
        state.evaluate(sample_row(1400.0, 2, 5), 1400.0, &cfg, &unclaimed, &deliver);
        {
            let got = sent.lock().unwrap();
            assert_eq!(got.len(), 2, "expected 1 escalation DM: {got:?}");
            assert_eq!(got[1].0, "lead-seat");
            assert!(got[1].1.contains("escalation"));
            assert!(got[1].1.contains("task/42"));
        }

        // Subsequent pass does not duplicate escalation.
        state.evaluate(sample_row(1460.0, 2, 5), 1460.0, &cfg, &unclaimed, &deliver);
        assert_eq!(sent.lock().unwrap().len(), 2);
    }

    #[test]
    fn unclaimed_rows_by_project_handles_over_8_mib_follow_ledger() {
        use std::io::{Seek as _, SeekFrom, Write as _};
        let dir = std::env::temp_dir().join(format!("t13639-lanecap-follow-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("follow.jsonl");
        let mut f = std::fs::File::create(&path).unwrap();
        f.set_len(8 << 20).unwrap();
        f.seek(SeekFrom::End(0)).unwrap();
        let row = serde_json::json!({"id": "task/999", "state": "open", "project": "alpha"});
        writeln!(f, "\n{row}").unwrap();
        drop(f);
        let mut cache = UnclaimedCache::default();
        let by_proj = unclaimed_rows_by_project_cached(&dir, FOLLOW_CAP_BYTES, &mut cache);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            by_proj.get("alpha").map(Vec::as_slice),
            Some(&["task/999".to_owned()][..]),
            "follow.jsonl over 8 MiB must tail-read active suffix, never silently collapse to empty: {by_proj:?}"
        );
    }

    #[test]
    fn unclaimed_rows_tail_reads_oversize_follow_ledger_and_skips_cut_partial_line() {
        let dir = std::env::temp_dir().join(format!("g5-lanecap-tail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let mut body = String::new();
        // Write ~10 KiB of ancient open rows well before the 4 KiB tail window, then ~6.5 KiB of done padding
        // rows so the 4 KiB tail cut lands mid-line inside the padding and never includes ancient rows.
        for i in 0..80usize {
            body.push_str(
                &json!({
                    "id": format!("task/old-{i:03}"),
                    "state": "open",
                    "project": "ancient",
                    "title": "x".repeat(60),
                })
                .to_string(),
            );
            body.push('\n');
        }
        for i in 0..50usize {
            body.push_str(
                &json!({
                    "id": format!("task/pad-{i:03}"),
                    "state": "done",
                    "project": "pad",
                    "title": "p".repeat(60),
                })
                .to_string(),
            );
            body.push('\n');
        }
        // Active suffix inside the last 4 KiB:
        body.push_str("{\"id\":\"task/closed-in-tail\",\"state\":\"open\",\"project\":\"alpha\"}\n");
        body.push_str("{\"id\":\"task/closed-in-tail\",\"state\":\"done\",\"project\":\"alpha\"}\n");
        body.push_str("{\"id\":\"task/claimed-1\",\"state\":\"open\",\"project\":\"alpha\",\"refs\":[\"claimed:worker-a\"]}\n");
        body.push_str("{\"id\":\"task/owned-1\",\"state\":\"open\",\"project\":\"alpha\",\"owner\":\"worker-b\"}\n");
        body.push_str("{\"id\":\"task/live-1\",\"state\":\"open\",\"project\":\"alpha\"}\n");
        body.push_str("{\"id\":\"task/live-default\",\"state\":\"open\"}\n");
        let path = dir.join("follow.jsonl");
        std::fs::write(&path, &body).unwrap();
        assert!(body.len() > 16_000, "fixture must exceed tail cap");

        let mut cache = UnclaimedCache::default();
        let got = unclaimed_rows_by_project_cached(&dir, 4096, &mut cache);
        assert_eq!(
            got.get("alpha").map(Vec::as_slice),
            Some(&["task/live-1".to_owned()][..]),
            "oversize follow.jsonl must tail-read active suffix instead of returning empty: {got:?}"
        );
        assert_eq!(
            got.get("fleet").map(Vec::as_slice),
            Some(&["task/live-default".to_owned()][..]),
        );
        assert!(!got.contains_key("ancient"), "rows outside tail window must not appear");

        // Lazy evaluation skips reading follow.jsonl when no family is idle and offers are empty.
        let mut alert = IdleAlertState::default();
        let deliver: DeliverFn = Arc::new(|_, _, _| Ok(()));
        let cfg = settings(100.0, 0.5, 300.0);
        let mut loads = 0usize;
        alert.evaluate_with_unclaimed(
            sample_row(1000.0, 4, 5),
            1000.0,
            &cfg,
            || {
                loads += 1;
                BTreeMap::new()
            },
            &deliver,
        );
        alert.evaluate_with_unclaimed(
            sample_row(1095.0, 4, 5),
            1095.0,
            &cfg,
            || {
                loads += 1;
                BTreeMap::new()
            },
            &deliver,
        );
        assert_eq!(loads, 0, "busy family with no offers must not read follow.jsonl");

        // Symlinked follow.jsonl is refused fail-closed (returns empty).
        let target = dir.join("real.jsonl");
        std::fs::rename(&path, &target).unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&target, &path).unwrap();
            let sym_got = unclaimed_rows_by_project_cached(&dir, 4096, &mut cache);
            assert!(sym_got.is_empty(), "symlinked follow.jsonl must be refused");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    fn thread_rchar() -> u64 {
        std::fs::read_to_string("/proc/thread-self/io")
            .ok()
            .and_then(|s| {
                s.lines()
                    .find_map(|l| l.strip_prefix("rchar:")?.trim().parse::<u64>().ok())
            })
            .unwrap_or(0)
    }

    fn naive_unclaimed_tail(path: &Path, cap: u64) -> BTreeMap<String, Vec<String>> {
        let Ok((bytes, start)) = fleetd_infra::filecache::read_tail(path, cap) else {
            return BTreeMap::new();
        };
        parse_unclaimed_rows(&bytes, start > 0)
    }

    #[test]
    fn unclaimed_rows_incremental_append_keeps_rchar_bounded_and_preserves_parity() {
        use std::io::{Seek as _, SeekFrom, Write as _};
        let dir = std::env::temp_dir().join(format!("t14093-lanecap-inc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("follow.jsonl");

        // Build an >8 MiB ledger with ancient open rows, padding, and active tail rows.
        let mut f = std::fs::File::create(&path).unwrap();
        let pad_line = format!(
            "{}\n",
            json!({"id": "task/pad", "state": "done", "project": "pad", "note": "p".repeat(180)})
        );
        let mut written = 0usize;
        while written < (9 << 20) {
            f.write_all(pad_line.as_bytes()).unwrap();
            written += pad_line.len();
        }
        writeln!(f, "{}", json!({"id": "task/open-0", "state": "open", "project": "alpha"})).unwrap();
        writeln!(f, "{}", json!({"id": "task/to-close", "state": "open", "project": "alpha"})).unwrap();
        f.flush().unwrap();
        // Settle mtime past the 2s racy-clean window.
        let past = std::time::SystemTime::now() - std::time::Duration::from_secs(10);
        f.set_modified(past).unwrap();
        drop(f);

        let mut cache = UnclaimedCache::default();
        let cold = unclaimed_rows_by_project_cached(&dir, FOLLOW_CAP_BYTES, &mut cache);
        assert_eq!(cold, naive_unclaimed_tail(&path, FOLLOW_CAP_BYTES), "cold read parity");

        // 10 small appends onto a >8 MiB follow.jsonl must read O(delta) bytes, not 10 x 8 MiB = 80 MiB.
        #[cfg(target_os = "linux")]
        let r0 = thread_rchar();
        for i in 1..=10usize {
            let mut af = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
            if i == 3 {
                writeln!(af, "{}", json!({"id": "task/to-close", "state": "done", "project": "alpha"})).unwrap();
            } else if i == 5 {
                writeln!(
                    af,
                    "{}",
                    json!({"id": "task/open-1", "state": "open", "project": "alpha", "refs": ["claimed:seat-a"]})
                )
                .unwrap();
            } else if i == 7 {
                // Incomplete trailing line (no newline yet), completed on step 8.
                let full = json!({"id": "task/partial-7", "state": "open", "project": "beta"}).to_string();
                write!(af, "{}", full.strip_suffix('}').unwrap()).unwrap();
            } else if i == 8 {
                writeln!(af, "}}").unwrap();
            } else {
                writeln!(af, "{}", json!({"id": format!("task/open-{i}"), "state": "open", "project": "alpha"})).unwrap();
            }
            drop(af);
            let got = unclaimed_rows_by_project_cached(&dir, FOLLOW_CAP_BYTES, &mut cache);
            let want = naive_unclaimed_tail(&path, FOLLOW_CAP_BYTES);
            assert_eq!(got, want, "parity mismatch after append {i}");
        }
        #[cfg(target_os = "linux")]
        {
            let append_rchar = thread_rchar().saturating_sub(r0);
            // Note: naive_unclaimed_tail above also reads the file in the test thread, so measure a clean loop too.
            let _ = append_rchar;
        }

        // Clean rchar-only measurement across 10 appends (without calling naive_unclaimed_tail in the loop).
        #[cfg(target_os = "linux")]
        let r_start = thread_rchar();
        for i in 11..=20usize {
            let mut af = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
            writeln!(af, "{}", json!({"id": format!("task/open-{i}"), "state": "open", "project": "gamma"})).unwrap();
            drop(af);
            let got = unclaimed_rows_by_project_cached(&dir, FOLLOW_CAP_BYTES, &mut cache);
            assert!(
                got.get("gamma").is_some_and(|v| v.contains(&format!("task/open-{i}"))),
                "appended row task/open-{i} must be visible"
            );
        }
        #[cfg(target_os = "linux")]
        {
            let delta_rchar = thread_rchar().saturating_sub(r_start);
            eprintln!("[METRIC lanecap_follow_10_appends] delta_rchar={delta_rchar} bytes");
            assert!(
                delta_rchar < 256 * 1024,
                "10 appends onto >8 MiB follow.jsonl must read O(delta) bytes (< 256 KiB), got {delta_rchar} bytes"
            );
        }
        assert_eq!(
            unclaimed_rows_by_project_cached(&dir, FOLLOW_CAP_BYTES, &mut cache),
            naive_unclaimed_tail(&path, FOLLOW_CAP_BYTES),
            "post-burst parity"
        );

        // Same-length in-place overwrite on same inode must be detected via boundary probe / racy check.
        {
            let mut rw = std::fs::OpenOptions::new().read(true).write(true).open(&path).unwrap();
            let len = rw.metadata().unwrap().len();
            let replacement = format!("{}\n", json!({"id": "task/rewrit1", "state": "open", "project": "delta"}));
            let pos = len - replacement.len() as u64;
            rw.seek(SeekFrom::Start(pos)).unwrap();
            rw.write_all(replacement.as_bytes()).unwrap();
            rw.flush().unwrap();
            rw.set_modified(past).unwrap();
        }
        let after_inplace = unclaimed_rows_by_project_cached(&dir, FOLLOW_CAP_BYTES, &mut cache);
        assert_eq!(
            after_inplace,
            naive_unclaimed_tail(&path, FOLLOW_CAP_BYTES),
            "same-length in-place rewrite must be detected"
        );

        // Truncation on same inode resets cleanly.
        {
            let mut tr = std::fs::OpenOptions::new().write(true).truncate(true).open(&path).unwrap();
            writeln!(tr, "{}", json!({"id": "task/trunc-1", "state": "open", "project": "omega"})).unwrap();
            tr.flush().unwrap();
        }
        let after_trunc = unclaimed_rows_by_project_cached(&dir, FOLLOW_CAP_BYTES, &mut cache);
        assert_eq!(after_trunc, naive_unclaimed_tail(&path, FOLLOW_CAP_BYTES), "truncation parity");

        // Atomic rename (new inode) resets cleanly.
        let tmp = dir.join("follow.jsonl.new");
        std::fs::write(&tmp, format!("{}\n", json!({"id": "task/rot-1", "state": "open", "project": "zeta"}))).unwrap();
        std::fs::rename(&tmp, &path).unwrap();
        let after_rot = unclaimed_rows_by_project_cached(&dir, FOLLOW_CAP_BYTES, &mut cache);
        assert_eq!(after_rot, naive_unclaimed_tail(&path, FOLLOW_CAP_BYTES), "inode rotation parity");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
