//! The `fleet q` books duty 8 owns by the ledger (ledger/duty8.jsonl `invocation:q:fleet q <book>`), reached through the words router
//! (fleetd-front words.rs: a duty map's q row names the duty a `fleet q <book>` call goes to). Books backed by mounted
//! resident projections (`asks`, `lane-end`, `lane-fill`, `idle-seat`) read directly from their live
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
use fleetd_infra::filecache::FileStamp;
use fleetd_infra::fs::open_no_follow;
use fleetd_infra::time::UtcTimestamp;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{Seek, SeekFrom};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::UNIX_EPOCH;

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
pub const BOOKS: [&str; 8] = [
    "places",
    "paused-work",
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
    if book == "asks" {
        if let Some(reader) = t.asks_reader().or_else(|| mounted(t.root(), "asks")) {
            return CliAnswer::out(0, reader(args));
        }
        return CliAnswer::refuse(
            1,
            "fleet q asks: the asks projection is not mounted on this resident".to_owned(),
        );
    }
    if matches!(book, "lane-end" | "lane-fill" | "idle-seat") {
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
        return saiddone_book(t, st, args, at);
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
                Some(Ok(rows)) => crate::paused::book_with_union(rec, Some(rows), st, t.root(), &t.state_root(), at),
                Some(Err(why)) => {
                    let mut lines = crate::paused::book(rec, st, t.root(), &t.state_root(), at);
                    lines.push(format!("  UNKNOWN routed task union: {why}"));
                    lines
                }
                None => crate::paused::book(rec, st, t.root(), &t.state_root(), at),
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

/// `fleet q saiddone [--seat S]` or `fleet q saiddone --plans [--since YYYY-MM-DD] [--until YYYY-MM-DD] [--file PATH] [--repo PATH]`.
fn saiddone_book(t: &Tasks, st: &Settings, args: &[String], at: f64) -> CliAnswer {
    if args.iter().any(|a| a == "--plans" || a == "--plan") {
        return saiddone_plans_book(t, st, args);
    }
    /// Days of said-done ledger history folded into `fleet q saiddone` (formerly `saiddone.window_days`).
    const SAIDDONE_WINDOW_DAYS: i64 = 7;
    /// Maximum oldest unstarted promises listed per seat (formerly `saiddone.oldest_shown`).
    const SAIDDONE_OLDEST_SHOWN: usize = 3;
    /// Maximum sentence characters shown per promise line (formerly `saiddone.sentence_chars`).
    const SAIDDONE_SENTENCE_CHARS: usize = 220;
    let days = SAIDDONE_WINDOW_DAYS;
    let shown = SAIDDONE_OLDEST_SHOWN;
    let width = SAIDDONE_SENTENCE_CHARS;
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

fn saiddone_plans_book(t: &Tasks, st: &Settings, args: &[String]) -> CliAnswer {
    let flag = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).map(String::as_str);
    let Some(path) = flag("--file")
        .or_else(|| flag("--plans").filter(|v| !v.starts_with("--")))
        .or_else(|| flag("--plan").filter(|v| !v.starts_with("--")))
    else {
        return CliAnswer::refuse(2, "usage: fleet q saiddone --plans PLAN".into());
    };
    let union = match t.union_rows(st) {
        Ok(u) => u,
        Err(why) => return CliAnswer::refuse(1, format!("fleet q saiddone --plans: task rows did not read ({why})")),
    };
    match crate::resident::planparts::audit_plan(Path::new(path), &union.rows) {
        Ok(lines) => CliAnswer::out(0, lines),
        Err(why) => CliAnswer::refuse(1, format!("fleet q saiddone --plans: {why}")),
    }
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
        } else if let Some(text) = fleetd_infra::chat_lead::heard(row) {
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
    let text = fleetd_infra::chat_lead::heard(row).unwrap_or("");
    let named: Vec<String> = fleetd_chat::address::addressee_tokens(&fleetd_chat::address::lead_tokens(text)).iter().map(|t| t.to_lowercase()).collect();
    let (mut out, mut lead) = (Vec::new(), Vec::new());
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
        if !fleetd_chat::address::declared_fyi_for(text, &names) && law.needs_act(row, &names) {
            lead.push(names.iter().any(|n| named.contains(&n.trim().to_lowercase())));
            out.push(key);
        }
    }
    // An ask is for the seat its first words name; the author it replies to and a seat its text speaks of do not owe it.
    if lead.contains(&true) {
        let mut keep = lead.into_iter();
        out.retain(|_| keep.next() == Some(true));
    }
    out
}

fn acts_book(t: &Tasks, args: &[String], at: f64) -> CliAnswer {
    let vals = crate::resident::values(t.root());
    let horizon_s = acts_horizon_s(&vals);
    match acts_since(t, &vals, at, horizon_s, 2.0 * horizon_s) {
        Ok(proj) => CliAnswer::out(0, proj.query(args, at, horizon_s)),
        Err(why) => CliAnswer::refuse(1, format!("fleet q acts: chat rooms did not read ({why})")),
    }
}

/// The open `[ACT]` asks of `seat` posted within `lead.hand_ask_window_s` before `at`, newest first, as `{id, from}`: the work somebody just asked for, where the acts book's 72 h list also holds what nobody will close.
pub fn fresh_acts(t: &Tasks, seat: &str, at: f64) -> Result<Vec<Value>, String> {
    const HAND_ASK_WINDOW_S: f64 = 7200.0;
    let vals = crate::resident::values(t.root());
    let listed = pending_lists(t, seat)?;
    let proj = acts_since(t, &vals, at, acts_horizon_s(&vals), HAND_ASK_WINDOW_S)?;
    let open = proj.open_for(seat, at, HAND_ASK_WINDOW_S).into_iter().rev().filter(|r| listed.contains(&r.id));
    Ok(open.map(|r| serde_json::json!({"id": r.id, "from": r.from})).collect())
}

/// The ask ids `fleet chat pending` still owes `seat` an answer to: the INBOUND half of the verb's own read
/// (`Pending::comms_owed_rows`), the one rule of "open". An `Err` is the read's fault and never an empty list.
fn pending_lists(t: &Tasks, seat: &str) -> Result<BTreeSet<String>, String> {
    let store = t.chat_store();
    let chat = fleetd_chat::settings::Settings::new(t.root());
    let (_, rows, _) = fleetd_chat::pending::Pending { store: &store, settings: &chat }.comms_owed_rows(seat)?;
    Ok(rows.into_iter().map(|r| r.id).collect())
}

/// Hours of chat history scanned when folding open `[ACT]` asks.
const ACTS_HORIZON_HOURS: f64 = 72.0;
/// Whether unlinked `[ACT]` chat asks are listed as open work.
const ACTS_LISTED: bool = true;
/// Historical cutoff timestamp before which chat asks are ignored.
const ACTS_SINCE: &str = "2026-11-23T00:00:00Z";
/// Maximum tail bytes scanned per chat room when reading asks.
pub(crate) const ASKS_SCAN_TAIL_BYTES: u64 = 262_144;

fn acts_horizon_s(_vals: &Map<String, Value>) -> f64 {
    ACTS_HORIZON_HOURS * 3600.0
}

/// Maximum distinct chat room tails held in `ACTS_ROOMS_CACHE`.
const ACTS_ROOMS_MAX: usize = 512;
const ACTS_PROBE_LEN: usize = 64;

#[derive(Clone)]
struct ExtractedAsk {
    to: Vec<String>,
    dm: bool,
    head: String,
}

#[derive(Clone)]
enum ActEvent {
    Close {
        line_at: u64,
        row_at: Option<f64>,
        rid: String,
        ask: String,
        by: String,
        ev: String,
    },
    Row {
        line_at: u64,
        row_at: Option<f64>,
        rid: String,
        from: String,
        ask: Option<Box<ExtractedAsk>>,
    },
}

impl ActEvent {
    fn line_at(&self) -> u64 {
        match self {
            Self::Close { line_at, .. } | Self::Row { line_at, .. } => *line_at,
        }
    }

    fn row_at(&self) -> Option<f64> {
        match self {
            Self::Close { row_at, .. } | Self::Row { row_at, .. } => *row_at,
        }
    }
}



struct CachedActRoom {
    path: PathBuf,
    tail_bytes: u64,
    law_key: String,
    stamp: FileStamp,
    end_off: u64,
    head_probe: Vec<u8>,
    tail_probe: Vec<u8>,
    events: Arc<Vec<ActEvent>>,
}


/// Digest of every setting consulted by `needs_act::Law::needs_act` during `extract_act_event`,
/// so unrelated `settings.json` writes never bust `ACTS_ROOMS_CACHE` while any law change invalidates immediately.
fn acts_law_key(law: &fleetd_chat::needs_act::Law<'_>) -> String {
    let encoded = serde_json::json!([
        &law.owners,
        law.settings.flag("wake.broadcast_lead_only"),
        law.settings.flag("chat.lean"),
    ])
    .to_string();
    fleetd_infra::crypto::sha256_hex(encoded.as_bytes())
}

static ACTS_ROOMS_CACHE: OnceLock<Mutex<Vec<CachedActRoom>>> = OnceLock::new();

fn acts_rooms_cache() -> &'static Mutex<Vec<CachedActRoom>> {
    ACTS_ROOMS_CACHE.get_or_init(|| {
        Mutex::new(Vec::new())
    })
}

fn read_probe_pair(file: &File, end_off: u64) -> std::io::Result<(Vec<u8>, Vec<u8>)> {
    let head_len = end_off.min(ACTS_PROBE_LEN as u64) as usize;
    let mut head = vec![0u8; head_len];
    if head_len > 0 {
        file.read_exact_at(&mut head, 0)?;
    }
    let tail_start = end_off.saturating_sub(ACTS_PROBE_LEN as u64);
    let tail_len = (end_off - tail_start) as usize;
    let mut tail = vec![0u8; tail_len];
    if tail_len > 0 {
        file.read_exact_at(&mut tail, tail_start)?;
    }
    Ok((head, tail))
}

fn extract_act_event(line_at: u64, raw: &[u8], law: &fleetd_chat::needs_act::Law<'_>) -> Option<ActEvent> {
    let stripped = raw.strip_suffix(b"\r").unwrap_or(raw);
    if stripped.iter().all(u8::is_ascii_whitespace) {
        return None;
    }
    let Ok(Value::Object(row)) = serde_json::from_slice::<Value>(stripped) else {
        return None;
    };
    let (Some(rid), Some(frm)) = (
        row.get("id").and_then(Value::as_str),
        row.get("from").and_then(Value::as_str),
    ) else {
        return None;
    };
    let row_at = row
        .get("ts")
        .and_then(Value::as_str)
        .and_then(UtcTimestamp::parse_rfc3339)
        .map(UtcTimestamp::as_unix_f64);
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
                return Some(ActEvent::Close {
                    line_at,
                    row_at,
                    rid: rid.to_owned(),
                    ask: ask.to_owned(),
                    by: by.to_owned(),
                    ev,
                });
            }
        }
        return None;
    }
    let text = fleetd_infra::chat_lead::heard(&row)?;
    if crate::owner::truthy(row.get("react"))
        || crate::owner::truthy(row.get("ack"))
        || crate::owner::truthy(row.get("ambient"))
    {
        return None;
    }
    let ask = if !fleetd_chat::needs_act::sender_is_machine(&row)
        && fleetd_chat::address::declared_act(text)
        && !cites_task_id(text)
    {
        let to = act_recipients(&row, law);
        if to.is_empty() {
            None
        } else {
            let head: String = text.split('\n').next().unwrap_or("").chars().take(160).collect();
            Some(Box::new(ExtractedAsk {
                to,
                dm: crate::owner::truthy(row.get("dm")),
                head,
            }))
        }
    } else {
        None
    };
    ask.as_ref()?;
    Some(ActEvent::Row {
        line_at,
        row_at,
        rid: rid.to_owned(),
        from: frm.to_owned(),
        ask,
    })
}

fn scan_room_events(
    file: &mut File,
    start: u64,
    skip_first: bool,
    law: &fleetd_chat::needs_act::Law<'_>,
    out: &mut Vec<ActEvent>,
) -> std::io::Result<u64> {
    file.seek(SeekFrom::Start(start))?;
    let mut end_off = start;
    let mut skipped = false;
    fleetd_infra::lines::Lines::new(&*file, start).for_each(|line| {
        if !line.terminated {
            return;
        }
        end_off = line.at.saturating_add(line.len);
        if skip_first && !skipped {
            skipped = true;
            return;
        }
        if let Some(ev) = extract_act_event(line.at, line.bytes(), law) {
            out.push(ev);
        }
    })?;
    Ok(end_off)
}

#[allow(clippy::type_complexity)]
fn read_room_events_cached(
    path: &Path,
    at: f64,
    back_s: f64,
    tail_bytes: u64,
    law_key: &str,
    law: &fleetd_chat::needs_act::Law<'_>,
) -> Result<Option<(u64, Arc<Vec<ActEvent>>)>, String> {
    let pre_meta = match fs::symlink_metadata(path) {
        Ok(m) if m.is_file() => Some(m),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if let Some(c) = ACTS_ROOMS_CACHE.get() {
                c.lock().unwrap_or_else(|e| e.into_inner()).retain(|e| e.path != path);
            }
            return Ok(None);
        }
        _ => None,
    };
    if let Some(m) = &pre_meta {
        let mtime = m.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(at, |d| d.as_secs_f64());
        if at - mtime > back_s {
            return Ok(None);
        }
        let stamp = FileStamp::from_meta(m);
        if stamp.settled() {
            let mut held = acts_rooms_cache().lock().unwrap_or_else(|e| e.into_inner());
            if let Some(pos) = held.iter().position(|e| {
                e.path == path && e.tail_bytes == tail_bytes && e.law_key == law_key && e.stamp == stamp
            }) {
                fleetd_infra::filecache::touch(&mut held, pos);
                let top = held.last().expect("touched");
                return Ok(Some((top.stamp.len, Arc::clone(&top.events))));
            }
        }
    }

    let mut opts = OpenOptions::new();
    opts.read(true);
    let mut file = match open_no_follow(path, &mut opts, false) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("open {}: {e}", path.display())),
    };
    let meta = file.metadata().map_err(|e| format!("stat {}: {e}", path.display()))?;
    let mtime = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(at, |d| d.as_secs_f64());
    if at - mtime > back_s {
        return Ok(None);
    }
    let post_stamp = FileStamp::from_meta(&meta);
    let prior = acts_rooms_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .find(|e| {
            e.path == path
                && e.tail_bytes == tail_bytes
                && e.law_key == law_key
                && e.stamp.dev == post_stamp.dev
                && e.stamp.ino == post_stamp.ino
                && post_stamp.len >= e.end_off
        })
        .map(|e| (e.end_off, e.head_probe.clone(), e.tail_probe.clone(), Arc::clone(&e.events)));

    let (events, end_off) = if let Some((prev_end, prev_head, prev_tail, prev_events)) = prior {
        let probe_ok = read_probe_pair(&file, prev_end)
            .map(|(h, t)| h == prev_head && t == prev_tail)
            .unwrap_or(false);
        if probe_ok && post_stamp.len == prev_end {
            if let Ok(mut held) = acts_rooms_cache().lock() {
                if let Some(pos) = held.iter().position(|e| {
                    e.path == path && e.tail_bytes == tail_bytes && e.law_key == law_key
                }) {
                    held[pos].stamp = post_stamp;
                    fleetd_infra::filecache::touch(&mut held, pos);
                }
            }
            return Ok(Some((post_stamp.len, prev_events)));
        }
        if probe_ok {
            let mut next = (*prev_events).clone();
            let new_end = scan_room_events(&mut file, prev_end, false, law, &mut next)
                .map_err(|e| format!("read {}: {e}", path.display()))?;
            let min_start = post_stamp.len.saturating_sub(tail_bytes);
            if min_start > 0 {
                next.retain(|ev| ev.line_at() > min_start);
            }
            (Arc::new(next), new_end)
        } else {
            let start = post_stamp.len.saturating_sub(tail_bytes);
            let mut fresh = Vec::new();
            let new_end = scan_room_events(&mut file, start, start > 0, law, &mut fresh)
                .map_err(|e| format!("read {}: {e}", path.display()))?;
            (Arc::new(fresh), new_end)
        }
    } else {
        let start = post_stamp.len.saturating_sub(tail_bytes);
        let mut fresh = Vec::new();
        let new_end = scan_room_events(&mut file, start, start > 0, law, &mut fresh)
            .map_err(|e| format!("read {}: {e}", path.display()))?;
        (Arc::new(fresh), new_end)
    };

    if let Ok((head_probe, tail_probe)) = read_probe_pair(&file, end_off) {
        let mut held = acts_rooms_cache().lock().unwrap_or_else(|e| e.into_inner());
        fleetd_infra::filecache::hold_newest(
            &mut held,
            ACTS_ROOMS_MAX,
            CachedActRoom {
                path: path.to_path_buf(),
                tail_bytes,
                law_key: law_key.to_owned(),
                stamp: post_stamp,
                end_off,
                head_probe,
                tail_probe,
                events: Arc::clone(&events),
            },
            |a, b| a.path == b.path && a.tail_bytes == b.tail_bytes,
        );
    }
    Ok(Some((post_stamp.len, events)))
}

/// The chat rooms' last `back_s` seconds folded into asks and their closes; Err names the room that did not read.
fn acts_since(t: &Tasks, _vals: &Map<String, Value>, at: f64, horizon_s: f64, back_s: f64) -> Result<ActsProjection, String> {
    let listed = ACTS_LISTED;
    let evidence = true;
    let since = crate::clock::parse_stamp(ACTS_SINCE).unwrap_or(0.0);
    let tail_bytes = ASKS_SCAN_TAIL_BYTES;

    let chat_settings = fleetd_chat::settings::Settings::new(t.root());
    let law = fleetd_chat::needs_act::Law::of(&chat_settings);
    let law_key = acts_law_key(&law);

    let chat_dir = t.chat_dir();
    let files = crate::resident::asks::room_files(&chat_dir).map_err(|why| why.to_string())?;
    let mut batch: Vec<(f64, String, ActEvent)> = Vec::new();
    for (room, path) in files {
        let Some((file_len, events)) = read_room_events_cached(
            &path,
            at,
            back_s,
            tail_bytes,
            &law_key,
            &law,
        )?
        else {
            continue;
        };
        let min_start = file_len.saturating_sub(tail_bytes);
        for ev in events.iter() {
            if min_start > 0 && ev.line_at() <= min_start {
                continue;
            }
            batch.push((ev.row_at().unwrap_or(at), room.clone(), ev.clone()));
        }
    }
    batch.sort_by(|a, b| a.0.total_cmp(&b.0));

    let mut proj = ActsProjection::default();
    for (row_at, room, ev) in batch {
        match ev {
            ActEvent::Close { rid, ask, by, ev, .. } => {
                proj.apply_closed(
                    &ask,
                    ActClose { by, evidence: ev, row: rid, at: row_at },
                    horizon_s,
                );
            }
            ActEvent::Row { rid, from, ask, .. } => {
                if !listed || !evidence {
                    continue;
                }
                if row_at < since {
                    continue;
                }
                if let Some(ask) = ask {
                    proj.apply_posted(
                        ActRecord {
                            id: rid,
                            from,
                            to: ask.to,
                            room,
                            dm: ask.dm,
                            head: ask.head,
                            at: row_at,
                            closed: BTreeMap::new(),
                        },
                        horizon_s,
                    );
                }
            }
        }
    }
    Ok(proj)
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
        let full_row;
        let row = if show_all && CLOSED.contains(&s(row, "state")) && rec.is_cold(rid) {
            full_row = rec.full(rid)?;
            full_row.as_ref().unwrap_or(row)
        } else {
            row
        };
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
    out.extend(door(st));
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

/// The door's switch: the projects `places.projects` opens it for and their seats, and each word it ignores.
fn door(st: &Settings) -> Vec<String> {
    let (mut on, mut ignored) = (BTreeMap::new(), Vec::new());
    for word in st.places_projects.iter().map(|w| w.trim()).filter(|w| !w.is_empty()) {
        match word.split_once('=') {
            Some((name, rest)) if !name.trim().is_empty() => {
                on.insert(name.trim(), rest.trim());
            }
            _ => ignored.push(word),
        }
    }
    let mut out = vec![if on.is_empty() {
        "  door: OFF (places.projects switches no project on)".to_owned()
    } else {
        let on: Vec<String> = on.iter().map(|(p, seats)| format!("{p} ({})", if seats.is_empty() { "no seat" } else { seats })).collect();
        format!("  door: on for {}", on.join("; "))
    }];
    if !ignored.is_empty() {
        out.push(format!("  places.projects IGNORES {}: a word is `project=seat+seat`, the project as a row's tag reads it", ignored.join(", ")));
    }
    out
}

#[cfg(test)]
mod acts_cache_tests {
    use super::*;
    use serde_json::json;
    use std::time::{Duration, SystemTime};

    /// danger: stuck: unrelated settings.json writes bust ACTS_ROOMS_CACHE and force fresh_acts to re-read multi-MiB chat rooms on PostToolUse
    #[test]
    fn fresh_acts_cache_survives_unrelated_settings_write_and_invalidates_on_law_change() {
        let dir = std::env::temp_dir().join(format!("fleet-books-acts-law-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let sp = dir.join("settings.json");
        let old = SystemTime::now() - Duration::from_secs(10);
        fs::write(&sp, json!({"chat.owner_names": ["alice"]}).to_string()).unwrap();
        File::options().write(true).open(&sp).unwrap().set_modified(old).unwrap();

        let tasks = Tasks::open(&dir);
        let chat_dir = tasks.chat_dir();
        fs::create_dir_all(&chat_dir).unwrap();
        // The roster `fleet chat pending` reads its seats from: no seat named here, no row is owed to anyone.
        fs::write(chat_dir.join(".roster.json"), json!({"seat-a": {}, "bob": {}, "carol": {}}).to_string()).unwrap();
        let room = chat_dir.join("room-a.jsonl");
        let ts = "2026-12-25T10:00:00Z";
        let at = UtcTimestamp::parse_rfc3339("2026-12-25T10:01:00Z").unwrap().as_unix_f64();
        let pad = json!({"id": "pad", "ts": ts, "from": "bot", "text": "x".repeat(400)}).to_string();
        let mut body = String::with_capacity(260_000);
        for _ in 0..550 {
            body.push_str(&pad);
            body.push('\n');
        }
        let addrs = json!([{"raw": "seat-a", "canonical": "seat-a", "membership": "JOINED"}]);
        body.push_str(&json!({"id": "ask001", "ts": ts, "from": "bob", "text": "@seat-a [ACT] check", "addressees": addrs}).to_string());
        body.push('\n');
        body.push_str(&json!({"id": "ask003", "ts": ts, "from": "carol", "origin": "approved-window", "text": "@seat-a [ACT] note", "addressees": addrs, "tagged": [{"tag": "fact", "attrs": {"kind": "note", "about": "x"}}]}).to_string());
        body.push('\n');
        fs::write(&room, body.as_bytes()).unwrap();
        File::options().write(true).open(&room).unwrap().set_modified(old).unwrap();

        let first = fresh_acts(&tasks, "seat-a", at).unwrap();
        assert!(first.iter().any(|r| r["id"] == "ask001") && !first.iter().any(|r| r["id"] == "ask003"), "{first:?}");

        // Unrelated setting write (even inside 2s racy window) must keep ACTS_ROOMS_CACHE warm.
        fs::write(&sp, json!({"chat.owner_names": ["alice"], "console.voice_auto_send": false}).to_string()).unwrap();
        let mark = fleetd_infra::proc::thread_read_mark();
        let second = fresh_acts(&tasks, "seat-a", at).unwrap();
        let delta = fleetd_infra::proc::thread_read_delta(mark).unwrap_or(0);
        assert_eq!(second, first);
        assert!(delta < 64 * 1024, "unrelated settings write re-read chat room: {delta} B");

        // Relevant law change (chat.owner_names adding carol) must invalidate cache immediately.
        fs::write(&sp, json!({"chat.owner_names": ["alice", "carol"]}).to_string()).unwrap();
        let after = fresh_acts(&tasks, "seat-a", at).unwrap();
        assert!(after.iter().any(|r| r["id"] == "ask003"), "law change must invalidate cache: {after:?}");
        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod task_14838_tests {
    use super::act_recipients;
    use fleetd_chat::needs_act::Law;
    use fleetd_chat::settings::Settings;
    use serde_json::json;

    #[test]
    fn act_recipients_excludes_fyi_addressees_in_mixed_row() {
        let dir = std::env::temp_dir().join(format!("books-act-fyi-14838-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let settings = Settings::new(&dir);
        let law = Law::of(&settings);
        for text in [
            "@seat-orca [ACT] @seat-meta @seat-claude [FYI] ready for READ FIRST",
            "[ACT] @seat-orca [FYI] @seat-meta @seat-claude ready for READ FIRST",
            "@seat-orca [ACT] @seat-meta @seat-claude [FYI] deadline moved up",
        ] {
            let row = json!({"from": "peer-a", "text": text}).as_object().unwrap().clone();
            assert_eq!(act_recipients(&row, &law), vec!["seat-orca".to_string()], "only [ACT] seat owes act: {text}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod one_owed_reading_tests {
    use super::*;
    use fleetd_chat::{ackop::Acker, owedasks, pending::Pending};
    use serde_json::json;

    #[test]
    fn pending_the_wake_and_the_hand_reminder_say_one_debt() {
        let dir = std::env::temp_dir().join(format!("fleet-one-owed-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let tasks = Tasks::open(&dir);
        let store = tasks.chat_store();
        store.ensure_dirs().unwrap();
        let settings = fleetd_chat::settings::Settings::new(&dir);
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64().floor();
        let roster: Map<String, Value> = ["seat-a", "bob", "cy", "dee", "eve", "fay", "gil"].iter().map(|s| (s.to_string(), json!({"last_seen": now}))).collect();
        fs::write(store.chat_dir.join(".roster.json"), serde_json::to_vec(&roster).unwrap()).unwrap();
        let limits = owedasks::Settings { after_s: 0, seen_after_s: 0, horizon_s: 86_400, scan_every_s: 0, lock_wait_s: 1.0 };
        let names = vec!["seat-a".to_string()];
        owedasks::work(&store, "seat-a", &names, &[], true, now - 7200.0, &limits).unwrap();
        let ts = |ago: f64| fleetd_chat::store::format_unix_ts((now - ago) as u64);
        let ask = |id: &str, from: &str| json!({"id": id, "from": from, "ts": ts(3600.0), "text": "@seat-a [ACT] read it", "addressees": [{"raw": "seat-a", "canonical": "seat-a", "membership": "JOINED"}]});
        let say = |id: &str, from: &str, extra: Value| {
            let mut row = json!({"id": id, "from": from, "ts": ts(1800.0), "text": "read"});
            row.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            row
        };
        // ask id, then what stands in its room after it, then what (pending, wake, reminder) say of it.
        let rows = [
            ("a0000001", "bob", vec![], (true, true, true)),
            ("a0000002", "bob", vec![say("b0000002", "seat-a", json!({"reply_to": "a0000002"}))], (false, false, false)),
            ("a0000003", "cy", vec![], (false, false, false)), // acked by another process, below
            ("a0000004", "dee", vec![], (false, false, false)), // answered in another room, below
            // A service's ask wakes; it is not work somebody asked for, so no reminder offers it.
            ("a0000005", "auto-land", vec![], (true, true, false)),
            ("a0000006", "eve", vec![say("b0000006", "seat-a", json!({"reply_to": "a0000006"})), say("c0000006", "eve", json!({"reply_to": "a0000006"}))], (false, false, false)),
            ("a0000007", "fay", vec![say("b0000007", "seat-a", json!({"text": "@fay looking", "shown_answers": []}))], (true, true, true)),
        ];
        for (id, from, after, _) in &rows {
            let body: String = std::iter::once(ask(id, from)).chain(after.clone()).map(|r| format!("{r}\n")).collect();
            fs::write(store.room_path(&format!("r-{id}")), body).unwrap();
        }
        fs::write(store.room_path("elsewhere"), format!("{}\n", say("b0000004", "seat-a", json!({"reply_to": "a0000004"})))).unwrap();
        let acked = Acker { store: &store, settings: &settings }.render(&["a0000003".into(), "blocked".into()], "seat-a", Some("no"), None);
        assert_eq!(acked.2, 0, "{acked:?}");
        owedasks::work(&store, "seat-a", &names, &[], true, now, &limits).unwrap();
        // The front holds the rooms it serves; the wake's and the asker's judge read the held rows.
        for (id, ..) in &rows {
            fleetd_chat::rows::read_checked(&store, &format!("r-{id}"));
        }

        let pending: Vec<String> = Pending { store: &store, settings: &settings }.comms_owed_rows("seat-a").unwrap().1.into_iter().map(|r| r.id).collect();
        let wake: Vec<String> = owedasks::due(&store, "seat-a", || names.clone(), now, &limits).unwrap().0.into_iter().filter_map(|(id, _)| id).collect();
        let hand: Vec<String> = fresh_acts(&tasks, "seat-a", now).unwrap().iter().filter_map(|r| r["id"].as_str().map(str::to_owned)).collect();
        let says = |id: &str| (pending.iter().any(|i| i == id), wake.iter().any(|i| i == id), hand.iter().any(|i| i == id));
        let got: Vec<_> = rows.iter().map(|(id, ..)| (*id, says(id))).collect();
        let want: Vec<_> = rows.iter().map(|(id, _, _, want)| (*id, *want)).collect();
        assert_eq!(got, want, "(pending, wake, reminder)");
        let asker = Pending { store: &store, settings: &settings }.owed_asks("fay", now).0;
        assert!(asker.iter().any(|i| i.id == "a0000007"), "the asker's OUTBOUND closed an ask the asked seat still owes");
        let _ = fs::remove_dir_all(&dir);
    }
}
