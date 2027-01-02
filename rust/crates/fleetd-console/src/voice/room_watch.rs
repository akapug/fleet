//! Watching a room for the replies to one row.

use super::settings::FrontConfig;
use crate::backing::whole_tail_lines;
use fleetd_chat::render::{truthy, Row};
use fleetd_chat::rows::{parse as parse_rows, read_checked_render};
use fleetd_chat::store::ChatStore;
use fleetd_chat::wait::WakePlane;
use fleetd_chat::wake::{PlaneSink, RoomWatch};
use serde_json::Value;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Fallback check interval while waiting on `WakePlane` (used when OS inotify is unavailable).
pub(super) const WATCH_STEP: Duration = Duration::from_millis(120);

const ROOM_FIRST_BYTES: u64 = 32 * 1024;
/// How much of a room's end a look-up reads: the busiest room is 35 MB, and there are hundreds.
const ROOM_TAIL_BYTES: u64 = 256 * 1024;

/// File stamp used to skip unchanged room files without reading.
type RoomStamp = fleetd_infra::filecache::FileStamp;

fn room_file_stamp(store: &ChatStore, room: &str) -> Option<RoomStamp> {
    let meta = std::fs::symlink_metadata(store.room_path(room)).ok()?;
    if !meta.is_file() {
        return None;
    }
    Some(fleetd_infra::filecache::FileStamp::from_meta(&meta))
}

static VOICE_WATCH_WARNED: AtomicBool = AtomicBool::new(false);

/// Watch `room` until `cfg.wait_s` is over, and hand each reply to `forwarded_id` to `on_reply`, until that says no. Waits
/// until the stamp of the room's file changes, then reads the room again: of a held one only what was appended.
#[allow(clippy::too_many_arguments)]
pub(super) fn watch_room_replies(
    store: &ChatStore,
    room: &str,
    forwarded_id: &str,
    owner_name: &str,
    cfg: &FrontConfig,
    closing: &AtomicBool,
    mut notice: Option<(Instant, impl FnOnce())>,
    mut on_reply: impl FnMut(String, String) -> bool,
) {
    let wake = Arc::new(WakePlane::new());
    let watch = RoomWatch::new(&store.chat_dir, Arc::new(PlaneSink(Arc::clone(&wake))));
    if watch.start() {
        VOICE_WATCH_WARNED.store(false, Ordering::Relaxed);
    } else if let Some(why) = watch.watch_why() {
        if !VOICE_WATCH_WARNED.swap(true, Ordering::Relaxed) {
            eprintln!("fleetd-console: voice-front room watch unavailable, falling back to polling: {why}");
        }
    }
    let mut deadline = Instant::now() + fleetd_infra::time::safe_duration_secs(cfg.wait_s);
    if let Some((at, _)) = &notice {
        deadline = deadline.max(*at + WATCH_STEP);
    }
    // The rows of the thread, and the names of those who answered him in it.
    let mut thread_ids: HashSet<String> = HashSet::from([forwarded_id.to_owned()]);
    let mut seen_ids: HashSet<String> = HashSet::from([forwarded_id.to_owned()]);

    let mut last_stamp = None;
    let mut first = true;
    loop {
        // The stamp is taken before the read: a reply that lands between the two is read at the next look.
        let (token, now_stamp) = (wake.token(), room_file_stamp(store, room));
        // Take a due notice before scanning, but give replies in that scan priority.
        let due = notice.take_if(|(at, _)| Instant::now() >= *at);
        if std::mem::take(&mut first) || now_stamp != last_stamp {
            last_stamp = now_stamp;
            for (rid, who, text) in match_replies(read_checked_render(store, room).refs(), forwarded_id, &thread_ids, &seen_ids, owner_name, &cfg.seat) {
                seen_ids.insert(rid.clone());
                thread_ids.extend([rid, who.to_lowercase()]);
                if !on_reply(who, text) {
                    return;
                }
            }
        }
        if let Some((_, notify)) = due {
            notify();
        }
        if closing.load(Ordering::SeqCst) || Instant::now() >= deadline {
            return;
        }
        // Stay parked until the room file stamp actually changes (no redundant full scans on idle wakeups).
        let next = notice.as_ref().map_or(deadline, |(at, _)| *at);
        let _woke = wake.changed(token, next.saturating_duration_since(Instant::now()).min(WATCH_STEP));
    }
}

/// Item (12): strip leading conversational tag prefixes (`[ACT]`, `[FYI]`, `[DONE]`, `[P0]`, etc.)
/// from a reply row while still rejecting pure hook/system/JSON noise.
pub(super) fn clean_reply_text(raw: &str) -> Option<String> {
    let mut s = raw.trim();
    if s.is_empty() || (s.starts_with('{') && s.ends_with('}')) {
        return None;
    }
    loop {
        if !s.starts_with('[') {
            break;
        }
        let Some(end) = s.find(']') else { break };
        let tag = s[1..end].trim().to_ascii_lowercase();
        if matches!(tag.as_str(), "hook" | "beacon" | "system" | "auto-wake" | "auto" | "debug")
            || tag.starts_with("hook ")
            || tag.starts_with("system ")
        {
            return None;
        }
        s = s[end + 1..].trim_start();
    }
    if s.is_empty() || (s.starts_with('{') && s.ends_with('}')) {
        None
    } else {
        Some(s.to_owned())
    }
}

/// Match all unseen conversational non-owner replies whose `reply_to` targets `forwarded_id`
/// (or a prior reply in the same thread, from one who answered him before: what others say under it is not for him). Strips leading `[ACT]` / `[FYI]` / `[DONE]` prefixes.
fn match_replies(
    rows: Vec<&Row>,
    forwarded_id: &str,
    thread_ids: &HashSet<String>,
    seen_ids: &HashSet<String>,
    owner_name: &str,
    front_seat: &str,
) -> Vec<(String, String, String)> {
    let mut out = Vec::new();
    let mut local_thread = thread_ids.clone();
    let id_of = |row: &Row| row.get("id").and_then(Value::as_str).unwrap_or("").trim().to_owned();
    for row in rows.into_iter().skip_while(|row| id_of(row) != forwarded_id) {
        let id = id_of(row);
        if id.is_empty() || seen_ids.contains(&id) {
            continue;
        }
        if truthy(row.get("ack")) || truthy(row.get("react")) {
            continue;
        }
        let reply_to = row.get("reply_to").and_then(Value::as_str).unwrap_or("").trim();
        if reply_to.is_empty() || !local_thread.contains(reply_to) {
            continue;
        }
        let from = row.get("from").and_then(Value::as_str).unwrap_or("").trim();
        let text = row.get("text").and_then(Value::as_str).unwrap_or("").trim();
        if from.is_empty()
            || text.is_empty()
            || from == fleetd_chat::pending::ASK_CLOSE
            || (!owner_name.is_empty() && from.eq_ignore_ascii_case(owner_name))
            || (!front_seat.is_empty() && from.eq_ignore_ascii_case(front_seat))
            || (reply_to != forwarded_id && !local_thread.contains(&from.to_lowercase()))
        {
            continue;
        }
        let Some(cleaned) = clean_reply_text(text) else {
            continue;
        };
        local_thread.extend([id.clone(), from.to_lowercase()]);
        out.push((id, from.to_owned(), cleaned));
    }
    out
}

/// The newest `keep` rows of a room, newest first, from its end alone: more of it is read only where the first look holds
/// fewer. Never held: a redaction rewrites a room, and a word taken out must be gone from the next look.
pub(crate) fn recent_rows(store: &ChatStore, room: &str, keep: usize) -> Vec<Row> {
    use std::io::{Read, Seek, SeekFrom};
    let read = |tail: u64| -> std::io::Result<(Vec<u8>, bool)> {
        let mut file = fleetd_infra::fs::open_no_follow(&store.room_path(room), std::fs::OpenOptions::new().read(true), true)?;
        let from = file.metadata()?.len().saturating_sub(tail);
        file.seek(SeekFrom::Start(from))?;
        let mut bytes = Vec::new();
        file.take(tail).read_to_end(&mut bytes)?;
        // A mid-file tail's torn first line goes by the one shared rule.
        let torn = bytes.len() - whole_tail_lines(&bytes, from > 0).len();
        bytes.drain(..torn);
        Ok((bytes, from > 0))
    };
    // fail-open-allow: a room that does not read is not searched; the others are
    let look = |tail: u64| read(tail).map_or((Vec::new(), false), |(bytes, cut)| (parse_rows(&bytes).refs().into_iter().rev().take(keep).cloned().collect(), cut));
    match look(ROOM_FIRST_BYTES) {
        (rows, true) if rows.len() < keep => look(ROOM_TAIL_BYTES).0,
        (rows, _) => rows,
    }
}
