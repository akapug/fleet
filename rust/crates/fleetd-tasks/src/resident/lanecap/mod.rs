//!   tick `lane-capacity`  every `bones.lanecap.sample_s`: each seat's places (`SeatPlaces`, the planner's memo reader; fresh counts lanes, a stale one
//!   is UNKNOWN, a gone one is left out), each seat's family from duty 2's register, the capacity
//!   modes, the seat verdicts (the turn bit) and the plan controller's measured share, as one row
//!   appended to `<global>/.state/lane-capacity.jsonl` (the ring trims past
//!   `bones.lanecap.max_bytes`). The alert beside it is duty 5's (`lane_passes::idle_families`).
//!
//! The row builder and the ring are duty 5's (`fleetd_bones::lanecap_sample`, tested there); this module is only the tick
//! and the memo adapter that feeds it. An input that does not read FAILS the pass (nothing is appended), never a row of
//! zeros: a ledger row of empty counts would read as "no lanes run" and is worse than no row.

use super::offer::{self, Rules, RowMap, Stance};
use super::{safe_duration, values_arc};
use crate::custodyserve::ordered_refs;
use crate::record::rank_key;
use crate::settings::Settings;
use fleetd_bones::clock::{Body, Ctx, Mount, Outcome};
use fleetd_bones::lane_passes::{idle_families, lanecap_offer_text, lanecap_standing_text, offer_sig, LaneCapOffer};
use fleetd_bones::lanecap_sample::{record, sample, SampleInput, SampleSeat, LEDGER};
use fleetd_bones::Bones;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub const TICK: &str = "timer:kernel:tick:lane-capacity";
const IDLE_WINDOW_S_KEY: &str = "bones.lanecap.idle_window_s";
const IDLE_SHARE_KEY: &str = "bones.lanecap.idle_share";
const OFFER_ESCALATE_S_KEY: &str = "bones.lanecap.offer_escalate_s";
const ALERT_REPEAT_S_KEY: &str = "bones.lanecap.alert_repeat_s";
const HEADROOM_RAISE_SHARE_KEY: &str = "planpace.headroom_raise_share";
const INCIDENTS_LEAD_KEY: &str = "incidents.lead_seat";
const STANDING_WORK_KEY: &str = "bones.lanecap.standing_work";
/// A family drawing at these capacity modes is offered rows, never standing work.
const STANDING_SKIP_MODES: [&str; 2] = ["SIP", "EMPTY"];
const DEFAULT_IDLE_WINDOW_S: f64 = 900.0;
const DEFAULT_IDLE_SHARE: f64 = 0.5;
const DEFAULT_OFFER_ESCALATE_S: f64 = 1800.0;
const DEFAULT_ALERT_REPEAT_S: f64 = 3600.0;
const FOLLOW_CAP_BYTES: u64 = 8 << 20;
const FOLLOW_PROBE_BYTES: usize = 128;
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
    /// The seats told to finish first this turn (`finish_first`): no row is offered to them.
    finishing: BTreeSet<String>,
    /// The seats told their standing work in this idle spell.
    standing_said: BTreeSet<String>,
    /// Each seat's recorded role, as the last tick read the register.
    roles: BTreeMap<String, String>,
    /// Seat records directory (`<global>/fleetd-front/seats`) queried via `offer::seat_held_out_why` for queued fresh starts.
    records_dir: Option<PathBuf>,
}

/// One registered seat as the sample reads it, from duty 2: its state verdict (the turn bit) and its record's family
/// and role.
pub struct SeatFacts {
    pub verdict: Result<String, String>,
    pub family: Option<String>,
    pub role: Option<String>,
}
/// One seat's places as the sample counts them (fleetd-planner `reading::lane_places`).
pub struct SeatPlaces {
    pub project: String,
    /// The places its helpers take; a helper that only waits takes none.
    pub taken: i64,
    pub effective: i64,
    /// When its memo was written.
    pub at: f64,
    /// Told to finish first: no row is offered to it.
    pub finishing: bool,
}
/// Every asked seat's places in one tick; a seat with no memo that reads is absent (left out of the row), and Err
/// fails the pass without appending (e.g. unread planner settings).
pub type Places = Arc<dyn Fn(&[String]) -> Result<BTreeMap<String, SeatPlaces>, String> + Send + Sync>;
/// Every registered seat's facts; Err: the register did not read.
pub type Seats = Arc<dyn Fn() -> Result<BTreeMap<String, SeatFacts>, String> + Send + Sync>;
/// The capacity modes' rows in their own order, `(key, mode, lanes)`; Err: the modes did not read.
pub type Modes = Arc<dyn Fn(f64) -> Result<Vec<(String, String, Option<i64>)>, String> + Send + Sync>;
/// `{seat: measured per-minute share}`; empty when nothing was measured this minute.
pub type Pace = Arc<dyn Fn() -> BTreeMap<String, f64> + Send + Sync>;

const FAMILY_MEMO_S: f64 = 600.0;

struct Tick {
    global: PathBuf,
    seats: Seats,
    places: Places,
    modes: Modes,
    pace: Pace,
    labels: Mutex<BTreeMap<String, (String, f64)>>,
    unclaimed: UnclaimedCache,
    ask_pattern: offer::AskPattern,
    idle: IdleAlertState,
    deliver: DeliverFn,
}

fn num(v: &Value, fallback: f64) -> f64 { v.as_f64().unwrap_or(fallback) }

fn dm_deliver(global: PathBuf) -> DeliverFn {
    Arc::new(move |seat: &str, text: &str, key: &str| {
        let store = fleetd_chat::store::resolve_chat_store(&global, None);
        if !store.chat_dir.is_dir() {
            return Ok(());
        }
        let room = store
            .resolve_dm_target(&fleetd_chat::store::dm_room(seat))
            .map_err(|e| e.to_string())?;
        let seed = fleetd_chat::agreement::load_machine_seed(&store)
            .ok()
            .flatten();
        let addressed = fleetd_chat::store::address_dm_text(seat, text);
        fleetd_chat::post::machine_row(&store, &room, OFFER_SENDER, &addressed, seed.as_ref(), Some(key))
            .map(|_| ())
            .map_err(|e| e.to_string())
    })
}

/// The fields the refill's order reads ([`ordered_refs`]).
const ORDER_FIELDS: [&str; 6] = ["id", "labels", "origin", "p0_because", "priority", "ts"];

/// Compact parsed record from one `follow.jsonl` line: only the fields needed for unclaimed-row indexing.
#[derive(Clone, Debug)]
struct FollowRow {
    id: String,
    unclaimed_project: Option<String>,
    /// An unclaimed row's fields the offer's rules read ([`offer::Rules`]), judged at each look: a date and a stand-down end
    /// by the clock, with no new line in the ledger.
    offered: Option<Arc<Map<String, Value>>>,
}

#[derive(Clone, Debug)]
struct FollowLine {
    start: u64,
    row: FollowRow,
}

type FollowStamp = fleetd_infra::filecache::FileStamp;

fn follow_stamp_settled(stamp: &FollowStamp) -> bool {
    stamp.settled()
}

/// Incremental sliding-window cache for unclaimed rows in `<global>/follow.jsonl`:
/// seeks from the prior line-boundary offset on appends (verifying a 128-byte boundary probe to catch
/// in-place rewrites) and resets cleanly on truncation, inode rotation, oversized appends, or probe mismatch.
#[derive(Default)]
struct UnclaimedCache {
    stamp: Option<FollowStamp>,
    /// Last read `(dev, ino)` kept even across concurrent appends (`!stable`) so the next look
    /// verifies head/tail probes and reads only the delta instead of re-reading `cap` (8 MiB).
    inode: Option<(u64, u64)>,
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
    let offered = unclaimed_project.is_some().then(|| {
        let mut row = obj.clone();
        row.retain(|key, _| offer::READ.contains(&key.as_str()) || ["comments", "refs"].contains(&key.as_str()) || ORDER_FIELDS.contains(&key.as_str()));
        row.insert("status".to_owned(), Value::from("open"));
        Arc::new(row)
    });
    Some(FollowRow { id, unclaimed_project, offered })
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

/// The unclaimed rows of each project, with what tells whether a seat may take one.
#[derive(Default)]
struct Offerable {
    by_project: BTreeMap<String, Vec<String>>,
    rows: RowMap,
    rules: Option<Rules>,
    order: Option<Settings>,
    /// The offer's rules did not read.
    unread: bool,
    global: Option<PathBuf>,
}

impl Offerable {
    /// The rows of `project` that `seat` may take, in the refill's order: a row the rules do not read is judged by nobody.
    fn takes(&self, project: &str, seat: &str, stance: &Stance) -> Vec<String> {
        let refused = |id: &String| {
            let (rules, row) = (self.rules.as_ref()?, self.rows.get(id)?);
            rules.refusal(seat, Some(stance), id, row)
        };
        let ids: Vec<String> = self.by_project.get(project).into_iter().flatten().filter(|id| refused(id).is_none()).cloned().collect();
        let Some(st) = self.order.as_ref() else { return ids };
        let keys: Vec<Value> = ids
            .iter()
            .filter_map(|id| self.rows.get(id))
            .map(|row| Value::Object(ORDER_FIELDS.iter().filter_map(|k| Some(((*k).to_owned(), row.get(*k)?.clone()))).collect()))
            .collect();
        let mut sorted = ordered_refs(keys.iter().collect(), st);
        // The lowest priority is offered only when this seat can take nothing above it.
        let last = st.priorities.len() as i64 - 1;
        let above = |row: &&Value| row.as_object().is_some_and(|row| rank_key(row, &st.priorities, &st.rank).0 < last);
        if sorted.first().is_some_and(above) {
            sorted.retain(above);
        }
        sorted.into_iter().filter_map(|row| Some(row.get("id")?.as_str()?.to_owned())).collect()
    }
}

/// The unclaimed rows an idle seat may be offered at `now`: a row the rules hold out waits on somebody.
fn offerable_rows_by_project(global: &Path, cap: u64, cache: &mut UnclaimedCache, now: f64, rules: Rules, order: Settings) -> Offerable {
    let rules = rules.with_global(global);
    let mut by_project = unclaimed_rows_by_project_cached(global, cap, cache);
    let mut rows = RowMap::new(); // the last line of a row holds
    for row in cache.lines.iter().map(|l| &l.row).chain(cache.trailing.as_ref().map(|(_, row)| row)) {
        match &row.offered {
            Some(fields) => rows.insert(row.id.clone(), Arc::clone(fields)),
            None => rows.remove(&row.id),
        };
    }
    let held = rules.held_out(&rows, now);
    for ids in by_project.values_mut() {
        ids.retain(|id| !held.contains(id));
    }
    by_project.retain(|_, ids| !ids.is_empty());
    Offerable { by_project, rows, rules: Some(rules), order: Some(order), unread: false, global: Some(global.to_path_buf()) }
}

/// Native rows alone, on purpose: the unclaimed routed rows belong to projects the owner paused and restarts
/// himself, and an offer would send idle seats to them.
///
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
        cache.lines = lines;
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
        if follow_stamp_settled(&pre_stamp) && cache.stamp == Some(pre_stamp) && cache.cap == cap {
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

        // Incremental / unsettled same-length probe fast path: same inode, unchanged or grown past prior
        // complete-line offset within `cap`, and the 128-byte head + tail boundary probes match verbatim.
        let can_probe = cache.inode == Some((cur_stamp.dev, cur_stamp.ino))
            && cache.cap == cap
            && file_len >= cache.offset
            && file_len - cache.offset <= cap
            && cache.offset >= cache.tail_probe.len() as u64
            && (cache.offset == 0 || !cache.tail_probe.is_empty());

        if can_probe {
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
                if file_len == cache.offset && cache.trailing.is_none() {
                    let stable = std::fs::symlink_metadata(&path)
                        .is_ok_and(|post| post.file_type().is_file() && FollowStamp::from_meta(&post) == cur_stamp);
                    cache.stamp = stable.then_some(cur_stamp);
                    return cache.by_project.clone();
                }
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
            inode: Some((cur_stamp.dev, cur_stamp.ino)),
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

/// The `seats.role_traits` rows as the setting resolves them, read once per look.
fn trait_rows(settings: &Map<String, Value>) -> Vec<String> {
    settings
        .get(fleetd_infra::role_traits::KEY)
        .and_then(Value::as_array)
        .map(|rows| rows.iter().filter_map(Value::as_str).map(str::to_owned).collect())
        .unwrap_or_default()
}

/// Whether `seat` takes the work fleet routes to it as offers: its `seats.role_traits` answer `offers` on, read through
/// the one resolver over the role its record names — the never-route-work mark `standing_for` and the idle offer share.
fn takes_offers(traits: &[String], seat: &str, role: Option<&str>) -> bool {
    fleetd_infra::role_traits::Traits::new(traits, seat, role).on(fleetd_infra::role_traits::OFFERS)
}

fn a_senior_role(role: Option<&str>) -> bool {
    role.is_some_and(|r| ["lead", "expert"].iter().any(|senior| r.trim().eq_ignore_ascii_case(senior)))
}

/// The standing briefs of `project`: each `bones.lanecap.standing_work` entry (shipped: none) whose glob matches and whose
/// brief names its fixed `MEASURE:`. None for a seat recorded as lead or expert, or whose role takes no offer
/// (`seats.role_traits`, trait offers).
fn standing_for(settings: &Map<String, Value>, seat: &str, role: Option<&str>, project: &str) -> Vec<String> {
    if a_senior_role(role)
        || settings.get(INCIDENTS_LEAD_KEY).and_then(Value::as_str).is_some_and(|lead| lead.trim() == seat)
        || !takes_offers(&trait_rows(settings), seat, role)
    {
        return Vec::new();
    }
    let words = |key: &str| -> Option<Vec<String>> {
        Some(settings.get(key)?.as_array()?.iter().filter_map(Value::as_str).map(str::to_owned).collect())
    };
    words(STANDING_WORK_KEY)
        .unwrap_or_default()
        .iter()
        .filter_map(|entry| {
            let (glob, brief) = entry.split_once('|')?;
            let brief = brief.trim();
            (fleetd_infra::glob::fnmatch_case(project, glob.trim()) && brief.contains("MEASURE:")).then(|| brief.to_owned())
        })
        .collect()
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
        self.evaluate_with_unclaimed(row, now, settings, || Offerable { by_project: unclaimed.clone(), ..Offerable::default() }, deliver);
    }

    fn evaluate_with_unclaimed(
        &mut self,
        row: Value,
        now: f64,
        settings: &Map<String, Value>,
        mut load_unclaimed: impl FnMut() -> Offerable,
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
        let traits = trait_rows(settings);

        // An idle spell ends when the seat is seen at its share of lanes again.
        for seat in row.get("seats").and_then(Value::as_array).into_iter().flatten() {
            let (name, run, eff) = (seat[0].as_str(), seat[3].as_f64(), seat[4].as_f64());
            if let (Some(name), Some(run), Some(eff)) = (name, run, eff) {
                if run >= share * eff {
                    self.standing_said.remove(name);
                }
            }
        }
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
        let mut loaded_unclaimed: Option<Offerable> = None;
        let mut seat_projects: BTreeMap<String, String> = BTreeMap::new();
        for (fam, got) in &idle {
            let spare = !got.mode.as_deref().is_some_and(|m| STANDING_SKIP_MODES.contains(&m));
            for (seat, project, _, _) in &got.seats {
                seat_projects.insert(seat.clone(), project.clone());
            }
            if got.seats.is_empty()
                || self.told.get(fam).is_some_and(|&prev| now - prev < repeat_s)
            {
                continue;
            }
            let unclaimed = loaded_unclaimed.get_or_insert_with(&mut load_unclaimed);
            let stance = Stance { family: Some(fam.clone()), pool: None, mode: got.mode.clone() };
            let bound_h = fleetd_seats::relaunchqueue::fresh_start_drain_h(settings);
            let draining = |seat: &str| {
                self.records_dir
                    .as_deref()
                    .is_some_and(|dir| offer::seat_held_out_why(dir, seat, now, bound_h).is_some())
            };
            let named: Vec<(&str, i64, i64, Vec<String>)> = got
                .seats
                .iter()
                .filter_map(|(seat, project, run, eff)| {
                    if self.finishing.contains(seat)
                        || draining(seat)
                        || a_senior_role(self.roles.get(seat).map(String::as_str))
                        || !takes_offers(&traits, seat, self.roles.get(seat).map(String::as_str))
                    {
                        return None;
                    }
                    let rows = unclaimed.takes(project, seat, &stance);
                    if !rows.is_empty() {
                        return Some((seat.as_str(), *run, *eff, rows));
                    }
                    // Optional work: said once an idle spell, outside the offers book, so no lead ever hears of it. Rules
                    // that did not read judged no row, so nothing says none waits.
                    if unclaimed.unread || !spare || (*run as f64) >= share * (*eff as f64) || self.standing_said.contains(seat) {
                        return None;
                    }
                    if unclaimed.global.as_deref().is_some_and(|g| crate::health::quiet(g, project, now)) {
                        return None;
                    }
                    let briefs = standing_for(settings, seat, self.roles.get(seat).map(String::as_str), project);
                    if briefs.is_empty() {
                        return None;
                    }
                    let text = lanecap_standing_text(&LaneCapOffer {
                        seat,
                        fam,
                        pct: got.pct,
                        mode: got.mode.as_deref(),
                        running: *run,
                        effective: *eff,
                        rows: &briefs,
                        window_s: window_s as u64,
                        escalate_s: escalate_s as u64,
                    });
                    if deliver(seat, &text, &format!("lanes-idle-standing/{fam}/{seat}/{}", now as u64)).is_ok() {
                        self.standing_said.insert(seat.clone());
                    }
                    None
                })
                .collect();
            if named.is_empty() {
                continue;
            }
            self.told.insert(fam.clone(), now);
            for (seat, running, effective, rows) in named {
                let sig = offer_sig(&rows);
                let key = (fam.clone(), seat.to_owned(), sig.clone());
                let entry = self.offers.entry(key).or_insert_with(|| OfferEntry {
                    at: now,
                    rows: rows.clone(),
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
                        rows: &rows,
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
        let unclaimed = &loaded_unclaimed.get_or_insert_with(&mut load_unclaimed).by_project;
        let all_unclaimed: BTreeSet<&str> = unclaimed
            .values()
            .flat_map(|v| v.iter().map(String::as_str))
            .collect();
        let bound_h = fleetd_seats::relaunchqueue::fresh_start_drain_h(settings);
        let mut keys: Vec<(String, String, String)> = self.offers.keys().cloned().collect();
        keys.sort_by(|a, b| self.offers[a].at.total_cmp(&self.offers[b].at));
        for key in keys {
            let (fam, seat, sig) = (&key.0, &key.1, &key.2);
            if self.records_dir.as_deref().is_some_and(|dir| offer::seat_held_out_why(dir, seat, now, bound_h).is_some())
                || a_senior_role(self.roles.get(seat).map(String::as_str))
                || !takes_offers(&traits, seat, self.roles.get(seat).map(String::as_str))
            {
                self.offers.remove(&key);
                continue;
            }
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
            // Escalated is what the lead holds: with no lead named, or a page that did not land, the next sweep tries again.
            if self.meta_told.contains(fam) {
                entry.escalated = true;
            } else if let Some(lead) = meta_lead {
                let text = escalate_text(seat, &still, fam, entry.at, now);
                let dm_key = format!("lanes-idle-escalate/{fam}/{seat}/{sig}/{lead}");
                if deliver(lead, &text, &dm_key).is_ok() {
                    self.meta_told.insert(fam.clone());
                    entry.escalated = true;
                }
            }
        }
        self.meta_told
            .retain(|fam| self.offers.keys().any(|(f, _, _)| f == fam));
    }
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
        let seats = match fleetd_bones::clock::note_spent("seat_facts", || (self.seats)()) {
            Ok(s) => s,
            Err(why) => return Outcome::Failed(format!("the seat register did not read: {why}")),
        };
        let families = match fleetd_bones::clock::note_spent("capacity_modes", || (self.modes)(now)) {
            Ok(f) => f,
            Err(why) => return Outcome::Failed(format!("the capacity modes did not read: {why}")),
        };
        let seat_names: Vec<String> = seats.keys().cloned().collect();
        let mut places = match fleetd_bones::clock::note_spent("seat_places", || (self.places)(&seat_names)) {
            Ok(p) => p,
            Err(why) => return Outcome::Failed(format!("the seat places did not read: {why}")),
        };
        self.idle.finishing.clear();
        self.idle.roles = seats.iter().filter_map(|(seat, f)| Some((seat.clone(), f.role.clone()?))).collect();
        let verdict = |seat: &str| seats.get(seat).and_then(|f| f.verdict.clone().ok());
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
            let Some(SeatPlaces { project, taken, effective, at, finishing }) = places.remove(seat) else { continue };
            if finishing {
                self.idle.finishing.insert(seat.clone());
            }
            rows.push(SampleSeat { seat: seat.clone(), project, family, subs: Some(taken), effective: Some(effective), at });
        }
        drop(held);
        let pace = fleetd_bones::clock::note_spent("pace_read", || (self.pace)());
        let offerable = fleetd_bones::clock::note_spent("offerable_rows", || {
            Rules::of(&v, (self.ask_pattern)().as_deref())
                .and_then(|rules| Ok((rules.with_global(&self.global), Settings::from_values(&v)?)))
                .map(|(rules, order)| offerable_rows_by_project(&self.global, FOLLOW_CAP_BYTES, &mut self.unclaimed, now, rules, order))
        });
        let waiting: Option<BTreeMap<String, i64>> = offerable
            .as_ref()
            .ok()
            .map(|o| o.by_project.iter().map(|(project, ids)| (project.clone(), ids.len() as i64)).collect());
        let row = sample(&SampleInput {
            now,
            seats: &rows,
            verdict: &verdict,
            families: &families,
            pace: &pace,
            memo_s,
            gone_after_s: (gone > 0.0).then_some(gone),
            waiting: waiting.as_ref(),
        });
        if record(&self.global.join(".state"), &row, max_bytes) {
            let global = &self.global;
            let cache = &mut self.unclaimed;
            let (ask_pattern, mut unread) = (&self.ask_pattern, None);
            let mut cached_offerable = Some(offerable);
            fleetd_bones::clock::note_spent("idle_alert", || {
                self.idle.evaluate_with_unclaimed(
                    row,
                    now,
                    &v,
                    || {
                        let next = cached_offerable.take().unwrap_or_else(|| {
                            Rules::of(&v, ask_pattern().as_deref())
                                .and_then(|rules| Ok((rules.with_global(global), Settings::from_values(&v)?)))
                                .map(|(rules, order)| offerable_rows_by_project(global, FOLLOW_CAP_BYTES, cache, now, rules, order))
                        });
                        match next {
                            Ok(got) => got,
                            Err(why) => {
                                unread = Some(why);
                                Offerable { unread: true, ..Offerable::default() }
                            }
                        }
                    },
                    &self.deliver,
                );
            });
            unread.map_or(Outcome::Changed, |why| Outcome::Failed(format!("no row was offered: the offer's rules did not read ({why})")))
        } else {
            Outcome::Failed(format!("the lane-capacity row was not written ({LEDGER})"))
        }
    }
}

/// Mount the lane-capacity sample tick on `bones`; its idle-lane offer is judged by [`offer::Rules`] over `ask_pattern`.
pub fn mount(bones: &Bones, global: &Path, seats: Seats, places: Places, modes: Modes, pace: Pace, ask_pattern: offer::AskPattern) -> Result<(), String> {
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
                places,
                modes,
                pace,
                labels: Mutex::new(BTreeMap::new()),
                unclaimed: UnclaimedCache::default(),
                ask_pattern,
                idle: IdleAlertState {
                    records_dir: Some(global.join("fleetd-front/seats")),
                    ..IdleAlertState::default()
                },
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

    fn working(at: f64, run: i64, mode: &str) -> Value {
        json!({
            "at": at,
            "seats": [["worker-a", "alpha", "claude", run, 8, "turn 1 + 1 subagent"]],
            "families": {"claude": [mode, 82]},
            "pace": {}
        })
    }

    fn standing_run(cfg: &Map<String, Value>, mode: &str, runs: &[(f64, i64)]) -> Vec<(String, String)> {
        let sent = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let sent_c = Arc::clone(&sent);
        let deliver: DeliverFn = Arc::new(move |s, t, _| {
            sent_c.lock().unwrap().push((s.into(), t.into()));
            Ok(())
        });
        let elsewhere = BTreeMap::from([("beta".to_owned(), vec!["task/24217".to_owned()])]);
        let mut state = IdleAlertState::default();
        state.roles.extend(cfg.get("test.role").and_then(Value::as_str).map(|r| ("worker-a".to_owned(), r.to_owned())));
        for &(at, run) in runs {
            state.evaluate(working(at, run, mode), at, cfg, &elsewhere, &deliver);
        }
        let got = sent.lock().unwrap().clone();
        got
    }

    // danger: reached-people: a seat nobody set standing work for is pushed onto it, or its lead is paged over optional work.
    #[test]
    fn standing_work_is_off_as_shipped_and_once_set_is_said_once_per_idle_spell_with_no_escalation() {
        let mut cfg = settings(100.0, 0.5, 300.0);
        // One sample every 50 s, as the tick takes them, far past offer_escalate_s.
        let idle = (0..21).map(|i| (1000.0 + 50.0 * f64::from(i), 2)).collect::<Vec<_>>();
        let got = standing_run(&cfg, "MIDDLE", &idle);
        assert!(got.is_empty(), "the shipped default gives nothing: {got:?}");

        cfg.insert("bones.lanecap.standing_work".into(), json!(["alpha|WORKFLOW w. MEASURE: m.", "alpha|no measure", "gamma*|MEASURE: not this project"]));
        let got = standing_run(&cfg, "MIDDLE", &idle);
        assert_eq!(got.iter().map(|g| g.0.as_str()).collect::<Vec<_>>(), ["worker-a"], "{got:?}");
        assert!(got[0].1.contains("WORKFLOW w. MEASURE: m.") && !got[0].1.contains("no measure") && !got[0].1.contains("gamma"), "{got:?}");

        // Busy again, then idle again: the next spell is told once more.
        let two = (0..21).map(|i| (1000.0 + 50.0 * f64::from(i), if (8..11).contains(&i) { 6 } else { 2 })).collect::<Vec<_>>();
        assert_eq!(standing_run(&cfg, "MIDDLE", &two).len(), 2);

        // Never a family the pace holds, a lead or an expert, the incidents lead, or a role that takes no offer.
        assert!(standing_run(&cfg, "SIP", &idle).is_empty());
        for (key, value) in [
            ("test.role", json!("lead")),
            ("test.role", json!("expert")),
            (INCIDENTS_LEAD_KEY, json!("worker-a")),
            (fleetd_infra::role_traits::KEY, json!(["seat:worker-a=offers:off"])),
        ] {
            let mut kept = cfg.clone();
            kept.insert(key.into(), value);
            let got = standing_run(&kept, "MIDDLE", &idle);
            assert!(got.is_empty(), "{key}: {got:?}");
        }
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

    /// The record a [`captured`] deliver fills: `(seat, text, key)` per DM asked of it.
    type Sent = Arc<Mutex<Vec<(String, String, String)>>>;

    /// A deliver that records every `(seat, text, key)` it is asked to send, and the record it fills.
    fn captured() -> (Sent, DeliverFn) {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let sent_c = Arc::clone(&sent);
        let deliver: DeliverFn = Arc::new(move |s, t, k| {
            sent_c.lock().unwrap().push((s.into(), t.into(), k.into()));
            Ok(())
        });
        (sent, deliver)
    }

    #[test]
    fn idle_window_s_zero_disables_idle_family_offers() {
        let mut state = IdleAlertState::default();
        let (sent, deliver) = captured();
        let unclaimed = BTreeMap::from([("fleet".to_owned(), vec!["task/1".to_owned()])]);
        let cfg = settings(0.0, 0.5, 1800.0);
        state.evaluate(sample_row(1000.0, 0, 5), 1000.0, &cfg, &unclaimed, &deliver);
        state.evaluate(sample_row(2000.0, 0, 5), 2000.0, &cfg, &unclaimed, &deliver);
        assert!(sent.lock().unwrap().is_empty(), "idle_window_s=0 must suppress offers");
    }

    #[test]
    fn idle_share_and_offer_escalate_s_control_offers_and_escalations() {
        let (sent, deliver) = captured();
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

    // danger: reached-people: without this test, the lanes-idle-offer DM reaches a seat marked takes-no-work
    // (seats.role_traits offers:off) — an offer of work fleet never routes to it.
    #[test]
    fn an_idle_offer_never_reaches_a_seat_whose_traits_take_no_offers() {
        for (rows, role, offered) in [
            (vec!["seat:worker-a=offers:off"], None, false),
            (vec!["worker=offers:off"], Some("worker"), false),
            (vec!["seat:worker-a=offers:on"], None, true),
            (Vec::new(), None, true),
        ] {
            let (sent, deliver) = captured();
            let mut cfg = settings(100.0, 0.5, 300.0);
            if !rows.is_empty() {
                cfg.insert(fleetd_infra::role_traits::KEY.into(), json!(rows));
            }
            let unclaimed = BTreeMap::from([("fleet".to_owned(), vec!["task/42".to_owned()])]);
            let mut state = IdleAlertState::default();
            if let Some(role) = role {
                state.roles.insert("worker-a".to_owned(), role.to_owned());
            }
            state.evaluate(sample_row(1000.0, 2, 5), 1000.0, &cfg, &unclaimed, &deliver);
            state.evaluate(sample_row(1095.0, 2, 5), 1095.0, &cfg, &unclaimed, &deliver);
            let got = sent.lock().unwrap();
            assert_eq!(got.len(), usize::from(offered), "{rows:?} as {role:?}: {got:?}");
            if offered {
                assert_eq!(got[0].0, "worker-a");
                assert!(got[0].2.starts_with("lanes-idle-offer/"), "{got:?}");
            }
        }
    }

    // danger: stuck: an offer nobody took is marked escalated and no lead ever hears of it.
    #[test]
    fn an_escalation_with_no_lead_named_pages_the_lead_named_later_once() {
        let (tried, landed) = (Arc::new(Mutex::new(0usize)), Arc::new(Mutex::new(Vec::<String>::new())));
        let (tried_c, landed_c) = (Arc::clone(&tried), Arc::clone(&landed));
        let deliver: DeliverFn = Arc::new(move |s, t, _| {
            if s == "lead-seat" {
                let mut tried = tried_c.lock().unwrap();
                *tried += 1;
                if *tried == 1 {
                    return Err("chat down".into());
                }
                landed_c.lock().unwrap().push(t.into());
            }
            Ok(())
        });
        let unclaimed = BTreeMap::from([("fleet".to_owned(), vec!["task/42".to_owned()])]);
        let with_lead = settings(100.0, 0.5, 300.0);
        let mut no_lead = with_lead.clone();
        no_lead.remove(INCIDENTS_LEAD_KEY);
        let mut state = IdleAlertState::default();
        for at in [1000.0, 1095.0, 1400.0] {
            state.evaluate(sample_row(at, 2, 5), at, &no_lead, &unclaimed, &deliver);
        }
        assert_eq!(*tried.lock().unwrap(), 0, "no lead is named, so none is paged");
        for at in [1460.0, 1520.0, 1580.0, 1640.0] {
            state.evaluate(sample_row(at, 2, 5), at, &with_lead, &unclaimed, &deliver);
        }
        let landed = landed.lock().unwrap();
        assert_eq!((landed.len(), *tried.lock().unwrap()), (1, 2), "tried until one lands, then never again: {landed:?}");
        assert!(landed[0].contains("task/42"), "{landed:?}");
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
                Offerable::default()
            },
            &deliver,
        );
        alert.evaluate_with_unclaimed(
            sample_row(1095.0, 4, 5),
            1095.0,
            &cfg,
            || {
                loads += 1;
                Offerable::default()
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

    fn rules() -> Rules {
        Rules::of(&Map::new(), None).unwrap()
    }

    fn order() -> Settings {
        Settings::from_values(&Map::new()).unwrap()
    }

    /// A row that waits on somebody is no work for an idle seat. A stand-down ends by its own clock, not by a new line,
    /// so the held map is asked again at each look.
    #[test]
    fn a_row_waiting_on_somebody_is_never_offered_to_an_idle_seat() {
        let dir = std::env::temp_dir().join(format!("g5-lanecap-held-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let row = |id: &str, more: Value| {
            let mut row = json!({"id": id, "state": "open", "project": "alpha"});
            row.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
            row.to_string()
        };
        let down = |until: Value| json!({"standdown": {"by": "lead", "reason": "waits on the rollout", "until": until}});
        let lines = [
            row("task/free", json!({})),
            row("task/lifted", down(Value::Null)),
            row("task/lifted", json!({"standdown": null})),
            row("task/down", down(Value::Null)),
            row("task/down-till-2000", down(json!(2000.0))),
            row("task/unreadable-down", json!({"standdown": "yes"})),
            row("task/blocked", json!({"next": "BLOCKED: waiting on a node"})),
            row("task/operation", json!({"operation_blockers": [{"operation": "dispatch", "scope": {"task": "task/operation"}, "state": "blocked", "why": "waits on the rollout"}]})),
            row("task/placed-held", json!({"placed": {"state": "held", "why": "no seat fits"}})),
            row("task/dated", json!({"due": 433_000.0, "clock_move": {"because": "the customer answers then"}})),
            row("task/person", json!({"refs": ["owner-only"]})),
        ];
        std::fs::write(dir.join("follow.jsonl"), lines.join("\n") + "\n").unwrap();
        let mut cache = UnclaimedCache::default();
        let mut offered = |now: f64| offerable_rows_by_project(&dir, FOLLOW_CAP_BYTES, &mut cache, now, rules(), order()).by_project.remove("alpha").unwrap_or_default();
        assert_eq!(offered(1000.0), ["task/free", "task/lifted"]);
        assert_eq!(offered(2001.0), ["task/down-till-2000", "task/free", "task/lifted"], "its stand-down lapsed, with no new line");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // danger: reached-people: an idle seat wakes a large agent on a row another seat already proposed to close.
    #[test]
    fn a_row_with_a_standing_close_proposal_is_offered_to_nobody() {
        let dir = std::env::temp_dir().join(format!("g5-lanecap-closeprop-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let row = |id: &str, more: Value| {
            let mut row = json!({"id": id, "state": "open", "project": "alpha", "ts": 100.0});
            row.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
            row.to_string()
        };
        let lines = [
            row("task/free", json!({})),
            // The seen case: proposed by another seat, no answer since.
            row("task/proposed", json!({"ev": "close_proposal", "by": "seat-a",
                "close_proposal": {"project": "alpha", "by": "seat-a", "at": 100.0, "reason": "done"}})),
            // An answered proposal: another seat spoke on it after, so it stands no more.
            row("task/answered", json!({"ev": "comment", "by": "seat-b", "at": 200.0,
                "comments": [{"by": "seat-b", "at": 200.0, "text": "kept"}],
                "close_proposal": {"project": "alpha", "by": "seat-a", "at": 100.0}})),
            // An expired proposal: its hold lapsed, so it is work again.
            row("task/expired", json!({"ev": "close_proposal", "by": "seat-a",
                "close_proposal": {"project": "alpha", "by": "seat-a", "at": 100.0, "hold_until": 900.0}})),
            // A null field and a prose-only mention: the FIELD alone is a proposal; prose is nobody's.
            row("task/null", json!({"close_proposal": null})),
            row("task/prose", json!({"next": "close proposed by seat-a, waits for the lead"})),
        ];
        std::fs::write(dir.join("follow.jsonl"), lines.join("\n") + "\n").unwrap();
        let mut cache = UnclaimedCache::default();
        let offered = offerable_rows_by_project(&dir, FOLLOW_CAP_BYTES, &mut cache, 1000.0, rules(), order())
            .by_project
            .remove("alpha")
            .unwrap_or_default();
        assert_eq!(offered, ["task/answered", "task/expired", "task/free", "task/null", "task/prose"], "{offered:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // danger: reached-people: an expert seat opened for one question wakes a large agent over unclaimed build rows.
    #[test]
    fn an_expert_or_lead_seat_is_offered_no_row_and_an_ordinary_free_seat_still_is() {
        for (role, offered) in [("expert", false), ("lead", false), ("worker", true), ("", true), ("WORKER", true)] {
            let unclaimed = BTreeMap::from([("fleet".to_owned(), vec!["task/42".to_owned()])]);
            let (sent, deliver) = captured();
            let cfg = settings(100.0, 0.5, 300.0);
            let mut state = IdleAlertState::default();
            if !role.is_empty() {
                state.roles.insert("worker-a".to_owned(), role.to_owned());
            }
            state.evaluate(sample_row(1000.0, 2, 5), 1000.0, &cfg, &unclaimed, &deliver);
            state.evaluate(sample_row(1095.0, 2, 5), 1095.0, &cfg, &unclaimed, &deliver);
            let got = sent.lock().unwrap();
            assert_eq!(got.len(), usize::from(offered), "role {role:?}: {got:?}");
            if offered {
                assert_eq!(got[0].0, "worker-a");
                assert!(got[0].2.starts_with("lanes-idle-offer/"), "{got:?}");
            }
        }
    }

    #[test]
    fn offerable_rows_by_project_lifts_block_on_project_lead_unblocked() {
        let dir = std::env::temp_dir().join(format!("g5-lanecap-unblock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let repo = dir.join("repo-alpha");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(
            dir.join("registry.json"),
            json!({"version": 1, "projects": {"alpha": {"name": "alpha", "path": repo.to_string_lossy()}}}).to_string(),
        )
        .unwrap();
        std::fs::write(
            dir.join("registry-authored.json"),
            json!({"projects": {"alpha": {"path": repo.to_string_lossy(), "team": {"v": 1, "members": [{"seat": "alpha-lead", "family": "claude", "role": "lead"}], "shares": {"claude": 100}}}}}).to_string(),
        )
        .unwrap();
        let row = |id: &str, unblocker: &str| {
            json!({
                "id": id,
                "state": "open",
                "project": "alpha",
                "comments": [
                    {"by": "seat-a", "at": 100.0, "text": "BLOCKED: waits on v0.1.2"},
                    {"by": unblocker, "at": 200.0, "text": "UNBLOCKED: v0.1.2 is live"}
                ]
            })
            .to_string()
        };
        let lines = [
            row("task/lead-unblocked", "alpha-lead"),
            row("task/stranger-unblocked", "random-bystander"),
        ];
        std::fs::write(dir.join("follow.jsonl"), lines.join("\n") + "\n").unwrap();
        let mut cache = UnclaimedCache::default();
        let offered = offerable_rows_by_project(&dir, FOLLOW_CAP_BYTES, &mut cache, 1000.0, rules(), order())
            .by_project
            .remove("alpha")
            .unwrap_or_default();
        assert_eq!(
            offered,
            ["task/lead-unblocked"],
            "project lead UNBLOCKED: must lift block in lanecap offerable_rows_by_project while bystander stays blocked"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A row the placement door would refuse a seat is not offered to it: morph is no strong family. What it may take is
    /// named in the refill's order, so a high id of a high priority stands first and a P3 waits.
    #[test]
    fn a_seat_is_offered_no_row_its_family_may_not_take() {
        let dir = std::env::temp_dir().join(format!("g5-lanecap-refused-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let line = |id: &str, priority: &str, refs: Value| {
            json!({"id": id, "state": "open", "project": "fleet", "priority": priority, "refs": refs}).to_string()
        };
        let lines = [line("task/1", "P2", json!([])), line("task/2", "P0", json!(["needs:strong"])), line("task/3", "P3", json!([])), line("task/90", "P0", json!([]))];
        std::fs::write(dir.join("follow.jsonl"), lines.join("\n") + "\n").unwrap();
        let sent: Arc<Mutex<Vec<String>>> = Arc::default();
        let sink = Arc::clone(&sent);
        let deliver: DeliverFn = Arc::new(move |_, text, _| {
            sink.lock().unwrap().push(text.to_owned());
            Ok(())
        });
        let (mut state, mut cache) = (IdleAlertState::default(), UnclaimedCache::default());
        for now in [1000.0, 1095.0] {
            state.evaluate_with_unclaimed(sample_row(now, 1, 5), now, &settings(100.0, 0.5, 300.0),
                || offerable_rows_by_project(&dir, FOLLOW_CAP_BYTES, &mut cache, now, rules(), order()), &deliver);
        }
        let texts = sent.lock().unwrap().join("\n");
        assert!(texts.contains("claim door") && texts.contains("task/90, task/1.") && !texts.contains("task/2") && !texts.contains("task/3"), "{texts}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // danger: stuck: idle-lane offers refilling a seat keep its queued fresh start from ever draining to idle
    #[test]
    fn a_seat_draining_for_its_fresh_start_gets_no_idle_lane_offer_until_started_or_bound_elapses() {
        use fleetd_seats::relaunchqueue as queue;
        let dir = std::env::temp_dir().join(format!("g5-lanecap-fresh-drain-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let records = dir.join("fleetd-front/seats");
        std::fs::create_dir_all(&records).unwrap();
        let sent = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let sent_c = Arc::clone(&sent);
        let deliver: DeliverFn = Arc::new(move |s, t, _| {
            sent_c.lock().unwrap().push((s.into(), t.into()));
            Ok(())
        });
        let unclaimed = BTreeMap::from([("fleet".to_owned(), vec!["task/42".to_owned()])]);
        let cfg = settings(100.0, 0.5, 300.0);

        let mut doc = queue::record(
            "worker-a",
            &["worker-a".into(), "--why".into(), "memory bound: 25798 message nodes over 20000 (seat.devin_resume_max_nodes)".into()],
            "fleetd", "2026-12-24T11:26:00Z", "p", "", &BTreeMap::new(), false,
        );
        doc.insert(queue::QUEUED_AT.into(), json!(1000.0));
        queue::write(&records, "worker-a", &doc).unwrap();

        let mut state = IdleAlertState { records_dir: Some(records.clone()), ..IdleAlertState::default() };
        state.evaluate(sample_row(1000.0, 1, 5), 1000.0, &cfg, &unclaimed, &deliver);
        state.evaluate(sample_row(1095.0, 1, 5), 1095.0, &cfg, &unclaimed, &deliver);
        assert!(sent.lock().unwrap().is_empty(), "draining seat must receive no idle-lane offer: {:?}", sent.lock().unwrap());

        // Past the 4h bound without the start coming: pause ends and offer resumes.
        let past = 1000.0 + 4.0 * 3600.0 + 120.0;
        state.evaluate(sample_row(past - 95.0, 1, 5), past - 95.0, &cfg, &unclaimed, &deliver);
        state.evaluate(sample_row(past, 1, 5), past, &cfg, &unclaimed, &deliver);
        assert_eq!(sent.lock().unwrap().len(), 1, "expired bound must re-enable idle-lane offer: {:?}", sent.lock().unwrap());

        // Re-queue fresh inside bound, then remove queue (start completed): offer resumes.
        sent.lock().unwrap().clear();
        let mut state2 = IdleAlertState { records_dir: Some(records.clone()), ..IdleAlertState::default() };
        doc.insert(queue::QUEUED_AT.into(), json!(1000.0));
        queue::write(&records, "worker-a", &doc).unwrap();
        state2.evaluate(sample_row(1000.0, 1, 5), 1000.0, &cfg, &unclaimed, &deliver);
        state2.evaluate(sample_row(1095.0, 1, 5), 1095.0, &cfg, &unclaimed, &deliver);
        assert!(sent.lock().unwrap().is_empty());
        queue::remove(&records, "worker-a");
        state2.evaluate(sample_row(1100.0, 1, 5), 1100.0, &cfg, &unclaimed, &deliver);
        assert_eq!(sent.lock().unwrap().len(), 1, "after fresh start completes, offer is on again");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// danger: stuck: unsettled follow.jsonl with unchanged length falls through can_append and re-reads 8 MiB per lane-capacity call
    #[cfg(target_os = "linux")]
    #[test]
    fn unsettled_same_len_follow_uses_probe_instead_of_full_tail_reread() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("g5-lanecap-unsettled-probe-{}-{nanos}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("follow.jsonl");
        let pad = "x".repeat(900);
        let mut body = String::with_capacity(1_500_000);
        for i in 0..1400 {
            body.push_str(&json!({"id": format!("task/{i}"), "state": "done", "project": "fleet", "pad": pad}).to_string());
            body.push('\n');
        }
        body.push_str(&json!({"id": "task/9001", "state": "open", "project": "fleet", "priority": "P1"}).to_string());
        body.push('\n');
        std::fs::write(&path, &body).unwrap();

        let cap = 1 << 20; // 1 MiB tail cap
        let mut cache = UnclaimedCache::default();
        let first = unclaimed_rows_by_project_cached(&dir, cap, &mut cache);
        assert_eq!(first.get("fleet").map(Vec::as_slice), Some(&["task/9001".to_owned()][..]));

        // File is freshly written (unsettled, mtime < 1 s): 5 repeat reads with unchanged length
        // must verify the 128-byte head/tail probes (< 32 KiB total) instead of re-reading 5 x 1 MiB.
        let before = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for _ in 0..5 {
            let got = unclaimed_rows_by_project_cached(&dir, cap, &mut cache);
            assert_eq!(got, first);
        }
        let warm_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(before);
        assert!(
            warm_rchar < 32 * 1024,
            "5 unsettled same-len calls must probe (< 32 KiB), got {warm_rchar} B"
        );

        // Appending a new open row while still unsettled must read only O(delta) and see the new row.
        let before_app = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        {
            use std::io::Write as _;
            let mut f = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
            writeln!(f, "{}", json!({"id": "task/9002", "state": "open", "project": "fleet", "priority": "P1"})).unwrap();
        }
        let after_app = unclaimed_rows_by_project_cached(&dir, cap, &mut cache);
        let app_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(before_app);
        assert_eq!(
            after_app.get("fleet").map(Vec::as_slice),
            Some(&["task/9001".to_owned(), "task/9002".to_owned()][..])
        );
        assert!(app_rchar < 32 * 1024, "unsettled append must read only delta (< 32 KiB), got {app_rchar} B");

        // Same-length in-place tail rewrite must be caught by tail_probe mismatch.
        let mut raw = std::fs::read(&path).unwrap();
        let needle = b"\"state\":\"open\"";
        let pos = raw.windows(needle.len()).rposition(|w| w == needle).expect("tail state");
        raw[pos..pos + needle.len()].copy_from_slice(b"\"state\":\"done\"");
        std::fs::write(&path, &raw).unwrap();
        let after_rewrite = unclaimed_rows_by_project_cached(&dir, cap, &mut cache);
        assert_eq!(after_rewrite.get("fleet").map(Vec::as_slice), Some(&["task/9001".to_owned()][..]));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
