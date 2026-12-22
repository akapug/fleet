//! The `fleet q` books duty 8 owns by the ledger (ledger/duty8.jsonl `invocation:q:fleet q <book>`), reached through the words router
//! (fleetd-front words.rs: a duty map's q row names the duty a `fleet q <book>` call goes to). Books backed by mounted
//! resident projections (`helper-pool`, `asks`, `lane-end`, `lane-fill`, `idle-seat`) read directly from their live
//! mounted projections; books backed by on-disk ledgers (`places`, `paused-work`, `saiddone`, `acts`) fold directly from
//! their records at read time. Never an empty book that reads as "nothing there" when a source failed to read.

use crate::owner::py;
use crate::record::{s, Record, Row};
use crate::settings::Settings;
use crate::verbs::{obj, CLAIM_REF};
use crate::Tasks;
use fleetd_bones::ops_passes::acts::{ActClose, ActRecord, ActsProjection};
use fleetd_bones::work_passes::checks::{apply_saiddone_line, tally_saiddone, PromiseItem, SaidDoneState};
use fleetd_infra::duty::CliAnswer;
use fleetd_infra::time::UtcTimestamp;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

/// Live query closure for a mounted resident projection (`fleet q <book>`).
pub(crate) type BookReader = Arc<dyn Fn(&[String]) -> Vec<String> + Send + Sync>;

type MountedEntry = (PathBuf, &'static str, Weak<dyn Fn(&[String]) -> Vec<String> + Send + Sync>);
static MOUNTED: Mutex<Vec<MountedEntry>> = Mutex::new(Vec::new());

fn norm_root(root: &Path) -> PathBuf {
    std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf())
}

/// Bind a mounted resident projection's live query closure for `book` under `root`. Held via `Weak` so it drops
/// automatically when the resident's `Bones` clock drops.
pub(crate) fn register(root: &Path, book: &'static str, reader: &BookReader) {
    let key = norm_root(root);
    let mut held = MOUNTED.lock().unwrap_or_else(|e| e.into_inner());
    held.retain(|(p, b, w)| w.strong_count() > 0 && !(p == &key && *b == book));
    held.push((key, book, Arc::downgrade(reader)));
}

fn mounted(root: &Path, book: &str) -> Option<BookReader> {
    let key = norm_root(root);
    let mut held = MOUNTED.lock().unwrap_or_else(|e| e.into_inner());
    held.retain(|(_, _, w)| w.strong_count() > 0);
    held.iter()
        .rev()
        .find_map(|(p, b, w)| (p == &key && *b == book).then(|| w.upgrade()).flatten())
}

/// Every book this duty answers on `cli.run` (the words after `fleet q`).
pub const BOOKS: [&str; 9] = [
    "places",
    "paused-work",
    "helper-pool",
    "saiddone",
    "acts",
    "asks",
    "lane-end",
    "lane-fill",
    "idle-seat",
];

const CLOSED: [&str; 2] = ["done", "abandoned"];

/// `fleet q <book> [args]` for one of BOOKS.
pub fn q(t: &Tasks, st: &Settings, book: &str, args: &[String]) -> CliAnswer {
    if book == "helper-pool" {
        if let Some(reader) = t.pool_reader() {
            return CliAnswer::out(0, reader(args));
        }
    }
    if book == "asks" {
        if let Some(reader) = t.asks_reader().or_else(|| mounted(t.root(), "asks")) {
            return CliAnswer::out(0, reader(args));
        }
        return CliAnswer::refuse(
            1,
            "fleet q asks: the asks projection is not mounted on this resident".to_owned(),
        );
    }
    if matches!(book, "helper-pool" | "lane-end" | "lane-fill" | "idle-seat") {
        if let Some(reader) = mounted(t.root(), book) {
            return CliAnswer::out(0, reader(args));
        }
        return CliAnswer::refuse(
            1,
            format!("fleet q {book}: the {book} projection is not mounted on this resident"),
        );
    }
    let at = crate::clock::now();
    if book == "saiddone" {
        return saiddone_book(t, args, at);
    }
    if book == "acts" {
        return acts_book(t, args, at);
    }
    let union = (book == "paused-work").then(|| t.union_rows(st));
    let read = t.with_record(|rec| {
        rec.refresh()
            .map_err(|why| format!("the native task record could not be read safely ({why})"))?;
        if book == "paused-work" {
            Ok(match union.as_ref() {
                Some(Ok(rows)) => crate::paused::book_with_union(rec, Some(rows), st, t.root(), at),
                Some(Err(why)) => {
                    let mut lines = crate::paused::book(rec, st, t.root(), at);
                    lines.push(format!("  UNKNOWN routed task union: {why}"));
                    lines
                }
                None => crate::paused::book(rec, st, t.root(), at),
            })
        } else {
            places(rec, st, t.root(), args, at)
        }
    });
    match read {
        Ok(lines) => CliAnswer::out(0, lines),
        // A record or ledger that did not read is UNKNOWN, never an empty book.
        Err(why) => CliAnswer::refuse(1, format!("fleet q {book}: {why}")),
    }
}

fn saiddone_turns_read(root: &Path, seat: &str, now: f64, hours: i64) -> Option<(i64, i64)> {
    if seat.is_empty() || seat == "." || seat == ".." || seat.contains(['/', '\\', '\0']) {
        return None;
    }
    let path = root.join(".state").join("said-done").join(format!("{seat}.json"));
    let (bytes, _) = fleetd_infra::fs::read_no_follow(&path, 1 << 20, false).ok()?;
    let doc: Value = fleetd_infra::json::decode(&bytes).ok()?;
    let obj = doc.as_object()?;
    let floor = (now / 3600.0).floor() as i64 - hours;
    let in_window: i64 = obj
        .get("hours")
        .and_then(Value::as_object)
        .map(|hmap| {
            hmap.iter()
                .filter_map(|(k, v)| {
                    let hr = k.parse::<i64>().ok()?;
                    (hr > floor).then(|| v.as_i64().unwrap_or(0))
                })
                .sum()
        })
        .unwrap_or(0);
    let total = obj.get("turns").and_then(Value::as_i64).unwrap_or(0);
    Some((in_window, total))
}

fn clip_sentence(text: &str, width: usize) -> String {
    let flat: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= width {
        flat
    } else {
        format!("{}...", flat.chars().take(width.saturating_sub(3)).collect::<String>())
    }
}

fn fmt_median(m: Option<f64>) -> String {
    match m {
        None => "-".to_owned(),
        Some(v) => crate::owner::posture::pct_g(v),
    }
}

fn saiddone_book(t: &Tasks, args: &[String], at: f64) -> CliAnswer {
    let vals = crate::resident::values(t.root());
    let days = vals
        .get("saiddone.window_days")
        .and_then(Value::as_i64)
        .unwrap_or(7)
        .max(1);
    let shown = vals
        .get("saiddone.oldest_shown")
        .and_then(Value::as_u64)
        .unwrap_or(3) as usize;
    let width = vals
        .get("saiddone.sentence_chars")
        .and_then(Value::as_u64)
        .unwrap_or(140)
        .max(1) as usize;
    let only = args
        .iter()
        .position(|a| a == "--seat")
        .and_then(|i| args.get(i + 1))
        .map(String::as_str);

    let ledger = t.root().join(".state").join("said-done.jsonl");
    let mut state = SaidDoneState::default();
    let window_s = days as f64 * 86_400.0;
    match fleetd_infra::fs::open_no_follow(&ledger, std::fs::OpenOptions::new().read(true), true) {
        Ok(file) => {
            let meta = match file.metadata() {
                Ok(m) if m.is_file() => m,
                Ok(_) => {
                    return CliAnswer::refuse(
                        1,
                        format!("fleet q saiddone: UNKNOWN: {} is not a regular file", ledger.display()),
                    );
                }
                Err(e) => {
                    return CliAnswer::refuse(
                        1,
                        format!("fleet q saiddone: UNKNOWN: {} did not read ({e})", ledger.display()),
                    );
                }
            };
            let read = fleetd_infra::lines::Lines::new(&file, 0).for_each(|line| {
                if !line.terminated || line.over_long {
                    return;
                }
                let text = String::from_utf8_lossy(line.bytes());
                apply_saiddone_line(&mut state, text.trim_end_matches('\r'), at, window_s);
            });
            if meta.len() >= fleetd_infra::fs::COLD_FADVISE_BYTES {
                fleetd_infra::fs::fadvise_dontneed(&file);
            }
            if let Err(e) = read {
                return CliAnswer::refuse(
                    1,
                    format!("fleet q saiddone: UNKNOWN: {} did not read ({e})", ledger.display()),
                );
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return CliAnswer::refuse(
                1,
                format!("fleet q saiddone: UNKNOWN: {} did not read ({e})", ledger.display()),
            );
        }
    }

    let state_root = t.state_root();
    let seats_dir = state_root.join("seats");
    let (members, roster_why) = if seats_dir.is_dir() {
        let reg = fleetd_seats::record::Register::new(seats_dir.clone(), seats_dir);
        match reg.members() {
            Ok(m) => (m, None),
            Err(e) => (BTreeMap::new(), Some(format!("roster unread: {e}"))),
        }
    } else {
        (BTreeMap::new(), None)
    };

    let mut seats: BTreeSet<String> = state.seats.keys().cloned().collect();
    seats.extend(members.keys().cloned());

    let mut out = vec![format!(
        "said versus done (each seat's own replies, read at Stop; 24h | {days}d):"
    )];
    for seat in seats {
        if only.is_some_and(|w| w != seat) {
            continue;
        }
        if let Some(rec) = members.get(&seat) {
            let rec_map = serde_json::to_value(rec)
                .ok()
                .and_then(|v| v.as_object().cloned());
            let harness = rec_map
                .as_ref()
                .and_then(|m| m.get("harness"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if !harness.is_empty() && fleetd_seats::recipe::hookless(harness, rec_map.as_ref()) {
                out.push(format!(
                    "  {seat}: UNREAD (its harness runs no fleet hook, so no Stop reaches fleet and no transcript of it is read)"
                ));
                continue;
            }
        }
        let read = saiddone_turns_read(t.root(), &seat, at, days * 24);
        let day_read = saiddone_turns_read(t.root(), &seat, at, 24);
        let Some((win_turns, total_turns)) = read.filter(|(w, _)| *w > 0) else {
            out.push(format!("  {seat}: UNREAD (no Stop read in {days}d)"));
            continue;
        };
        let empty = BTreeMap::new();
        let items = state.seats.get(&seat).unwrap_or(&empty);
        let a = tally_saiddone(items, at - 86_400.0);
        let b = tally_saiddone(items, at - days as f64 * 86_400.0);
        let med = format!(
            "median {} | {} turns later",
            fmt_median(a.median),
            fmt_median(b.median)
        );
        let plans = if b.plan > 0 {
            format!(", plans {} | {}", a.plan, b.plan)
        } else {
            String::new()
        };
        out.push(format!(
            "  {seat}: turns read {} | {win_turns}; promises {} | {}: started same turn {} | {}, later {} | {} ({med}), waiting {} | {}, never started {} | {}{plans}",
            day_read.map_or(0, |(d, _)| d),
            a.made,
            b.made,
            a.same,
            b.same,
            a.later,
            b.later,
            a.waiting,
            b.waiting,
            a.never,
            b.never,
        ));
        let mut never: Vec<&PromiseItem> = items
            .values()
            .filter(|i| {
                i.at.is_some_and(|ts| ts >= at - days as f64 * 86_400.0)
                    && i.state.as_deref() == Some("unstarted")
                    && i.started_at.is_none()
            })
            .collect();
        never.sort_by(|x, y| {
            x.at.unwrap_or(0.0)
                .partial_cmp(&y.at.unwrap_or(0.0))
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        for item in never.into_iter().take(shown) {
            let ago = item
                .turn
                .map(|turn| total_turns - turn)
                .filter(|&d| d >= 0)
                .map(|d| format!(" ({d} turns ago)"))
                .unwrap_or_default();
            out.push(format!(
                "    oldest unstarted: {}{ago} \"{}\"",
                day_hm(item.at.map(Value::from).as_ref()),
                clip_sentence(item.sentence.as_deref().unwrap_or(""), width)
            ));
        }
    }
    if let Some(why) = roster_why {
        out.push(format!("  {why}"));
    }
    CliAnswer::out(0, out)
}

fn cites_task_id(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut pos = 0;
    while let Some(rel) = text[pos..].find("task/") {
        let start = pos + rel;
        let prev_ok = start == 0
            || !matches!(
                bytes[start - 1],
                b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_' | b'/' | b'.' | b'-'
            );
        let digits_start = start + 5;
        let mut end = digits_start;
        while end < bytes.len() && bytes[end].is_ascii_digit() {
            end += 1;
        }
        let next_ok = end == bytes.len()
            || !matches!(bytes[end], b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_');
        if prev_ok && end > digits_start && next_ok {
            return true;
        }
        pos = digits_start;
    }
    false
}

fn valid_act_seat(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else { return false };
    (first.is_ascii_lowercase() || first.is_ascii_digit())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-'))
}

pub(crate) fn act_recipients(row: &Map<String, Value>, law: &fleetd_chat::needs_act::Law<'_>) -> Vec<String> {
    let mut pairs: Vec<(String, String)> = Vec::new();
    if let Some(dm) = row.get("dm").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        pairs.push((dm.to_owned(), dm.to_owned()));
    } else {
        if let Some(addrs) = row.get("addressees").and_then(Value::as_array) {
            for cap in addrs.iter().filter_map(Value::as_object) {
                if crate::owner::truthy(cap.get("error")) {
                    continue;
                }
                let raw = cap.get("raw").and_then(Value::as_str).unwrap_or("");
                let canon = cap
                    .get("canonical")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(raw);
                if !canon.is_empty() {
                    pairs.push((canon.to_owned(), raw.to_owned()));
                }
            }
        } else if let Some(text) = row.get("text").and_then(Value::as_str) {
            let lead = fleetd_chat::address::lead_tokens(text);
            for tok in fleetd_chat::address::addressee_tokens(&lead) {
                pairs.push((tok.clone(), tok));
            }
        }
        if let Some(rfrom) = row.get("rfrom").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            pairs.push((rfrom.to_owned(), rfrom.to_owned()));
        }
    }
    let sender = row
        .get("from")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_lowercase();
    let mut out = Vec::new();
    for (name, raw) in pairs {
        let key = name.trim().to_lowercase();
        if key.is_empty()
            || out.contains(&key)
            || matches!(key.as_str(), "all" | "fleet" | "everyone")
            || key == sender
            || !valid_act_seat(&key)
        {
            continue;
        }
        let mut names = vec![name];
        if !raw.is_empty() {
            names.push(raw);
        }
        if law.needs_act(row, &names) {
            out.push(key);
        }
    }
    out
}

fn acts_book(t: &Tasks, args: &[String], at: f64) -> CliAnswer {
    let vals = crate::resident::values(t.root());
    let listed = vals
        .get("bones.acts.listed")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let evidence = vals
        .get("chat.ack_done_needs_evidence")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let horizon_s = vals
        .get("bones.acts.horizon_hours")
        .and_then(Value::as_f64)
        .unwrap_or(72.0)
        .max(0.1)
        * 3600.0;
    let since = vals
        .get("bones.acts.since")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(crate::clock::parse_stamp)
        .unwrap_or(0.0);
    let tail_bytes = vals
        .get("bones.asks.scan_tail_bytes")
        .and_then(Value::as_f64)
        .unwrap_or(262_144.0)
        .max(1024.0) as u64;

    let chat_dir = t
        .custody_domain()
        .map(|d| d.chat_dir)
        .unwrap_or_else(|| t.root().join("chat"));
    let files = match crate::resident::asks::room_files(&chat_dir) {
        Ok(f) => f,
        Err(why) => {
            return CliAnswer::refuse(1, format!("fleet q acts: chat rooms did not read ({why})"));
        }
    };
    let back_s = 2.0 * horizon_s;
    let mut batch: Vec<(f64, String, Map<String, Value>)> = Vec::new();
    for (room, path) in files {
        match crate::resident::asks::read_new_lines(&path, None, at, back_s, tail_bytes) {
            Ok(Some((_, lines))) => {
                for line in lines {
                    let Ok(Value::Object(row)) = serde_json::from_str::<Value>(&line) else {
                        continue;
                    };
                    let row_at = row
                        .get("ts")
                        .and_then(Value::as_str)
                        .and_then(UtcTimestamp::parse_rfc3339)
                        .map_or(at, |ts| ts.as_unix_f64());
                    batch.push((row_at, room.clone(), row));
                }
            }
            Ok(None) => {}
            Err(why) => {
                return CliAnswer::refuse(1, format!("fleet q acts: chat rooms did not read ({why})"));
            }
        }
    }
    batch.sort_by(|a, b| a.0.total_cmp(&b.0));

    let chat_settings = fleetd_chat::settings::Settings::new(t.root());
    let law = fleetd_chat::needs_act::Law::of(&chat_settings);
    let mut proj = ActsProjection::default();
    for (row_at, room, row) in batch {
        let (Some(rid), Some(frm)) = (
            row.get("id").and_then(Value::as_str),
            row.get("from").and_then(Value::as_str),
        ) else {
            continue;
        };
        if let Some(closes) = row.get("closes").and_then(Value::as_object) {
            if frm.trim().eq_ignore_ascii_case("ask-close") {
                if let (Some(ask), Some(by)) = (
                    closes.get("ask").and_then(Value::as_str),
                    closes.get("by").and_then(Value::as_str),
                ) {
                    let ev: String = closes
                        .get("evidence")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .chars()
                        .take(200)
                        .collect();
                    proj.apply_closed(
                        ask,
                        ActClose {
                            by: by.to_owned(),
                            evidence: ev,
                            row: rid.to_owned(),
                            at: row_at,
                        },
                        horizon_s,
                    );
                }
            }
            continue;
        }
        if !listed || !evidence {
            continue;
        }
        let Some(text) = row.get("text").and_then(Value::as_str) else {
            continue;
        };
        if crate::owner::truthy(row.get("react"))
            || crate::owner::truthy(row.get("ack"))
            || crate::owner::truthy(row.get("ambient"))
        {
            continue;
        }
        if row_at < since
            || fleetd_chat::needs_act::sender_is_machine(&row)
            || !fleetd_chat::address::declared_act(text)
            || cites_task_id(text)
        {
            continue;
        }
        let to = act_recipients(&row, &law);
        if to.is_empty() {
            continue;
        }
        let head: String = text.split('\n').next().unwrap_or("").chars().take(160).collect();
        proj.apply_posted(
            ActRecord {
                id: rid.to_owned(),
                from: frm.to_owned(),
                to,
                room,
                dm: crate::owner::truthy(row.get("dm")),
                head,
                at: row_at,
                closed: BTreeMap::new(),
            },
            horizon_s,
        );
    }
    CliAnswer::out(0, proj.query(args, at, horizon_s))
}

fn outcome(line: &str) -> Option<Row> {
    let row: Row = fleetd_infra::json::decode(line.as_bytes()).ok()?;
    row.get("at").filter(|a| a.is_number())?;
    Some(row)
}

fn day_hm(v: Option<&Value>) -> String {
    let stamp = crate::clock::iso(v.and_then(Value::as_f64).unwrap_or(0.0));
    if stamp.len() < 16 {
        return stamp;
    }
    format!("{} {}Z", &stamp[5..10], &stamp[11..16])
}

fn pad(s: &str, n: usize) -> String {
    format!("{s}{}", " ".repeat(n.saturating_sub(s.chars().count())))
}

fn held_by(row: &Row) -> Option<String> {
    row.get("refs")?.as_array()?.iter().find_map(|r| {
        let r = py(Some(r));
        r.strip_prefix(CLAIM_REF).map(str::to_owned)
    })
}

pub(crate) fn places(
    rec: &Record,
    st: &Settings,
    root: &Path,
    args: &[String],
    at: f64,
) -> Result<Vec<String>, String> {
    let seat = args
        .iter()
        .position(|a| a == "--seat")
        .and_then(|i| args.get(i + 1))
        .map(String::as_str);
    let show_all = args.iter().any(|a| a == "--all");
    let ledger = root.join(&st.places_ledger_file);
    let ledger = fleetd_infra::fs::shared_target(&ledger)
        .map_err(|e| format!("the door's ledger does not read ({e})"))?;
    let (mut acts, mut refusals) = (0usize, VecDeque::new());
    match fleetd_infra::fs::open_no_follow(&ledger, std::fs::OpenOptions::new().read(true), true) {
        Ok(file) => {
            let meta = file.metadata().map_err(|e| format!("the door's ledger {} does not read ({e})", ledger.display()))?;
            if !meta.is_file() {
                return Err(format!("the door's ledger {} is not a regular file", ledger.display()));
            }
            let read = fleetd_infra::lines::Lines::new(&file, 0).for_each(|line| {
                if !line.terminated || line.over_long {
                    return;
                }
                let text = String::from_utf8_lossy(line.bytes());
                if let Some(row) = outcome(text.trim_end_matches('\r')) {
                    acts += 1;
                    if !crate::owner::truthy(row.get("ok")) {
                        if refusals.len() == st.places_book_refusals {
                            refusals.pop_front();
                        }
                        refusals.push_back(row);
                    }
                }
            });
            if meta.len() >= fleetd_infra::fs::COLD_FADVISE_BYTES {
                fleetd_infra::fs::fadvise_dontneed(&file);
            }
            read.map_err(|e| format!("the door's ledger {} does not read ({e})", ledger.display()))?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("the door's ledger {} does not read ({e})", ledger.display())),
    }
    let empty = Row::new();
    let mut ids: Vec<&String> = rec.ever_placed().collect();
    ids.sort();
    let (mut by_seat, mut held, mut ended): (
        BTreeMap<String, Vec<String>>,
        Vec<String>,
        Vec<String>,
    ) = Default::default();
    for rid in ids {
        let Some(row) = rec.get(rid) else { continue };
        let placed = obj(row, "placed").unwrap_or(&empty);
        let holder = held_by(row);
        let p = |k: &str| py(placed.get(k));
        if CLOSED.contains(&s(row, "state")) {
            if show_all {
                let on = Some(s(placed, "seat"))
                    .filter(|x| !x.is_empty())
                    .unwrap_or("-");
                ended.push(format!(
                    "  {} closed ({}); last placement {} on {on}",
                    pad(rid, 12),
                    s(row, "state"),
                    p("key")
                ));
            }
            continue;
        }
        let state = s(placed, "state");
        if state == "held" {
            held.push(format!(
                "  {} HELD since {} by {} ({}): {}",
                pad(rid, 12),
                day_hm(placed.get("at")),
                p("by"),
                p("key"),
                p("why")
            ));
            continue;
        }
        let on_seat = holder.as_deref().filter(|h| *h == s(placed, "seat"));
        if matches!(state, "placed" | "picked") && on_seat.is_some() {
            let until = placed.get("until").and_then(Value::as_f64).unwrap_or(0.0);
            let how = if state == "placed" {
                if until <= at {
                    format!(
                        "LAPSED unpicked at {} (holds no room; the next door act or claim drops it)",
                        day_hm(Some(&Value::from(until)))
                    )
                } else {
                    format!(
                        "placed, waits for pick-up until {}",
                        day_hm(Some(&Value::from(until)))
                    )
                }
            } else {
                format!(
                    "picked {}, renewal due by {}{}",
                    day_hm(placed.get("picked")),
                    day_hm(Some(&Value::from(until))),
                    if until <= at {
                        " (PAST: holds only while a lane of the seat runs it)"
                    } else {
                        ""
                    }
                )
            };
            let moved = match placed.get("from") {
                Some(v) if crate::owner::truthy(Some(v)) => format!(", moved from {}", py(Some(v))),
                _ => String::new(),
            };
            by_seat
                .entry(holder.clone().unwrap_or_default())
                .or_default()
                .push(format!(
                    "    {} {} since {} by {} as {}{moved}: {how}",
                    pad(rid, 12),
                    p("key"),
                    day_hm(placed.get("at")),
                    p("by"),
                    p("role")
                ));
        } else if let Some(h) = &holder {
            by_seat.entry(h.clone()).or_default().push(format!(
                "    {} the seat's own claim (no placement), open",
                pad(rid, 12)
            ));
        } else if show_all && matches!(state, "released" | "lapsed") {
            let why = match placed.get("why") {
                Some(v) if crate::owner::truthy(Some(v)) => format!(": {}", py(Some(v))),
                _ => String::new(),
            };
            ended.push(format!(
                "  {} {state} ({}, was on {}){why}",
                pad(rid, 12),
                p("key"),
                p("seat")
            ));
        }
    }
    let seats: Vec<&String> = by_seat
        .keys()
        .filter(|s| seat.is_none_or(|w| w == s.as_str()))
        .collect();
    let refusals: Vec<&Row> = refusals
        .iter()
        .filter(|r| seat.is_none_or(|w| r.get("seat").and_then(Value::as_str) == Some(w)))
        .collect();
    let stale: Vec<&&Row> = refusals
        .iter()
        .filter(|r| s(r, "refusal") == "stale-sensor")
        .collect();
    let mut out = vec![format!(
        "places: {} open claim(s) on {} seat(s), {} held, {} refusal(s) kept of {acts} door act(s) read",
        seats.iter().map(|s| by_seat[*s].len()).sum::<usize>(),
        seats.len(),
        held.len(),
        refusals.len()
    )];
    out.extend(placer(st));
    for s in &seats {
        out.push(format!("  {s} holds {}:", by_seat[*s].len()));
        out.extend(by_seat[*s].iter().cloned());
    }
    if !held.is_empty() && seat.is_none() {
        out.push("  held (no seat fits):".into());
        out.extend(held);
    }
    if !refusals.is_empty() {
        out.push("  refused (latest last):".into());
        for r in &refusals {
            let on = match r.get("seat") {
                Some(v) if crate::owner::truthy(Some(v)) => format!(" on {}", py(Some(v))),
                _ => String::new(),
            };
            out.push(format!(
                "    {} {} {} {}{on} by {}: {}",
                day_hm(r.get("at")),
                pad(&py(r.get("refusal")), 17),
                py(r.get("act")),
                py(r.get("row")),
                py(r.get("by")),
                py(r.get("why"))
            ));
        }
    }
    out.push(format!(
        "  stale readings refused: {}{}",
        stale.len(),
        stale
            .last()
            .map(|r| format!(" (latest: {})", py(r.get("why"))))
            .unwrap_or_default()
    ));
    if !ended.is_empty() {
        out.push("  ended:".into());
        out.extend(ended);
    }
    Ok(out)
}

fn placer(st: &Settings) -> Vec<String> {
    crate::placer::book_header(&st.places_projects, &st.places_placer_role, &st.places_briefs, st.places_placer_window_s, st.places_placer_rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saiddone_streams_ledger_over_64_mib_cap() {
        use std::io::{Seek as _, SeekFrom, Write as _};
        let dir = std::env::temp_dir().join(format!("g5-saiddone-over64m-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".state/said-done")).unwrap();
        let now: f64 = 1_796_500_000.0;
        let hr = (now / 3600.0).floor() as i64;
        let turns_doc = serde_json::json!({"turns": 3, "hours": {hr.to_string(): 1}});
        std::fs::write(dir.join(".state/said-done/seat-a.json"), turns_doc.to_string()).unwrap();
        let ledger = dir.join(".state/said-done.jsonl");
        let mut f = std::fs::File::create(&ledger).unwrap();
        f.set_len(64 << 20).unwrap();
        f.seek(SeekFrom::End(0)).unwrap();
        let row = serde_json::json!({
            "kind": "said",
            "id": "p1",
            "seat": "seat-a",
            "at": now - 60.0,
            "state": "unstarted",
            "turn": 2,
            "sentence": "I will stream past 64 MiB",
        });
        writeln!(f, "\n{row}").unwrap();
        drop(f);
        let tasks = Tasks::open(&dir);
        let ans = saiddone_book(&tasks, &[], now);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(ans.rc, 0, "saiddone over 64 MiB must stream: {ans:?}");
        let joined = ans.lines.join("\n");
        assert!(joined.contains("I will stream past 64 MiB"), "missing trailing row: {joined}");
    }
}
