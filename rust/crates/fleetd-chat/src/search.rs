//! `chat.search` (gen3 `fleetd/chatread/search.py`): stream live rooms for rows matching a
//! case-insensitive substring, bounded by `chat.search_max_rows`, `chat.search_max_hits`,
//! `chat.search_deadline_ms`, and `chat.read_budget_bytes`. Never discharges cursors.

use crate::read::{list_room_names, room_name_is_slug};
use crate::readop::{now_epoch, parse_ts_epoch};
use crate::render::{clip, cut_tail, day_stamp, field, launder, py_repr, Budget, Row};
use crate::search_cache::{evict, read_bounded_line, search_room_cached, CacheSearchOutcome};
use crate::settings::Settings;
use crate::store::{dm_room, slug, ChatStore, DM_PREFIX};
use serde_json::Value;
use std::fs::{File, OpenOptions};
use std::io::{BufReader, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::time::Instant;

pub fn search_since_secs(spec: &str, now: i64) -> Option<i64> {
    let s = spec.trim();
    if s.is_empty() { return None; }
    let lower = s.to_ascii_lowercase();
    let b = lower.as_bytes();
    if b.len() >= 2 {
        let mult = match b[b.len() - 1] { b's' => 1i64, b'm' => 60, b'h' => 3600, b'd' => 86_400, _ => 0 };
        if mult > 0 && b[..b.len() - 1].iter().all(u8::is_ascii_digit) {
            return lower[..b.len() - 1].parse::<i64>().ok().and_then(|n| n.checked_mul(mult));
        }
    }
    parse_ts_epoch(s).map(|stamp| now - stamp)
}

pub fn search_rooms(store: &ChatStore, room: Option<&str>) -> Vec<String> {
    let Some(room) = room.filter(|r| !r.is_empty()) else {
        return list_room_names(store, false).unwrap_or_default().into_iter().filter(|r| room_name_is_slug(r)).collect();
    };
    let canon = slug(room);
    if !canon.starts_with(DM_PREFIX) { return vec![room.to_string()]; }
    let keyed = dm_room(&canon[DM_PREFIX.len()..]);
    if keyed == canon { vec![canon] } else { vec![canon, keyed] }
}

fn clean_text(m: &Row) -> String {
    launder(&field(m, "text", "").split_whitespace().collect::<Vec<_>>().join(" "))
}

pub fn search_line(room: &str, m: &Row, full: bool, settings: &Settings) -> String {
    let (rid, clean) = (launder(&field(m, "id", "?")), clean_text(m));
    let (text, dropped, unit) = if full { clip(&clean, None, Some(settings.usize("chat.read_full_row_bytes"))) }
        else { clip(&clean, Some(settings.usize("chat.read_row_chars")), None) };
    let tail = if dropped > 0 { let cut = cut_tail(&rid, dropped, unit, full, None); format!(" {}", cut.strip_prefix('\n').unwrap_or(&cut)) } else { String::new() };
    format!("[{rid}] {} {} {}: {text}{tail}", launder(room), day_stamp(&field(m, "ts", "")), launder(&field(m, "from", "?")))
}

struct EmitState<'a> {
    settings: &'a Settings,
    cap: usize,
    addr: usize,
    max_hits: usize,
    full: bool,
    out_budget: Budget,
    addr_budget: Budget,
    printed: Vec<String>,
    held: Vec<String>,
    hits: usize,
    left: usize,
    unshown: usize,
    by_bytes: bool,
    capped: bool,
}

impl<'a> EmitState<'a> {
    fn emit(&mut self, room: &str, m: &Row) -> bool {
        self.hits += 1;
        let admitted = self.printed.len() < self.cap && {
            let line = search_line(room, m, self.full, self.settings);
            if self.out_budget.admit(&line) { self.printed.push(line); true } else { self.by_bytes = true; false }
        };
        if !admitted {
            self.left += 1;
            let (body, _, _) = clip(&clean_text(m), Some(self.addr), None);
            let line = format!("[{}] {} {} {}: {body}", launder(&field(m, "id", "?")), launder(room), day_stamp(&field(m, "ts", "")), launder(&field(m, "from", "?")));
            if self.addr_budget.admit(&line) { self.held.push(line); } else { self.unshown += 1; }
        }
        if self.hits >= self.max_hits { self.capped = true; return true; }
        false
    }
}

#[allow(clippy::too_many_arguments)]
fn stream_room_uncached(file: &File, name: &str, lowered: &str, ascii_hint: bool, seat: Option<&str>, cutoff: Option<i64>, line_cap: u64, deadline: Instant, emit: &mut EmitState<'_>, faults: &mut Vec<String>) -> bool {
    let mut reader = BufReader::new(file);
    if reader.seek(SeekFrom::Start(0)).is_err() { faults.push(format!("{name} (unreadable)")); return false; }
    let (mut buf, mut undecodable, mut torn, mut room_stopped, mut line_no) = (Vec::new(), 0usize, 0usize, false, 0usize);
    loop {
        if line_no & 15 == 0 && Instant::now() >= deadline { room_stopped = true; break; }
        line_no += 1;
        match read_bounded_line(&mut reader, &mut buf, line_cap, deadline) {
            Ok((0, _)) => break,
            Ok((3, _)) => { room_stopped = true; break; }
            Ok((2, _)) => { torn += 1; continue; }
            Ok(_) => {}
            Err(_) => { faults.push(format!("{name} (unreadable)")); break; }
        }
        if buf.iter().all(u8::is_ascii_whitespace) { continue; }
        let Ok(text_line) = std::str::from_utf8(&buf) else { undecodable += 1; continue; };
        if ascii_hint && text_line.is_ascii() && !text_line.contains('\\') && !text_line.to_ascii_lowercase().contains(lowered) { continue; }
        let Ok(Value::Object(m)) = serde_json::from_str::<Value>(text_line) else { torn += 1; continue; };
        if seat.is_some_and(|s| field(&m, "from", "") != s)
            || !field(&m, "text", "").to_lowercase().contains(lowered)
            || cutoff.is_some_and(|cut| parse_ts_epoch(&field(&m, "ts", "")).is_none_or(|ep| ep < cut))
        {
            continue;
        }
        if emit.emit(name, &m) { break; }
    }
    if undecodable > 0 { faults.push(format!("{name} (undecodable)")); } else if torn > 0 { faults.push(format!("{name} (torn-rows)")); }
    room_stopped
}

#[allow(clippy::too_many_arguments)]
pub fn search_answer(store: &ChatStore, settings: &Settings, pattern: &str, room: Option<&str>, pinned_rooms: Option<&[(String, PathBuf)]>, seat: Option<&str>, since_spec: Option<&str>, full: bool, literal: bool, caller_deadline: Option<Instant>) -> (Vec<String>, Vec<String>, i64) {
    if pattern.is_empty() { return (Vec::new(), vec!["usage: fleet chat search <pattern> [--room R] [--seat S] [--since DUR|ISO] [--full]".into()], 2); }
    if pattern.starts_with('-') && !literal { return (Vec::new(), vec!["fleet chat search: the pattern is positional and cannot start with '-'; put `--` before it if it must: usage: fleet chat search <pattern> [--room R] [--seat S] [--since DUR|ISO] [--full]".into()], 2); }
    let now = now_epoch();
    let since = match since_spec {
        None => None,
        Some(spec) => match search_since_secs(spec, now) {
            Some(secs) => Some(secs),
            None => return (Vec::new(), vec![format!("fleet chat search: --since wants a duration (30m, 2h, 7d) or an ISO-8601 UTC time (2026-10-22T15:58Z) \u{2014} got {}. `fleet chat read --since N` is a row OFFSET, which is why a bare number is refused here rather than read as one.", py_repr(&Value::String(spec.to_string())))], 2),
        },
    };
    let (cap, addr, max_hits, deadline_ms) = (settings.usize("chat.search_max_rows"), settings.usize("chat.search_addr_chars"), settings.usize("chat.search_max_hits"), settings.usize("chat.search_deadline_ms"));
    let setting_deadline = Instant::now() + fleetd_infra::time::safe_duration_secs(deadline_ms as f64 / 1000.0);
    let deadline = caller_deadline.map_or(setting_deadline, |d| d.min(setting_deadline));
    let line_cap = settings.usize("chat.scan_cap_bytes").max(settings.usize("chat.read_budget_bytes")).max(65_536) as u64;
    let fallback_rooms: Vec<(String, PathBuf)>;
    let targets: &[(String, PathBuf)] = match pinned_rooms {
        Some(rooms) => rooms,
        None => {
            fallback_rooms = search_rooms(store, room).into_iter().map(|name| { let path = store.room_path(&name); (name, path) }).collect();
            &fallback_rooms
        }
    };
    let (lowered, cutoff) = (pattern.to_lowercase(), since.map(|s| now - s));
    let (ascii_hint, total_rooms) = (lowered.bytes().all(|b| (0x20..0x7f).contains(&b) && !matches!(b, b'\\' | b'"' | b'k')), targets.len());
    let mut emit = EmitState { settings, cap, addr, max_hits, full, out_budget: Budget::new(settings), addr_budget: Budget::new(settings), printed: Vec::new(), held: Vec::new(), hits: 0, left: 0, unshown: 0, by_bytes: false, capped: false };
    let (mut searched, mut faults, mut stopped) = (Vec::new(), Vec::new(), None);

    'rooms: for (name, path) in targets {
        if Instant::now() >= deadline { stopped = Some(name.clone()); break; }
        let mut opts = OpenOptions::new();
        opts.read(true);
        let file = match fleetd_infra::fs::open_no_follow(path, &mut opts, true) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => { evict(path); searched.push(name.clone()); continue; }
            Err(_) => { evict(path); searched.push(name.clone()); faults.push(format!("{name} (unreadable)")); continue; }
        };
        let Ok(meta) = file.metadata() else { evict(path); searched.push(name.clone()); faults.push(format!("{name} (unreadable)")); continue; };
        if !meta.is_file() { evict(path); searched.push(name.clone()); faults.push(format!("{name} (unreadable)")); continue; }
        let room_stopped = match search_room_cached(&file, path, meta.dev(), meta.ino(), meta.len(), name, &lowered, seat, cutoff, line_cap, deadline, |m| emit.emit(name, m), &mut faults) {
            CacheSearchOutcome::Done { room_stopped } => room_stopped,
            CacheSearchOutcome::FallbackStream => stream_room_uncached(&file, name, &lowered, ascii_hint, seat, cutoff, line_cap, deadline, &mut emit, &mut faults),
        };
        if emit.capped { break 'rooms; }
        if room_stopped { stopped = Some(name.clone()); break 'rooms; }
        searched.push(name.clone());
    }

    let had_printed = !emit.printed.is_empty();
    let mut lines = emit.printed;
    lines.extend(emit.held);
    if emit.left > 0 {
        let reason = if emit.by_bytes { format!("chat.read_budget_bytes {} KiB", emit.out_budget.cap / 1024) } else { format!("chat.search_max_rows {cap}") };
        let extra = if emit.unshown > 0 { format!("; {} left no line at all", emit.unshown) } else { String::new() };
        lines.push(format!(
            "fleet: {}{} more row{} not printed ({reason}){extra}; an address line above names the row, it is not a shown row \u{2014} `fleet chat read --id <id>` prints one whole \u{2014} and they stay owed, nothing was consumed.",
            if emit.capped { "at least " } else { "" }, emit.left, if emit.left == 1 { "" } else { "s" },
        ));
    }
    let mut notes = Vec::new();
    if emit.capped { notes.push(format!("fleet chat search: stopped at chat.search_max_hits {max_hits} hits; narrow it with --room, --seat or --since to see the rest")); }
    if let Some(ref sroom) = stopped {
        notes.push(format!("fleet chat search: stopped at chat.search_deadline_ms {deadline_ms} in room {}; {} of {total_rooms} live room{} searched whole, the rest not read", launder(sroom), searched.len(), if total_rooms == 1 { "" } else { "s" }));
    }
    if had_printed && !faults.is_empty() {
        notes.push(format!("fleet chat search: live room{} unread whole ({}); the rows above may not be all of them", if faults.len() == 1 { "" } else { "s" }, launder(&faults.join("; "))));
    } else if !had_printed {
        let gaps = if faults.is_empty() { String::new() } else { format!(", {}", faults.iter().map(|f| format!("live {}", launder(f))).collect::<Vec<_>>().join(", ")) };
        notes.push(format!("fleet chat search: no row matches {} (searched {} live room{}{gaps})", py_repr(&Value::String(pattern.to_string())), searched.len(), if searched.len() == 1 { "" } else { "s" }));
    }
    (lines, notes, 0)
}

#[cfg(test)]
mod failopen_hardening_tests {
    use super::*;
    use std::fs;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            let suffix = fleetd_infra::crypto::hex_encode(&fleetd_infra::crypto::random_bytes::<6>().unwrap_or([0x43; 6]));
            let dir = std::env::temp_dir().join(format!("fleet-failopen-search-{tag}-{suffix}"));
            fs::create_dir_all(dir.join("chat")).unwrap();
            fs::create_dir_all(dir.join("global")).unwrap();
            Self(dir)
        }

        fn store(&self) -> ChatStore {
            let store = ChatStore::new(self.0.join("chat"), self.0.join("global"));
            store.ensure_dirs().unwrap();
            store
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn search_answer_fails_closed_on_non_regular_pinned_room() {
        let scratch = Scratch::new("nonreg");
        let store = scratch.store();
        let settings = store.settings();
        let pinned = [("devnull".to_string(), PathBuf::from("/dev/null"))];
        let (_lines, notes, code) = search_answer(&store, &settings, "needle", None, Some(pinned.as_slice()), None, None, false, false, None);
        assert_eq!(code, 0);
        assert!(notes.iter().any(|n| n.contains("devnull (unreadable)")), "search_answer must report non-regular /dev/null as unreadable fault, got notes={notes:?}");
    }
}
