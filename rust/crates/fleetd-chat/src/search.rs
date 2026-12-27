
use crate::read::{list_room_names, room_name_is_slug};
use crate::readop::{now_epoch, parse_ts_epoch};
use crate::ownerclock::OwnerClock;
use crate::render::{clip, cut_tail, day_stamp, field, launder, py_repr, Budget, Row};
use crate::search_cache::{evict, read_bounded_line, read_row_span, search_room_cached, CacheSearchOutcome, CachedSink, HitRow, NewestHits};
use crate::settings::Settings;
use crate::store::{dm_room, slug, ChatStore, DM_PREFIX};
use serde_json::Value;
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{BufReader, Seek, SeekFrom};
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

/// The instant `--until` stops at, read from the same words `--since` takes: a duration back from `now` (`3d`) names the
/// instant that far back, and an ISO-8601 UTC instant names itself. A row at or after it is out.
pub fn search_until_epoch(spec: &str, now: i64) -> Option<i64> {
    search_since_secs(spec, now).map(|ago| now - ago)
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

/// A hit's time, as a read prints a row's.
fn stamp(m: &Row, settings: &Settings) -> String {
    let ts = field(m, "ts", "");
    OwnerClock::of(settings).stamp(&ts).unwrap_or_else(|| day_stamp(&ts))
}

/// A counted search's sums: how many matching rows each seat wrote on each day of the owner's clock. A `BTreeMap` keys
/// it in the order it prints, by seat then day, over every match met, whatever `chat.search_max_hits` allows keeping.
#[derive(Default)]
pub(crate) struct SeatDay(BTreeMap<(String, String), u64>);

impl SeatDay {
    fn offer(&mut self, m: &Row, ts: i64, clock: &OwnerClock) {
        self.offer_parts(&field(m, "from", "?"), ts, clock);
    }

    pub(crate) fn offer_parts(&mut self, from: &str, ts: i64, clock: &OwnerClock) {
        let seat = if from.is_empty() { "?" } else { from };
        *self.0.entry((seat.to_owned(), clock.day(ts))).or_default() += 1;
    }

    fn lines(&self, at_least: bool) -> Vec<String> {
        let mut lines = self.0.iter().map(|((seat, day), n)| format!("{seat} {day} {n}")).collect::<Vec<_>>();
        let total = self.0.values().sum::<u64>();
        let word = if at_least { "at least total" } else { "total" };
        lines.push(format!("{word} {total}"));
        lines
    }
}

/// What one streamed room does with each match it meets: keeps the newest rows for [`newest_lines`], or sums them by
/// seat and day for [`SeatDay`]. A counted search never keeps a row, so its sums cost one counter and no page budget.
enum Sink<'a> {
    Hits(&'a mut NewestHits),
    Count(&'a mut SeatDay, &'a OwnerClock),
}

impl Sink<'_> {
    fn offer(&mut self, ts: Option<i64>, at: u64, row: Row) {
        match self {
            Sink::Hits(hits) => hits.offer(ts, at, row),
            Sink::Count(counts, clock) => {
                if let Some(t) = ts {
                    counts.offer(&row, t, clock);
                }
            }
        }
    }
}

pub fn search_line(room: &str, m: &Row, full: bool, settings: &Settings) -> String {
    let (rid, clean) = (launder(&field(m, "id", "?")), clean_text(m));
    let (text, dropped, unit) = if full { clip(&clean, None, Some(settings.usize("chat.read_full_row_bytes"))) }
        else { clip(&clean, Some(settings.usize("chat.read_row_chars")), None) };
    let tail = if dropped > 0 { let cut = cut_tail(&rid, dropped, unit, full, None); format!(" {}", cut.strip_prefix('\n').unwrap_or(&cut)) } else { String::new() };
    format!("[{rid}] {} {} {}: {text}{tail}", launder(room), stamp(m, settings), launder(&field(m, "from", "?")))
}

fn materialize_hit<'a>(
    room: usize,
    hit: &'a HitRow,
    opened: &HashMap<usize, File>,
    targets: &[(String, PathBuf)],
    faults: &mut Vec<String>,
) -> Option<Cow<'a, Row>> {
    match hit {
        HitRow::Ready(m) => Some(Cow::Borrowed(m)),
        HitRow::Span { at, len } => match opened.get(&room).map(|f| read_row_span(f, *at, *len)) {
            Some(Ok(Some(m))) => Some(Cow::Owned(m)),
            Some(Ok(None)) => None,
            Some(Err(())) | None => {
                let tag = format!("{} (unreadable)", targets[room].0);
                if !faults.contains(&tag) {
                    faults.push(tag);
                }
                None
            }
        },
    }
}

/// The newest of `hits` that fit, in time order: whole rows as `readop`'s newest-first read admits them, before them an
/// address line for each older hit that fits its own budget, and first of all how many older ones were left out.
/// Lazy `HitRow::Span` entries are materialized from disk on demand and stopped as soon as both budgets fill.
fn newest_lines(
    hits: &NewestHits,
    opened: &HashMap<usize, File>,
    targets: &[(String, PathBuf)],
    not_stopped: bool,
    faults: &mut Vec<String>,
    full: bool,
    settings: &Settings,
) -> Vec<String> {
    let (cap, addr) = (settings.usize("chat.search_max_rows"), settings.usize("chat.search_addr_chars"));
    let (mut page, mut addresses) = (Budget::new(settings), Budget::new(settings));
    let mut newest_first = hits.kept.iter().rev();
    let mut lines = Vec::new();
    let mut spill: Option<(&str, Cow<'_, Row>)> = None;
    while lines.len() < cap {
        let Some(((_, room, _), hit)) = newest_first.next() else { break; };
        let Some(m) = materialize_hit(*room, hit, opened, targets, faults) else { continue; };
        let room_name = targets[*room].0.as_str();
        let line = search_line(room_name, &m, full, settings);
        if !page.admit(&line) {
            spill = Some((room_name, m));
            break;
        }
        lines.push(line);
    }
    let (shown, left) = (lines.len(), hits.total.saturating_sub(lines.len()));
    if left == 0 { lines.reverse(); return lines; }
    let mut addr_full = false;
    if let Some((room_name, m)) = spill {
        let (body, _, _) = clip(&clean_text(&m), Some(addr), None);
        let line = format!("[{}] {} {} {}: {body}", launder(&field(&m, "id", "?")), launder(room_name), stamp(&m, settings), launder(&field(&m, "from", "?")));
        if addresses.admit(&line) {
            lines.push(line);
        } else {
            addr_full = true;
        }
    }
    if !addr_full {
        for ((_, room, _), hit) in newest_first {
            let Some(m) = materialize_hit(*room, hit, opened, targets, faults) else { continue; };
            let room_name = targets[*room].0.as_str();
            let (body, _, _) = clip(&clean_text(&m), Some(addr), None);
            let line = format!("[{}] {} {} {}: {body}", launder(&field(&m, "id", "?")), launder(room_name), stamp(&m, settings), launder(&field(&m, "from", "?")));
            if !addresses.admit(&line) { break; }
            lines.push(line);
        }
    }
    let named = lines.len() - shown;
    let counted_whole = not_stopped && faults.is_empty();
    let reason = if shown < cap { format!("chat.read_budget_bytes {} KiB", page.cap / 1024) } else { format!("chat.search_max_rows {cap}") };
    lines.push(format!(
        "fleet: {}{left} older matching row{} not printed ({reason}): the first {named} below only name the newest of them, {} left no line at all, and the last {shown} are the newest matches. `fleet chat read --id <id>` prints one whole; --room, --seat or a longer pattern reaches older ones. They stay owed, nothing was consumed.",
        if counted_whole { "" } else { "at least " }, if left == 1 { "" } else { "s" }, left.saturating_sub(named),
    ));
    lines.reverse();
    lines
}

#[allow(clippy::too_many_arguments)]
fn stream_room_uncached(file: &File, name: &str, lowered: &str, ascii_hint: bool, seat: Option<&str>, cutoff: Option<i64>, stop: Option<i64>, line_cap: u64, deadline: Instant, sink: &mut Sink<'_>, faults: &mut Vec<String>) -> bool {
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
        let ts = parse_ts_epoch(&field(&m, "ts", ""));
        if seat.is_some_and(|s| field(&m, "from", "") != s)
            || !field(&m, "text", "").to_lowercase().contains(lowered)
            || cutoff.is_some_and(|cut| ts.is_none_or(|ep| ep < cut))
            || stop.is_some_and(|up| ts.is_none_or(|ep| ep >= up))
        {
            continue;
        }
        sink.offer(ts, line_no as u64, m);
    }
    if undecodable > 0 { faults.push(format!("{name} (undecodable)")); } else if torn > 0 { faults.push(format!("{name} (torn-rows)")); }
    room_stopped
}

/// The pattern signs a caller would read as a pattern and this search does not honour: the text is taken word for word.
/// Returns the signs found, in the order they first stand, or None when the text holds none.
fn taken_word_for_word(pattern: &str) -> Option<String> {
    const SIGNS: &[char] = &['|', '*', '?', '+', '[', ']', '(', ')', '{', '}', '^', '$', '.', '\\'];
    let mut seen = String::new();
    for c in pattern.chars().filter(|c| SIGNS.contains(c)) {
        if !seen.contains(c) { seen.push(c); }
    }
    (!seen.is_empty()).then_some(seen)
}

#[allow(clippy::too_many_arguments)]
pub fn search_answer(store: &ChatStore, settings: &Settings, pattern: &str, room: Option<&str>, pinned_rooms: Option<&[(String, PathBuf)]>, seat: Option<&str>, since_spec: Option<&str>, until_spec: Option<&str>, full: bool, literal: bool, caller_deadline: Option<Instant>, count_spec: Option<&str>) -> (Vec<String>, Vec<String>, i64) {
    let usage = "usage: fleet chat search <pattern> [--room R] [--seat S] [--since DUR|ISO] [--until DUR|ISO] [--count seat,day] [--full]";
    if pattern.is_empty() { return (Vec::new(), vec![usage.into()], 2); }
    if pattern.starts_with('-') && !literal { return (Vec::new(), vec!["fleet chat search: the pattern is positional and cannot start with '-'; put `--` before it if it must: usage: fleet chat search <pattern> [--room R] [--seat S] [--since DUR|ISO] [--full]".into()], 2); }
    let now = now_epoch();
    let since = match since_spec {
        None => None,
        Some(spec) => match search_since_secs(spec, now) {
            Some(secs) => Some(secs),
            None => return (Vec::new(), vec![format!("fleet chat search: --since wants a duration (30m, 2h, 7d) or an ISO-8601 UTC time (2026-10-22T15:58Z) \u{2014} got {}. `fleet chat read --since N` is a row OFFSET, which is why a bare number is refused here rather than read as one.", py_repr(&Value::String(spec.to_string())))], 2),
        },
    };
    let stop = match until_spec {
        None => None,
        Some(spec) => match search_until_epoch(spec, now) {
            Some(epoch) => Some(epoch),
            None => return (Vec::new(), vec![format!("fleet chat search: --until wants a duration (30m, 2h, 7d, a time back from now) or an ISO-8601 UTC time (2026-10-22T15:58Z) — — got {}. A row at or after it is out.", py_repr(&Value::String(spec.to_string())))], 2),
        },
    };
    // One counted search knows one grouping: every match summed by seat and the owner's day, over all of them.
    let counted = match count_spec {
        None => false,
        Some("seat,day") => true,
        Some(other) => return (Vec::new(), vec![format!("fleet chat search: --count knows only `seat,day` — got {}. It prints one line per seat and day, and a `total` over every matching row, past the read budget.", py_repr(&Value::String(other.to_string())))], 2),
    };
    let deadline_ms = settings.usize("chat.search_deadline_ms");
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
    let spill_dir = store.state_family_dir("search-spill");
    let mut hits = NewestHits::new(settings.usize("chat.search_max_hits"));
    let mut counts = SeatDay::default();
    let clock = OwnerClock::of(settings);
    let mut opened: HashMap<usize, File> = HashMap::new();
    let (mut searched, mut faults, mut stopped) = (Vec::new(), Vec::new(), None);

    for (at, (name, path)) in targets.iter().enumerate() {
        hits.room = at;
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
        // Both regular and `--count seat,day` searches read through `search_room_cached`: the cache holds every row's
        // `(from, ts, text)` index across all chunks (never capped to `chat.search_max_hits`), so counted queries avoid
        // streaming every live room whole from byte 0 on every call and fall back to streaming only on overflow.
        let room_stopped = if counted {
            let mut sink = CachedSink::Count(&mut counts, &clock);
            match search_room_cached(&file, path, &meta, name, &lowered, seat, cutoff, stop, line_cap, Some(&spill_dir), deadline, &mut sink, &mut faults) {
                CacheSearchOutcome::Done { room_stopped } => room_stopped,
                CacheSearchOutcome::FallbackStream => stream_room_uncached(&file, name, &lowered, ascii_hint, seat, cutoff, stop, line_cap, deadline, &mut Sink::Count(&mut counts, &clock), &mut faults),
            }
        } else {
            let mut sink = CachedSink::Hits(&mut hits);
            match search_room_cached(&file, path, &meta, name, &lowered, seat, cutoff, stop, line_cap, Some(&spill_dir), deadline, &mut sink, &mut faults) {
                CacheSearchOutcome::Done { room_stopped } => {
                    if hits.kept.keys().any(|&(_, r, _)| r == at) {
                        opened.insert(at, file);
                        if opened.len() > 32 {
                            let live_rooms: HashSet<usize> = hits.kept.keys().map(|&(_, r, _)| r).collect();
                            opened.retain(|r, _| live_rooms.contains(r));
                        }
                    }
                    room_stopped
                }
                CacheSearchOutcome::FallbackStream => stream_room_uncached(&file, name, &lowered, ascii_hint, seat, cutoff, stop, line_cap, deadline, &mut Sink::Hits(&mut hits), &mut faults),
            }
        };
        if room_stopped { stopped = Some(name.clone()); break; }
        searched.push(name.clone());
    }

    let lines = if counted { counts.lines(stopped.is_some()) } else { newest_lines(&hits, &opened, targets, stopped.is_none(), &mut faults, full, settings) };
    let had_printed = !lines.is_empty();
    let mut notes = Vec::new();
    if let Some(ref sroom) = stopped {
        notes.push(format!("fleet chat search: stopped at chat.search_deadline_ms {deadline_ms} in room {}; {} of {total_rooms} live room{} searched whole, the rest not read", launder(sroom), searched.len(), if total_rooms == 1 { "" } else { "s" }));
    }
    if had_printed && !faults.is_empty() {
        notes.push(format!("fleet chat search: live room{} unread whole ({}); the rows above may not be all of them", if faults.len() == 1 { "" } else { "s" }, launder(&faults.join("; "))));
    } else if !had_printed {
        let gaps = if faults.is_empty() { String::new() } else { format!(", {}", faults.iter().map(|f| format!("live {}", launder(f))).collect::<Vec<_>>().join(", ")) };
        let word_for_word = match taken_word_for_word(pattern) {
            Some(signs) => format!(", taken word for word and not as a pattern ({signs} stands in it); ask each word alone"),
            None => String::new(),
        };
        notes.push(format!("fleet chat search: no row matches {} (searched {} live room{}{gaps}){word_for_word}", py_repr(&Value::String(pattern.to_string())), searched.len(), if searched.len() == 1 { "" } else { "s" }));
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
        let (_lines, notes, code) = search_answer(&store, &settings, "needle", None, Some(pinned.as_slice()), None, None, None, false, false, None, None);
        assert_eq!(code, 0);
        assert!(notes.iter().any(|n| n.contains("devnull (unreadable)")), "search_answer must report non-regular /dev/null as unreadable fault, got notes={notes:?}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn warm_common_pattern_search_materializes_only_budgeted_rows() {
        use std::io::Write;
        let scratch = Scratch::new("lazy-spans");
        let store = scratch.store();
        let settings = store.settings();
        let room_path = store.room_path("busy");
        let pad = "x".repeat(550);
        {
            let mut f = fs::File::create(&room_path).unwrap();
            for i in 0..1200u64 {
                let row = serde_json::json!({
                    "id": format!("r{i:06x}"),
                    "ts": format!("2026-12-23T{:02}:{:02}:{:02}Z", (i / 3600) % 24, (i / 60) % 60, i % 60),
                    "from": "seat-a",
                    "room": "busy",
                    "text": format!("land status row={i:04} {pad}"),
                });
                writeln!(f, "{row}").unwrap();
            }
        }
        let pinned = [("busy".to_string(), room_path.clone())];

        // Cold search warms search_cache.
        let (cold_lines, cold_notes, cold_rc) =
            search_answer(&store, &settings, "land", None, Some(pinned.as_slice()), None, None, None, false, false, None, None);
        assert_eq!(cold_rc, 0, "notes={cold_notes:?}");
        assert!(cold_lines.len() >= 5, "expected printed hits + summary");
        assert!(cold_lines[0].contains("older matching rows not printed"), "header={}", cold_lines[0]);
        assert!(cold_lines.last().unwrap().contains("r0004af"), "newest row must be last: {:?}", cold_lines.last());

        // Warm search over 1200 matching rows (~800 KB) must read only the rows admitted by page+address budgets,
        // not all chat.search_max_hits (1000) rows from disk.
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let (warm_lines, warm_notes, warm_rc) =
            search_answer(&store, &settings, "land", None, Some(pinned.as_slice()), None, None, None, false, false, None, None);
        let warm_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert_eq!(warm_rc, 0);
        assert_eq!(warm_lines, cold_lines, "warm output must match cold output verbatim");
        assert_eq!(warm_notes, cold_notes);
        assert!(
            warm_rchar < 128 * 1024,
            "warm search over 1200 matching rows read {warm_rchar} bytes (must be < 128 KiB)"
        );
        evict(&room_path);
    }

    /// danger: false-green: measures thread rchar over 64 settled unchanged rooms so per-room file_probe reads fail loudly.
    #[cfg(target_os = "linux")]
    #[test]
    fn warm_search_over_settled_rooms_reads_zero_probe_bytes_and_invalidates_on_append() {
        use std::io::Write;
        let scratch = Scratch::new("settled-zero");
        let store = scratch.store();
        let settings = store.settings();
        let mut pinned = Vec::new();
        for i in 0..64usize {
            let name = format!("settled-room-{i:02}");
            let p = store.room_path(&name);
            let row = serde_json::json!({"id": format!("s{i:04}"), "ts": "2026-12-23T01:00:00Z", "from": "a", "room": name, "text": format!("baseline content {i} {}", "p".repeat(120))});
            fs::write(&p, format!("{row}\n")).unwrap();
            pinned.push((name, p));
        }
        let _clock = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(5));
        let (cold, _, rc) = search_answer(&store, &settings, "absent-needle-47", None, Some(&pinned), None, None, None, false, false, None, None);
        assert_eq!((rc, cold.len()), (0, 0));
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let (warm, _, rc) = search_answer(&store, &settings, "absent-needle-47", None, Some(&pinned), None, None, None, false, false, None, None);
        let warm_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert_eq!((rc, warm.len()), (0, 0));
        assert!(warm_rchar < 512, "warm search over 64 settled unchanged rooms read {warm_rchar} B (expected < 512 B)");
        let mut f = fs::OpenOptions::new().append(true).open(&pinned[0].1).unwrap();
        writeln!(f, "{}", serde_json::json!({"id": "s9999", "ts": "2026-12-23T02:00:00Z", "from": "a", "room": "settled-room-00", "text": "absent-needle-47 arrived"})).unwrap();
        let (found, _, rc) = search_answer(&store, &settings, "absent-needle-47", None, Some(&pinned), None, None, None, false, false, None, None);
        assert_eq!((rc, found.len()), (0, 1));
        for (_, p) in &pinned { evict(p); }
    }

    /// danger: stuck: chat.search --count seat,day bypasses search_cache and streams every live room whole (~160 MiB/call, 2.04 MiB/s live)
    #[cfg(target_os = "linux")]
    #[test]
    fn counted_search_uses_search_cache_and_matches_uncached_past_max_hits() {
        use std::io::Write;
        let scratch = Scratch::new("counted-cached");
        let store = scratch.store();
        let settings = store.settings();
        let room_path = store.room_path("counted");
        let pad = "p".repeat(520);
        {
            let mut f = fs::File::create(&room_path).unwrap();
            // 50 rows before --since, 1150 rows inside window (> search_max_hits 1000), 50 rows at/after --until.
            for i in 0..1250u64 {
                let (ts, from) = if i < 50 {
                    (format!("2026-12-22T12:00:{:02}Z", i % 60), "seat-a")
                } else if i < 650 {
                    (format!("2026-12-23T15:{:02}:{:02}Z", (i / 60) % 60, i % 60), "seat-a")
                } else if i < 1200 {
                    (format!("2026-12-24T15:{:02}:{:02}Z", (i / 60) % 60, i % 60), "seat-b")
                } else {
                    (format!("2026-12-26T15:00:{:02}Z", i % 60), "seat-b")
                };
                let row = serde_json::json!({
                    "id": format!("c{i:06x}"), "ts": ts, "from": from, "room": "counted",
                    "text": format!("needle-count row={i} {pad}"),
                });
                writeln!(f, "{row}").unwrap();
            }
        }
        let pinned = [("counted".to_string(), room_path.clone())];
        let _clock = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(5));
        let since = Some("2026-12-23T00:00:00Z");
        let until = Some("2026-12-25T00:00:00Z");

        let (cold, _, rc1) = search_answer(&store, &settings, "needle-count", None, Some(&pinned), None, since, until, false, false, None, Some("seat,day"));
        assert_eq!(rc1, 0);
        assert_eq!(cold.last().map(String::as_str), Some("total 1150"), "must count past search_max_hits (1000): {cold:?}");

        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let (warm, _, rc2) = search_answer(&store, &settings, "needle-count", None, Some(&pinned), None, since, until, false, false, None, Some("seat,day"));
        let warm_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert_eq!(rc2, 0);
        assert_eq!(warm, cold, "warm counted search must match cold verbatim");
        assert!(
            warm_rchar < 64 * 1024,
            "warm --count seat,day read {warm_rchar} B (expected < 64 KiB via search_cache)"
        );

        let mut f = fs::OpenOptions::new().append(true).open(&room_path).unwrap();
        writeln!(f, "{}", serde_json::json!({"id": "c999999", "ts": "2026-12-24T16:00:00Z", "from": "seat-b", "room": "counted", "text": "needle-count appended"})).unwrap();
        let (after, _, rc3) = search_answer(&store, &settings, "needle-count", None, Some(&pinned), None, since, until, false, false, None, Some("seat,day"));
        assert_eq!(rc3, 0);
        assert_eq!(after.last().map(String::as_str), Some("total 1151"), "append must update count: {after:?}");
        evict(&room_path);
    }
}
