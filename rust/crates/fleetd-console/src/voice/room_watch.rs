//! Watching a room for the replies to one row.

use super::settings::FrontConfig;
use fleetd_chat::render::{truthy, Row};
use fleetd_chat::rows::{parse as parse_rows, read_checked};
use fleetd_chat::store::ChatStore;
use fleetd_chat::wait::WakePlane;
use fleetd_chat::wake::{PlaneSink, RoomWatch};
use serde_json::Value;
use std::collections::HashSet;
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Fallback check interval while waiting on `WakePlane` (used when OS inotify is unavailable).
pub(super) const WATCH_STEP: Duration = Duration::from_millis(120);

/// File stamp used to skip unchanged room files without reading.
type RoomStamp = fleetd_infra::filecache::FileStamp;

fn room_file_stamp(store: &ChatStore, room: &str) -> Option<RoomStamp> {
    let meta = std::fs::symlink_metadata(store.room_path(room)).ok()?;
    if !meta.is_file() {
        return None;
    }
    Some(fleetd_infra::filecache::FileStamp::from_meta(&meta))
}

// Do not mark a reply seen if it landed between the snapshot and the first stat.
fn observed_stamp(read: Option<(u64, u64, u64)>, stamp: Option<RoomStamp>) -> Option<RoomStamp> {
    stamp.filter(|s| read == Some((s.dev, s.ino, s.len)))
}

static VOICE_WATCH_WARNED: AtomicBool = AtomicBool::new(false);

/// Watch `room` until `cfg.wait_s` is over, and hand each reply to `forwarded_id` to `on_reply`, until that says no. Waits
/// until the stamp of the room's file changes, then reads only what was appended, and the whole room only when it was
/// rotated or cut.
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

    // Initial bounded check + record the file identity and byte end offset right after our forward.
    let initial = read_checked(store, room);
    for (rid, who, text) in match_replies_in_slice(initial.refs(), forwarded_id, &thread_ids, &seen_ids, owner_name, &cfg.seat, true) {
        if !rid.is_empty() {
            seen_ids.insert(rid.clone());
            thread_ids.extend([rid, who.to_lowercase()]);
        }
        if !on_reply(who, text) {
            return;
        }
    }
    let mut last_identity = initial.identity;
    let mut last_end = initial.ends.last().copied().unwrap_or(0);
    drop(initial);
    let mut last_stamp = observed_stamp(last_identity, room_file_stamp(store, room));

    loop {
        if closing.load(Ordering::SeqCst) || Instant::now() >= deadline {
            return;
        }
        // Stay parked until the room file stamp actually changes (no redundant full scans on idle wakeups).
        let token = wake.token();
        let next = notice.as_ref().map_or(deadline, |(at, _)| *at);
        let remaining = next.saturating_duration_since(Instant::now());
        let step = remaining.min(WATCH_STEP);
        let _woke = wake.changed(token, step);
        // Take a due notice before scanning, but give replies in that scan priority.
        let due = if Instant::now() >= next { notice.take() } else { None };
        let now_stamp = room_file_stamp(store, room);
        if now_stamp == last_stamp {
            if let Some((_, notify)) = due {
                notify();
            }
            continue;
        }
        last_stamp = now_stamp;

        let found = match (last_identity, now_stamp) {
            (Some((prev_dev, prev_ino, _)), Some(stamp))
                if stamp.dev == prev_dev && stamp.ino == prev_ino && stamp.len > last_end =>
            {
                let (dev, ino, len) = (stamp.dev, stamp.ino, stamp.len);
                match read_appended_rows(store, room, last_end, (dev, ino, len)) {
                    Ok((tail_rows, advanced_end)) => {
                        last_end = advanced_end;
                        last_identity = Some((dev, ino, len));
                        let refs: Vec<&Row> = tail_rows.iter().collect();
                        match_replies_in_slice(refs, forwarded_id, &thread_ids, &seen_ids, owner_name, &cfg.seat, false)
                    }
                    Err(_) => {
                        let checked = read_checked(store, room);
                        last_identity = checked.identity;
                        last_end = checked.ends.last().copied().unwrap_or(0);
                        match_replies_in_slice(checked.refs(), forwarded_id, &thread_ids, &seen_ids, owner_name, &cfg.seat, true)
                    }
                }
            }
            _ => {
                let checked = read_checked(store, room);
                last_identity = checked.identity;
                last_end = checked.ends.last().copied().unwrap_or(0);
                match_replies_in_slice(checked.refs(), forwarded_id, &thread_ids, &seen_ids, owner_name, &cfg.seat, true)
            }
        };

        for (rid, who, text) in found {
            if !rid.is_empty() {
                seen_ids.insert(rid.clone());
                thread_ids.extend([rid, who.to_lowercase()]);
            }
            if !on_reply(who, text) {
                return;
            }
        }
        if let Some((_, notify)) = due {
            notify();
        }
    }
}

/// Read only the bytes appended past `offset` in `room` and parse complete newline-delimited rows.
fn read_appended_rows(
    store: &ChatStore, room: &str, offset: u64, (dev, ino, len): (u64, u64, u64),
) -> std::io::Result<(Vec<Row>, u64)> {
    // fail-open-allow: Err propagates to watch_room_replies, which falls back to read_checked(store, room).
    let mut file = fleetd_infra::fs::open_no_follow(
        &store.room_path(room), std::fs::OpenOptions::new().read(true), true,
    )?;
    let meta = file.metadata()?;
    if !meta.is_file() || (meta.dev(), meta.ino()) != (dev, ino) || meta.len() < len {
        return Err(std::io::Error::other("room changed during tail read"));
    }
    file.seek(SeekFrom::Start(offset))?;
    let mut buf = Vec::new();
    file.take(len.saturating_sub(offset)).read_to_end(&mut buf)?;
    if buf.is_empty() {
        return Ok((Vec::new(), offset));
    }
    // Only advance past complete newline-terminated lines so a concurrent partial write is re-read cleanly.
    let Some(last_nl) = buf.iter().rposition(|&b| b == b'\n') else {
        return Ok((Vec::new(), offset));
    };
    let complete = &buf[..=last_nl];
    let parsed = parse_rows(complete);
    let new_end = offset.saturating_add(complete.len() as u64);
    Ok((parsed.rows, new_end))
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
fn match_replies_in_slice(
    rows: Vec<&Row>,
    forwarded_id: &str,
    thread_ids: &HashSet<String>,
    seen_ids: &HashSet<String>,
    owner_name: &str,
    front_seat: &str,
    require_after_forward: bool,
) -> Vec<(String, String, String)> {
    let mut seen_forward = !require_after_forward;
    let mut out = Vec::new();
    let mut local_thread = thread_ids.clone();
    for row in rows {
        let id = row.get("id").and_then(Value::as_str).unwrap_or("").trim();
        if require_after_forward && !seen_forward {
            if id == forwarded_id {
                seen_forward = true;
            }
            continue;
        }
        if id == forwarded_id || (!id.is_empty() && seen_ids.contains(id)) {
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
        if !id.is_empty() {
            local_thread.extend([id.to_owned(), from.to_lowercase()]);
        }
        out.push((id.to_owned(), from.to_owned(), cleaned));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reply_appended_before_first_stat_still_needs_reading() {
        let stamp = |dev: u64, ino: u64, len: u64| fleetd_infra::filecache::FileStamp {
            dev, ino, len, mtime: 0, mtime_nsec: 0, ctime: 0, ctime_nsec: 0,
        };
        let snapshot = Some((1, 2, 100));
        let unchanged = Some(stamp(1, 2, 100));
        let appended = Some(stamp(1, 2, 160));
        assert_eq!(observed_stamp(snapshot, unchanged), unchanged);
        assert_ne!(observed_stamp(snapshot, appended), appended);
        assert_eq!(observed_stamp(snapshot, Some(stamp(1, 3, 100))), None);
    }
}
