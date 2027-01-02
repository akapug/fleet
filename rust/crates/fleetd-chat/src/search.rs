
use crate::read::{list_room_names, room_name_is_slug};
use crate::readop::{now_epoch, parse_ts_epoch};
use crate::ownerclock::OwnerClock;
use crate::render::{clip, cut_tail, day_stamp, field, launder, py_repr, Budget, Row};

/// Maximum newest hits kept in hand by one `fleet chat search`.
pub const SEARCH_MAX_HITS: usize = 1000;
use crate::settings::Settings;
use crate::store::{dm_room, slug, ChatStore, DM_PREFIX};
use fleetd_room::SearchWords;
use serde_json::Value;
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Read};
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

/// Who said it and the words on one line, as they stand before and after the colon; for the `owner` a person's own words
/// (`members::own_words`).
fn said_by(m: &Row, owner: bool) -> (String, String) {
    let (who, said) = crate::members::own_words(m).filter(|_| owner).map_or_else(|| (field(m, "from", "?"), field(m, "text", "")), |(who, said)| (who, said.to_owned()));
    (launder(&who), launder(&said.split_whitespace().collect::<Vec<_>>().join(" ")))
}

/// A hit's time, as a read prints a row's.
fn stamp(m: &Row, settings: &Settings) -> String {
    let ts = field(m, "ts", "");
    OwnerClock::of(settings).stamp(&ts).unwrap_or_else(|| day_stamp(&ts))
}

/// A counted search's sums: how many matching rows each seat wrote on each day of the owner's clock. A `BTreeMap` keys
/// it in the order it prints, by seat then day, over every match met, whatever `chat.search_max_hits` allows keeping.
#[derive(Default)]
struct SeatDay(BTreeMap<(String, String), u64>);

impl SeatDay {
    fn offer(&mut self, from: &str, ts: i64, clock: &OwnerClock) {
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

/// The newest matches of one search, at most `cap` of them, over every room it reads: a common word is counted whole and
/// costs no more than `cap` lines in hand.
struct NewestHits {
    cap: usize,
    /// Every match met, kept or not.
    total: usize,
    /// (time, the room's place in the search, the line's place in the room) to the line, so its order is time order.
    kept: BTreeMap<(i64, usize, usize), String>,
}

impl NewestHits {
    fn offer(&mut self, at: (i64, usize, usize), line: &str) {
        self.total += 1;
        if self.kept.len() >= self.cap {
            if self.kept.first_key_value().is_some_and(|(oldest, _)| *oldest >= at) { return; }
            self.kept.pop_first();
        }
        self.kept.insert(at, line.to_owned());
    }
}

/// What a search does with each match it meets: keeps the newest for [`newest_lines`], or sums them by seat and day. A
/// counted search never keeps a row, so its sums cost one counter and no page budget.
enum Sink<'a> {
    Hits(&'a mut NewestHits),
    Count(&'a mut SeatDay, &'a OwnerClock),
}

pub fn search_line(room: &str, m: &Row, full: bool, settings: &Settings, owner: bool) -> String {
    let (rid, (who, clean)) = (launder(&field(m, "id", "?")), said_by(m, owner));
    const READ_FULL_ROW_BYTES: usize = 65_536;
    let (text, dropped, unit) = if full { clip(&clean, None, Some(READ_FULL_ROW_BYTES)) }
        else { clip(&clean, Some(crate::render::READ_ROW_CHARS), None) };
    let tail = if dropped > 0 { let cut = cut_tail(&rid, dropped, unit, full, None); format!(" {}", cut.strip_prefix('\n').unwrap_or(&cut)) } else { String::new() };
    format!("[{rid}] {} {} {who}: {text}{tail}", launder(room), stamp(m, settings))
}

/// The newest of `hits` that fit, in time order: whole rows as `readop`'s newest-first read admits them, before them an
/// address line for each older hit that fits its own budget, and first of all how many older ones were left out.
fn newest_lines(hits: &NewestHits, targets: &[(String, PathBuf)], whole: bool, full: bool, settings: &Settings, owner: bool) -> Vec<String> {
    const SEARCH_ADDR_CHARS: usize = 80;
    const SEARCH_MAX_ROWS: usize = 200;
    let (cap, addr) = (SEARCH_MAX_ROWS, SEARCH_ADDR_CHARS);
    let (mut page, mut addresses) = (Budget::new(settings), Budget::new(settings));
    let mut newest_first = hits.kept.iter().rev().filter_map(|((_, room, _), line)| Some((targets[*room].0.as_str(), serde_json::from_str::<Row>(line).ok()?))).peekable();
    let mut lines = Vec::new();
    while let Some((room, m)) = newest_first.peek().filter(|_| lines.len() < cap) {
        let line = search_line(room, m, full, settings, owner);
        if !page.admit(&line) { break; }
        lines.push(line);
        newest_first.next();
    }
    let (shown, left) = (lines.len(), hits.total.saturating_sub(lines.len()));
    if left == 0 { lines.reverse(); return lines; }
    for (room, m) in newest_first {
        let (who, clean) = said_by(&m, owner);
        let (body, _, _) = clip(&clean, Some(addr), None);
        let line = format!("[{}] {} {} {who}: {body}", launder(&field(&m, "id", "?")), launder(room), stamp(&m, settings));
        if !addresses.admit(&line) { break; }
        lines.push(line);
    }
    let named = lines.len() - shown;
    let reason = if shown < cap { format!("chat.read_budget_bytes {} KiB", page.cap / 1024) } else { format!("max {cap} rows") };
    lines.push(format!(
        "fleet: {}{left} older matching row{} not printed ({reason}): the first {named} below only name the newest of them, {} left no line at all, and the last {shown} are the newest matches. `fleet chat read --id <id>` prints one whole; --room, --seat or a longer pattern reaches older ones. They stay owed, nothing was consumed.",
        if whole { "" } else { "at least " }, if left == 1 { "" } else { "s" }, left.saturating_sub(named),
    ));
    lines.reverse();
    lines
}

/// One line into `buf`, a line past `cap` skipped to its end: 0 at the end of the file, 1 a line, 2 one past the cap, 3 the
/// deadline passed inside one.
fn read_bounded_line(reader: &mut BufReader<&File>, buf: &mut Vec<u8>, cap: u64, deadline: Instant) -> std::io::Result<u8> {
    buf.clear();
    if reader.take(cap + 1).read_until(b'\n', buf)? == 0 { return Ok(0); }
    if buf.len() as u64 <= cap || buf.ends_with(b"\n") { return Ok(1); }
    while Instant::now() < deadline {
        let chunk = reader.fill_buf()?;
        let (done, n) = chunk.iter().position(|&b| b == b'\n').map_or((chunk.is_empty(), chunk.len()), |p| (true, p + 1));
        reader.consume(n);
        if done { return Ok(2); }
    }
    Ok(3)
}

/// The three fields a search judges a row by, borrowed from its line: the rest is only checked to be JSON.
#[derive(serde::Deserialize)]
struct Said<'a> {
    #[serde(borrow, default)]
    from: Cow<'a, str>,
    #[serde(borrow, default)]
    text: Cow<'a, str>,
    #[serde(borrow, default)]
    ts: Cow<'a, str>,
}

impl<'a> Said<'a> {
    /// `None` where the line is not one JSON object. A field that is no string reads as [`field`] prints it.
    fn of(line: &'a str) -> Option<Self> {
        if !line.trim_start().starts_with('{') { return None; }
        serde_json::from_str(line).ok().or_else(|| {
            let m = serde_json::from_str::<Row>(line).ok()?;
            let said = |key| Cow::Owned(field(&m, key, ""));
            Some(Said { from: said("from"), text: said("text"), ts: said("ts") })
        })
    }
}

/// What a search asks of every row: the words it must hold, the seat, and the times it starts and stops at.
struct Ask<'a> {
    words: Option<&'a SearchWords>,
    seat: Option<&'a str>,
    cutoff: Option<i64>,
    stop: Option<i64>,
}

/// Read one room's log from its start and hand `sink` each match; true when the deadline stopped it. Room logs lie in
/// tmpfs, so nothing of them is held between two searches.
#[allow(clippy::too_many_arguments)]
fn stream_room(file: &File, name: &str, room: usize, ask: &Ask<'_>, line_cap: u64, deadline: Instant, sink: &mut Sink<'_>, faults: &mut Vec<String>) -> bool {
    let mut reader = BufReader::with_capacity(1 << 17, file);
    let (mut buf, mut undecodable, mut torn, mut room_stopped, mut line_no) = (Vec::new(), 0usize, 0usize, false, 0usize);
    loop {
        if line_no & 15 == 0 && Instant::now() >= deadline { room_stopped = true; break; }
        line_no += 1;
        match read_bounded_line(&mut reader, &mut buf, line_cap, deadline) {
            Ok(0) => break,
            Ok(3) => { room_stopped = true; break; }
            Ok(2) => { torn += 1; continue; }
            Ok(_) => {}
            Err(_) => { faults.push(format!("{name} (unreadable)")); break; }
        }
        if buf.iter().all(u8::is_ascii_whitespace) { continue; }
        let Ok(line) = std::str::from_utf8(&buf) else { undecodable += 1; continue; };
        let Some(said) = Said::of(line) else { torn += 1; continue; };
        if ask.seat.is_some_and(|s| said.from != s) { continue; }
        let ts = parse_ts_epoch(&said.ts);
        if ask.cutoff.is_some_and(|cut| ts.is_none_or(|ep| ep < cut))
            || ask.stop.is_some_and(|up| ts.is_none_or(|ep| ep >= up))
            || ask.words.is_some_and(|w| !w.matches(&said.text))
        {
            continue;
        }
        match sink {
            Sink::Hits(hits) => hits.offer((ts.unwrap_or(i64::MIN), room, line_no), line),
            Sink::Count(counts, clock) => if let Some(ts) = ts { counts.offer(&said.from, ts, clock) },
        }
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
pub fn search_answer(store: &ChatStore, settings: &Settings, pattern: &str, room: Option<&str>, pinned_rooms: Option<&[(String, PathBuf)]>, seat: Option<&str>, since_spec: Option<&str>, until_spec: Option<&str>, full: bool, literal: bool, caller_deadline: Option<Instant>, count_spec: Option<&str>, owner: bool) -> (Vec<String>, Vec<String>, i64) {
    // A blank or punctuation-only room would otherwise slug to the default room.
    let scoped = (room.is_some() || seat.is_some())
        && room.is_none_or(|r| r.bytes().any(|b| b.is_ascii_alphanumeric() || b == b'_'))
        && seat.is_none_or(|s| !s.trim().is_empty());
    let words = if scoped && !literal && pattern == "." {
        None
    } else {
        let words = if literal { SearchWords::literal(&[pattern]) } else { SearchWords::parse(pattern) };
        if words.first().is_none() {
            return (Vec::new(), vec!["fleet chat search: pattern contains no word; give a word, put -- before literal text, or use . with --room or --seat for all matching rows".into()], 2);
        }
        Some(words)
    };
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
    const SEARCH_DEADLINE_MS: usize = 1500;
    let deadline_ms = SEARCH_DEADLINE_MS;
    let setting_deadline = Instant::now() + fleetd_infra::time::safe_duration_secs(deadline_ms as f64 / 1000.0);
    let deadline = caller_deadline.map_or(setting_deadline, |d| d.min(setting_deadline));
    let line_cap = store.scan_cap_bytes.max(settings.usize("chat.read_budget_bytes")).max(65_536) as u64;
    let fallback_rooms: Vec<(String, PathBuf)>;
    let targets: &[(String, PathBuf)] = match pinned_rooms {
        Some(rooms) => rooms,
        None => {
            fallback_rooms = search_rooms(store, room).into_iter().map(|name| {
                let path = crate::shared_rooms::effective_room_path(store, settings, &name);
                (name, path)
            }).collect();
            &fallback_rooms
        }
    };
    // A room named but with no log is a wrong name, not a search that found nothing.
    // Match NotFound on symlink_metadata alone so a dangling symlink or unreadable directory still
    // reaches open_regular / read_checked_room_live and reports its fault instead of claiming absent.
    if let Some(named) = room.filter(|r| !r.is_empty() && !slug(r).starts_with(DM_PREFIX)) {
        if targets.iter().all(|(_, path)| matches!(std::fs::symlink_metadata(path), Err(e) if e.kind() == std::io::ErrorKind::NotFound)) {
            return (Vec::new(), vec![format!("fleet chat search: no live room {} has a log, so nothing was searched (`fleet chat rooms` lists them)", py_repr(&Value::String(named.to_string())))], 2);
        }
    }
    let ask = Ask { words: words.as_ref(), seat, cutoff: since.map(|s| now - s), stop };
    let total_rooms = targets.len();
    let mut hits = NewestHits { cap: SEARCH_MAX_HITS, total: 0, kept: BTreeMap::new() };
    let mut counts = SeatDay::default();
    let clock = OwnerClock::of(settings);
    let mut sink = if counted { Sink::Count(&mut counts, &clock) } else { Sink::Hits(&mut hits) };
    let (mut searched, mut faults, mut stopped) = (Vec::new(), Vec::new(), None);

    for (at, (name, path)) in targets.iter().enumerate() {
        if Instant::now() >= deadline { stopped = Some(name.clone()); break; }
        if let Some(project) = crate::shared_rooms::project_for(settings, name) {
            let checked = crate::shared_rooms::SharedRooms::for_store(store).read_checked_room_live(&project, name);
            if let Some(f) = &checked.fault {
                faults.push(format!("{name} ({f})"));
            }
            let mut room_stopped = false;
            for (idx, row) in checked.rows.iter().enumerate() {
                if idx & 15 == 0 && Instant::now() >= deadline { room_stopped = true; break; }
                let from = field(row, "from", "");
                if ask.seat.is_some_and(|s| from != s) { continue; }
                let ts_str = field(row, "ts", "");
                let ts = parse_ts_epoch(&ts_str);
                if ask.cutoff.is_some_and(|cut| ts.is_none_or(|ep| ep < cut))
                    || ask.stop.is_some_and(|up| ts.is_none_or(|ep| ep >= up))
                    || ask.words.is_some_and(|w| !w.matches(&field(row, "text", "")))
                {
                    continue;
                }
                match &mut sink {
                    Sink::Hits(hits) => {
                        if let Ok(line) = serde_json::to_string(row) {
                            hits.offer((ts.unwrap_or(i64::MIN), at, idx + 1), &line);
                        }
                    }
                    Sink::Count(counts, clock) => if let Some(ts) = ts { counts.offer(&from, ts, clock) },
                }
            }
            if room_stopped { stopped = Some(name.clone()); break; }
            searched.push(name.clone());
            continue;
        }
        let file = match fleetd_infra::fs::open_regular(path) {
            Ok(Some((file, _))) => file,
            Ok(None) => { searched.push(name.clone()); continue; }
            Err(_) => { searched.push(name.clone()); faults.push(format!("{name} (unreadable)")); continue; }
        };
        let room_stopped = stream_room(&file, name, at, &ask, line_cap, deadline, &mut sink, &mut faults);
        if room_stopped { stopped = Some(name.clone()); break; }
        searched.push(name.clone());
    }

    let lines = if counted { counts.lines(stopped.is_some() || !faults.is_empty()) } else { newest_lines(&hits, targets, stopped.is_none() && faults.is_empty(), full, settings, owner) };
    let had_printed = !lines.is_empty();
    let found_nothing = if counted { counts.0.is_empty() } else { !had_printed };
    let mut notes = Vec::new();
    if let Some(ref sroom) = stopped {
        notes.push(format!("fleet chat search: stopped after {deadline_ms} ms in room {}; {} of {total_rooms} live room{} searched whole, the rest not read", launder(sroom), searched.len(), if total_rooms == 1 { "" } else { "s" }));
    }
    if had_printed && !faults.is_empty() {
        notes.push(format!("fleet chat search: live room{} unread whole ({}); the rows above may not be all of them", if faults.len() == 1 { "" } else { "s" }, launder(&faults.join("; "))));
    }
    if found_nothing {
        let gaps = if faults.is_empty() { String::new() } else { format!(", {}", faults.iter().map(|f| format!("live {}", launder(f))).collect::<Vec<_>>().join(", ")) };
        let word_for_word = match words.as_ref().and_then(|_| taken_word_for_word(pattern)) {
            Some(signs) => format!(", taken word for word and not as a pattern ({signs} stands in it); ask each word alone"),
            None => String::new(),
        };
        let query = if words.is_none() { "the filters".to_string() } else { py_repr(&Value::String(pattern.to_string())) };
        notes.push(format!("fleet chat search: no row matches {query} (searched {} live room{}{gaps}){word_for_word}", searched.len(), if searched.len() == 1 { "" } else { "s" }));
    }
    (lines, notes, 0)
}

/// The newest rows of the live rooms, at most `most`, that hold every one of `words` wherever they stand in it, each with its time and
/// room, of all time without `since_secs`; and whether `deadline` left something unread. Only what `by` may be shown is opened.
pub fn newest_holding(store: &ChatStore, settings: &Settings, words: &SearchWords, since_secs: Option<i64>, most: usize, deadline: Instant, by: &crate::viewer::Eyes) -> (Vec<(i64, String, Row)>, bool) {
    let cutoff = since_secs.map(|s| now_epoch() - s);
    let line_cap = store.scan_cap_bytes.max(settings.usize("chat.read_budget_bytes")).max(65_536) as u64;
    // Of the private lanes those he keeps with an agent, where his own page shows them to him; the owner's are not read.
    let lanes = if by.whose.is_owner() { Vec::new() } else { list_room_names(store, true).unwrap_or_default().into_iter().filter(|room| crate::store::is_person_lane(room)).collect() };
    let rooms: Vec<String> = search_rooms(store, None).into_iter().chain(lanes).filter(|room| by.sees(room)).collect();
    let mut hits = NewestHits { cap: most, total: 0, kept: BTreeMap::new() };
    let mut stopped = false;
    for (at, name) in rooms.iter().enumerate() {
        let Ok(Some((file, _))) = fleetd_infra::fs::open_regular(&store.room_path(name)) else { continue };
        // What he does not hear (`Eyes::hears`) takes no place among the newest.
        let ask = Ask { words: Some(words), seat: None, cutoff: cutoff.max(by.since(name).map(|since| since + 1)), stop: None };
        stopped = stream_room(&file, name, at, &ask, line_cap, deadline, &mut Sink::Hits(&mut hits), &mut Vec::new());
        if stopped { break; }
    }
    (hits.kept.iter().filter_map(|((at, room, _), line)| Some((*at, rooms[*room].clone(), serde_json::from_str::<Row>(line).ok()?))).collect(), stopped)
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
        let (_lines, notes, code) = search_answer(&store, &settings, "needle", None, Some(pinned.as_slice()), None, None, None, false, false, None, None, false);
        assert_eq!(code, 0);
        assert!(notes.iter().any(|n| n.contains("devnull (unreadable)")), "search_answer must report non-regular /dev/null as unreadable fault, got notes={notes:?}");
    }

    #[test]
    fn search_answer_named_dangling_symlink_reports_unreadable_not_missing_room() {
        let scratch = Scratch::new("dangling");
        let store = scratch.store();
        let settings = store.settings();
        let target = scratch.0.join("does-not-exist.jsonl");
        let link = store.room_path("broken");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let pinned = [("broken".to_string(), link)];
        let (_lines, notes, code) = search_answer(&store, &settings, "needle", Some("broken"), Some(pinned.as_slice()), None, None, None, false, false, None, None, false);
        assert_eq!(code, 0, "dangling symlink room must report unreadable fault rather than refusing as absent, got notes={notes:?}");
        assert!(notes.iter().any(|n| n.contains("broken (unreadable)")), "expected unreadable fault for dangling symlink, got notes={notes:?}");
    }

    #[test]
    fn search_answer_named_shared_room_without_pinned_rooms_finds_rows() {
        let scratch = Scratch::new("shared-unpinned");
        fs::write(scratch.0.join("global/settings.json"), r#"{"chat.shared_rooms":["alpha=acme"]}"#).unwrap();
        let store = scratch.store();
        let settings = store.settings();
        let shared_path = crate::shared_rooms::effective_room_path(&store, &settings, "alpha");
        fs::create_dir_all(shared_path.parent().unwrap()).unwrap();
        let row = serde_json::json!({
            "id": "m1",
            "ts": "2026-12-28T18:00:00Z",
            "from": "seat-a",
            "room": "alpha",
            "text": "hello shared-needle world"
        });
        fs::write(&shared_path, format!("{row}\n")).unwrap();
        let (lines, notes, code) = search_answer(&store, &settings, "shared-needle", Some("alpha"), None, None, None, None, false, false, None, None, false);
        assert_eq!(code, 0, "shared room without pinned_rooms must search shared log, got notes={notes:?}");
        assert!(lines.iter().any(|l| l.contains("shared-needle")), "expected hit from shared room, got lines={lines:?} notes={notes:?}");

        let (_lines, absent_notes, absent_code) = search_answer(&store, &settings, "needle", Some("zzznotaroom"), None, None, None, None, false, false, None, None, false);
        assert_eq!(absent_code, 2, "truly absent room must still refuse with rc=2, got notes={absent_notes:?}");
        assert!(absent_notes.iter().any(|n| n.contains("no live room 'zzznotaroom' has a log")), "got notes={absent_notes:?}");
    }
}
