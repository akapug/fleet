
use fleetd_bones::clock::{utc_to_system_time, Body, Ctx, Input, Mount, Outcome};
use fleetd_bones::kernel::secs;
use fleetd_bones::loops::{DecodeAction, FileTail, RawEvent, ReadState};
use fleetd_bones::tails::py_str;
use fleetd_infra::install_kind::InstallKind;
use fleetd_infra::time::UtcTimestamp;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};
use fleetd_infra::json::truthy as py_truthy;
use crate::fire::{FireHome, ScopePolicy};
use crate::fire_cure::Fab;

/// A setting read as the catalog resolves it: the value, or Null when nothing names the key (the body's own default).
pub type Setting = Arc<dyn Fn(&str) -> Value + Send + Sync>;
/// One keyed machine DM: (seat, text, key).
pub type Tell = Arc<dyn Fn(&str, &str, &str) -> Result<(), String> + Send + Sync>;
pub type Rooms = Arc<dyn Fn() -> Vec<String> + Send + Sync>;
/// A room name to its file (`path_of`).
pub type PathOf = Arc<dyn Fn(&str) -> Result<PathBuf, String> + Send + Sync>;
pub type InboxState = Arc<dyn Fn(&str) -> Result<PathBuf, String> + Send + Sync>;

fn num(setting: &Setting, key: &str, default: f64) -> f64 {
    match setting(key) {
        Value::Number(n) => n.as_f64().unwrap_or(default),
        Value::String(s) => s.trim().parse().unwrap_or(default),
        _ => default,
    }
}

/// alive_toggles `enabled` for a plain Toggle: on only when the value reads exactly True (1 and 1.0 count, as Python's
/// `== True` does); `on` answers True when the setting is absent (Null here), never when it reads off.
fn toggle_on(setting: &Setting, key: &str) -> bool {
    match setting(key) {
        Value::Null => true,
        Value::Bool(b) => b,
        Value::Number(n) => n.as_f64() == Some(1.0),
        _ => false,
    }
}

fn words(setting: &Setting, key: &str) -> Vec<String> {
    match setting(key) {
        Value::Array(items) => items
            .iter()
            .filter(|v| py_truthy(v))
            .map(|v| match v {
                Value::String(s) => s.trim().to_string(),
                other => py_str(other).trim().to_string(),
            })
            .filter(|s| !s.is_empty())
            .collect(),
        Value::String(text) => text
            .split(|c: char| c == ',' || c.is_whitespace())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect(),
        _ => Vec::new(),
    }
}

fn instant(at: f64) -> SystemTime {
    fleetd_infra::time::safe_system_time(at)
}

fn py_str_or_empty(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) | Some(Value::Bool(false)) => String::new(),
        Some(Value::Number(n)) if n.as_f64() == Some(0.0) => String::new(),
        Some(Value::String(s)) if s.is_empty() => String::new(),
        Some(other) => py_str(other),
    }
}

fn get<'a>(o: &'a Map<String, Value>, k: &str) -> Option<&'a Value> {
    o.get(k).filter(|v| !v.is_null())
}

fn row(line: &str) -> Option<Map<String, Value>> {
    match fleetd_infra::json::decode::<Value>(line.as_bytes()) {
        Ok(Value::Object(o)) => Some(o),
        _ => None,
    }
}

fn events(e: Vec<RawEvent>) -> DecodeAction {
    DecodeAction::Events(e)
}

fn hold<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// `fleetd_bones::clock::now_system_time`, which is crate-private there: the wall clock as a SystemTime.
fn now_system_time() -> SystemTime {
    utc_to_system_time(fleetd_bones::clock::now_utc())
}


pub const FEEDBACK_SOURCE: &str = "feedback-checkins";
pub const FEEDBACK_TAIL_JOB: &str = "timer:kernel:source:feedback-checkin-tail (CheckinTail)";
pub const FEEDBACK_SUB: &str = "timer:kernel:sub:feedback-kudos";
pub const KUDOS_KEPT: usize = 64;

const KUDOS_KIND: &str = "kudos";

fn pain_text(row: &Map<String, Value>) -> String {
    ["blocker", "why", "win"]
        .iter()
        .map(|f| row.get(*f).map(py_str).unwrap_or_default())
        .collect::<Vec<_>>()
        .join(" ")
}

fn pains_of(text: &str) -> Vec<String> {
    /// Python `\w` for the `\b` test: alphanumerics (unicode-aware, as `re` is on `str`) and `_`.
    fn word(c: char) -> bool {
        c.is_alphanumeric() || c == '_'
    }
    let chars: Vec<char> = text.chars().collect();
    let mut out = std::collections::BTreeSet::new();
    let mut i = 0usize;
    while i + 5 <= chars.len() {
        let is_pain = chars[i..i + 5]
            .iter()
            .zip("pain:".chars())
            .all(|(a, b)| a.eq_ignore_ascii_case(&b));
        // `(?<![a-z0-9])` under re.I: the byte before `pain:` is not an ASCII letter or digit.
        let lookbehind_ok = i == 0 || !chars[i - 1].is_ascii_alphanumeric();
        if is_pain && lookbehind_ok {
            let start = i + 5;
            // The slug's run: `[a-z0-9-]` under re.I is ASCII alphanumeric or `-` (never `_`).
            let mut run = 0usize;
            while start + run < chars.len()
                && (chars[start + run].is_ascii_alphanumeric() || chars[start + run] == '-')
            {
                run += 1;
            }
            // The first char is `[a-z0-9]` (no `-`), the group is 2..=48 chars, and `\b` must hold at its end.
            if run >= 2 && chars[start].is_ascii_alphanumeric() {
                let hi = run.min(48);
                for e in (2..=hi).rev() {
                    let last_word = word(chars[start + e - 1]);
                    let next_word = chars.get(start + e).is_some_and(|c| word(*c));
                    if last_word != next_word {
                        out.insert(chars[start..start + e].iter().collect::<String>().to_lowercase());
                        break;
                    }
                }
            }
        }
        i += 1;
    }
    out.into_iter().collect()
}

fn at_of(row: &Map<String, Value>, now: f64) -> f64 {
    match get(row, "at").or_else(|| get(row, "ts")) {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(now),
        Some(Value::String(s)) => UtcTimestamp::parse_iso_utc(s).map(UtcTimestamp::as_unix_f64).unwrap_or(now),
        _ => now,
    }
}

/// Python `str(at)` for the `seat@<at>` key half: an int stays `1700000000`, a float keeps its `.0`, and `now` is a float.
fn at_key(row: &Map<String, Value>, now: f64) -> String {
    match get(row, "at").or_else(|| get(row, "ts")) {
        Some(Value::Number(n)) if n.is_i64() || n.is_u64() => n.to_string(),
        Some(Value::Number(n)) => py_str(&Value::Number(n.clone())),
        Some(Value::String(s)) => UtcTimestamp::parse_iso_utc(s)
            .map(|t| py_str(&json!(t.as_unix_f64())))
            .unwrap_or_else(|| py_str(&json!(now))),
        _ => py_str(&json!(now)),
    }
}

fn decode_checkin(line: &str, now: f64) -> DecodeAction {
    let Some(row) = row(line) else { return events(Vec::new()) };
    let Some(Value::String(seat)) = get(&row, "seat") else { return events(Vec::new()) };
    if seat.is_empty() {
        return events(Vec::new());
    }
    let at = at_of(&row, now);
    let rid = py_str_or_empty(get(&row, "id"));
    if get(&row, "kind").and_then(Value::as_str) == Some(KUDOS_KIND) {
        if rid.is_empty() {
            return events(Vec::new());
        }
        let pick = |k: &str| get(&row, k).cloned().unwrap_or(Value::Null);
        return events(vec![RawEvent {
            etype: "feedback.kudos".into(),
            at,
            key: format!("kudos/{rid}"),
            data: json!({"seat": seat, "from": pick("from"), "sticker": pick("sticker"), "for": pick("for"), "why": pick("why")}),
        }]);
    }
    let rating = match get(&row, "rating") {
        Some(Value::Number(n)) if n.is_i64() || n.is_u64() => json!(n.as_i64().unwrap_or(i64::MAX)),
        _ => Value::Null,
    };
    let base = if rid.is_empty() { format!("{seat}@{}", at_key(&row, now)) } else { rid };
    events(
        pains_of(&pain_text(&row))
            .into_iter()
            .map(|slug| RawEvent {
                etype: "feedback.pain".into(),
                at,
                key: format!("{base}:{slug}"),
                data: json!({"seat": seat, "slug": slug, "rating": rating}),
            })
            .collect(),
    )
}

#[derive(Clone, Debug)]
pub struct Kudos {
    pub seat: String,
    pub from: Value,
    pub sticker: Value,
    pub for_: Value,
    pub why: Value,
    pub key: String,
    pub at: f64,
}

#[derive(Debug, Default)]
pub struct Feedback {
    /// slug -> seat -> the newest `at` that seat named it.
    pub pains: BTreeMap<String, BTreeMap<String, f64>>,
    pub kudos: Vec<Kudos>,
    pub gaps: VecDeque<(f64, String)>,
    pub folded: u64,
    pub polled: bool,
    pub why: Option<String>,
}

impl Feedback {
    pub fn apply(&mut self, ev: &RawEvent) {
        if ev.etype == "source.gap" {
            if ev.data.get("source").and_then(Value::as_str) == Some(FEEDBACK_SOURCE) {
                self.gaps.push_back((ev.at, ev.data.get("why").map(py_str).unwrap_or_default()));
                while self.gaps.len() > 8 {
                    self.gaps.pop_front();
                }
            }
            return;
        }
        self.folded += 1;
        match ev.etype.as_str() {
            "feedback.pain" => {
                let slug = ev.data["slug"].as_str().unwrap_or_default().to_string();
                let seat = ev.data["seat"].as_str().unwrap_or_default().to_string();
                let seen = self.pains.get(&slug).and_then(|s| s.get(&seat)).copied().unwrap_or(ev.at);
                self.pains.entry(slug).or_default().insert(seat, ev.at.max(seen));
            }
            "feedback.kudos" => {
                let key = ev.key.clone();
                if self.kudos.iter().all(|k| k.key != key) {
                    let field = |k: &str| ev.data.get(k).cloned().unwrap_or(Value::Null);
                    self.kudos.push(Kudos {
                        seat: ev.data["seat"].as_str().unwrap_or_default().into(),
                        from: field("from"),
                        sticker: field("sticker"),
                        for_: field("for"),
                        why: field("why"),
                        key,
                        at: ev.at,
                    });
                    while self.kudos.len() > KUDOS_KEPT {
                        self.kudos.remove(0);
                    }
                }
            }
            _ => {}
        }
    }

    pub fn rank(&self, now: f64, window_s: f64) -> Vec<Value> {
        let mut out: Vec<Value> = self
            .pains
            .iter()
            .filter_map(|(slug, seats)| {
                let inside: Vec<&String> = seats.iter().filter(|(_, at)| now - **at <= window_s).map(|(s, _)| s).collect();
                if inside.is_empty() {
                    return None;
                }
                let last = inside
                    .iter()
                    .filter_map(|s| seats.get(*s))
                    .fold(f64::MIN, |a, b| a.max(*b));
                Some(json!({
                    "slug": slug,
                    "seats": inside.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
                    "count": inside.len(),
                    "last": last,
                }))
            })
            .collect();
        out.sort_by(|a, b| {
            b["count"]
                .as_u64()
                .cmp(&a["count"].as_u64())
                .then_with(|| {
                    b["last"]
                        .as_f64()
                        .unwrap_or(f64::MIN)
                        .total_cmp(&a["last"].as_f64().unwrap_or(f64::MIN))
                })
                .then(a["slug"].as_str().cmp(&b["slug"].as_str()))
        });
        out
    }

    pub fn query(&self, setting: &Setting, now: f64) -> Vec<String> {
        let window = num(setting, "feedback.window_s", 604800.0);
        let rows = self.rank(now, window);
        let mut out = vec![format!(
            "agent feedback: {} pain slug(s) inside {}s (feedback.window_s), {} kudos kept",
            rows.len(),
            window as i64,
            self.kudos.len()
        )];
        for r in &rows {
            let seats: Vec<String> = r["seats"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect();
            out.push(format!(
                "  pain:{}  {} seat(s): {}",
                r["slug"].as_str().unwrap_or(""),
                r["count"],
                seats.join(", ")
            ));
        }
        for (_, why) in &self.gaps {
            out.push(format!("  gap: {why}"));
        }
        out
    }
}

struct CheckinTail {
    state: Arc<Mutex<Feedback>>,
    tails: Vec<FileTail>,
}

impl CheckinTail {
    fn new(state: Arc<Mutex<Feedback>>, path: PathBuf) -> Self {
        let rolled = path.with_file_name(format!("{}.1", path.file_name().unwrap_or_default().to_string_lossy()));
        Self {
            state,
            tails: vec![
                FileTail::new(FEEDBACK_SOURCE, rolled),
                FileTail::new(FEEDBACK_SOURCE, path),
            ],
        }
    }
}

fleetd_infra::heap_size!(Kudos; seat, from, sticker, for_, why, key);
fleetd_infra::heap_size!(Feedback; pains, kudos, gaps, why);

impl Body for CheckinTail {
    fn census(&self) -> Vec<fleetd_infra::heap::Reading> {
        vec![fleetd_infra::heap::Reading::new("actuators.feedback", "resident.rs:Feedback", "KUDOS_KEPT kudos; pains per (slug, seat)").read(&self.state, |r, state| {
            r.of(state.pains.values().map(BTreeMap::len).sum::<usize>() + state.kudos.len() + state.gaps.len(), state)
        })]
    }

    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let now = secs(ctx.now);
        let mut polled = Vec::new();
        let mut faults = Vec::new();
        for tail in &mut self.tails {
            polled.extend(tail.poll(now, decode_checkin));
            if let Some(why) = &tail.why {
                faults.push(format!("{FEEDBACK_SOURCE}: {why}"));
            }
        }
        {
            let mut st = hold(&self.state);
            for e in &polled {
                st.apply(e);
            }
            st.polled = self.tails.iter().all(|t| t.read_state != ReadState::Never);
            st.why = self.tails.iter().find_map(|t| t.why.clone());
        }
        let moved = !polled.is_empty();
        for e in polled {
            ctx.emit_at(&e.etype, &e.key, e.data, instant(e.at));
        }
        if !faults.is_empty() {
            Outcome::Failed(faults.join("; "))
        } else if moved {
            Outcome::Changed
        } else {
            Outcome::Unchanged
        }
    }
}

/// The `fleet q feedback` projection body.
struct FeedbackQuery {
    state: Arc<Mutex<Feedback>>,
    setting: Setting,
}

impl Body for FeedbackQuery {
    fn run(&mut self, _ctx: &mut Ctx) -> Outcome {
        Outcome::Unchanged
    }

    fn query(&self, _args: &[String]) -> Option<Vec<String>> {
        let st = hold(&self.state);
        Some(st.query(&self.setting, secs(now_system_time())))
    }
}

struct KudosSub {
    state: Arc<Mutex<Feedback>>,
    setting: Setting,
    tell: Tell,
    told: HashSet<String>,
    poll: Duration,
}

impl Body for KudosSub {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        ctx.wake_in(self.poll);
        // alive_toggles.on(setting, "teammates"): off only when the switch reads a value unequal to True.
        if !toggle_on(&self.setting, "alive.teammates") {
            return Outcome::Unchanged;
        }
        let now = secs(ctx.now);
        let fresh = num(&self.setting, "feedback.kudos_tell_s", 86400.0);
        let mut due: Vec<Kudos> = hold(&self.state)
            .kudos
            .iter()
            .filter(|k| now - k.at <= fresh && !self.told.contains(&k.key))
            .cloned()
            .collect();
        due.sort_by(|a, b| a.key.cmp(&b.key));
        if due.is_empty() {
            return Outcome::Unchanged;
        }
        let mut delivered = false;
        let mut failed = Vec::new();
        for row in due {
            let sticker = row.sticker.as_str().unwrap_or("kudos");
            let text = format!(
                "[FYI] @{} {} gave you a {}{}{}",
                row.seat,
                row.from.as_str().unwrap_or("someone"),
                sticker,
                row.for_.as_str().filter(|f| !f.is_empty()).map(|f| format!(" for {f}")).unwrap_or_default(),
                row.why.as_str().filter(|w| !w.is_empty()).map(|w| format!(": {w}")).unwrap_or_default()
            );
            match (self.tell)(&row.seat, &text, &row.key) {
                Ok(()) => {
                    self.told.insert(row.key.clone());
                    delivered = true;
                }
                Err(why) => failed.push(format!("{}: {why}", row.key)),
            }
        }
        if failed.is_empty() {
            if delivered { Outcome::Changed } else { Outcome::Unchanged }
        } else {
            Outcome::Failed(failed.join("; "))
        }
    }
}


pub const INBOX_SOURCE_JOB: &str = "timer:kernel:source:fire-inbox-rows";
pub const INBOX_KEEP: usize = 4096;

pub const RED_CURE_SUB: &str = "timer:kernel:sub:fire-cure-red";
pub const RED_CURE_SUB_UNATTRIBUTED: &str = "timer:kernel:sub:fire-cure-red-unattributed";
pub const INBOX_ROW_SUB: &str = "timer:kernel:sub:fire-inbox-row";

#[derive(Clone, Debug)]
pub struct InboxRow {
    pub id: String,
    pub frm: String,
    pub text: String,
    pub ts: String,
    pub dm: Value,
    pub to: Vec<String>,
    pub room: String,
    pub path: String,
    /// The seat the row was addressed to (the event's `seat`), kept on the fold row.
    pub seat: String,
    pub at: f64,
}

fn inbox_parse(raw: &Map<String, Value>, room: &str) -> InboxRow {
    let names = raw
        .get("addressees")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|a| a.get("canonical").and_then(Value::as_str).map(str::to_string))
        .collect();
    InboxRow {
        id: py_str_or_empty(get(raw, "id")),
        frm: py_str_or_empty(get(raw, "from")),
        text: py_str_or_empty(get(raw, "text")),
        ts: py_str_or_empty(get(raw, "ts")),
        dm: raw.get("dm").cloned().unwrap_or(Value::Null),
        to: names,
        room: room.to_string(),
        path: String::new(),
        seat: String::new(),
        at: 0.0,
    }
}

fn inbox_addressed(row: &InboxRow, seat: &str) -> bool {
    if row.id.is_empty() || row.frm == seat {
        return false;
    }
    if row.dm.as_str() == Some(seat) || row.to.iter().any(|t| t == seat) {
        return true;
    }
    // `@seat` not followed by [\w.-].
    let needle = format!("@{seat}");
    let mut from = 0usize;
    while let Some(found) = row.text[from..].find(&needle) {
        let at = from + found + needle.len();
        let wordy = row.text[at..]
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == '-');
        if !wordy {
            return true;
        }
        from = at;
    }
    false
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileStamp {
    dev: u64,
    ino: u64,
    size: u64,
    mtime_ns: i128,
    ctime_ns: i128,
}

#[cfg(unix)]
fn stamp_of(meta: &std::fs::Metadata) -> FileStamp {
    use std::os::unix::fs::MetadataExt;
    FileStamp {
        dev: meta.dev(),
        ino: meta.ino(),
        size: meta.len(),
        mtime_ns: meta.mtime() as i128 * 1_000_000_000 + meta.mtime_nsec() as i128,
        ctime_ns: meta.ctime() as i128 * 1_000_000_000 + meta.ctime_nsec() as i128,
    }
}

#[cfg(not(unix))]
fn stamp_of(meta: &std::fs::Metadata) -> FileStamp {
    FileStamp {
        dev: 0,
        ino: 0,
        size: meta.len(),
        mtime_ns: 0,
        ctime_ns: 0,
    }
}

/// fire/inbox_live.py `Watch`: rows addressed to one seat, read past each room file's cursor by file identity
/// (dev, inode, head hash, size), never by size alone.
struct Watch {
    chat: PathBuf,
    seat: String,
    since: String,
    lane: Option<PathBuf>,
    /// path -> (FileStamp, head_sha256, head_len, offset)
    cur: BTreeMap<PathBuf, (FileStamp, String, usize, u64)>,
    seen: HashSet<String>,
    seen_path: PathBuf,
    fault: Option<String>,
}

impl Watch {
    const TAIL: u64 = 262144;
    const HEAD: usize = 512;

    fn new(chat: &Path, seat: &str, state: &Path, since: &str) -> Watch {
        let dm = chat.join("dm");
        let mut lane = None;
        if let Ok(names) = std::fs::read_dir(&dm) {
            let mut found: Vec<String> = names
                .filter_map(|e| e.ok())
                .filter_map(|e| e.file_name().into_string().ok())
                .filter(|n| dm_lane_name(seat, n))
                .collect();
            found.sort();
            if let Some(name) = found.last() {
                lane = Some(dm.join(name));
            }
        }
        let mut w = Watch {
            chat: chat.to_path_buf(),
            seat: seat.to_string(),
            since: since.to_string(),
            lane,
            cur: BTreeMap::new(),
            seen: HashSet::new(),
            seen_path: state.join("seen.txt"),
            fault: None,
        };
        if let Ok(text) = std::fs::read_to_string(&w.seen_path) {
            w.seen = text.lines().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string).collect();
        }
        if let Ok(names) = std::fs::read_dir(chat) {
            for e in names.flatten() {
                let p = e.path();
                if p.extension().is_some_and(|x| x == "jsonl") {
                    w.at_end(&p);
                }
            }
        }
        if let Some(l) = w.lane.clone() {
            w.at_end(&l);
        }
        w
    }

    fn read_head(f: &mut std::fs::File, size: u64) -> Option<(Vec<u8>, String)> {
        let head_len = size.min(Self::HEAD as u64) as usize;
        let mut head = vec![0u8; head_len];
        if head_len > 0 && f.read_exact(&mut head).is_err() {
            return None;
        }
        let sha = fleetd_infra::crypto::sha256_hex(&head);
        Some((head, sha))
    }

    fn at_end(&mut self, path: &Path) {
        let Ok(mut f) = std::fs::File::open(path) else { return };
        let Ok(meta) = f.metadata() else { return };
        let stamp = stamp_of(&meta);
        let Some((head, sha)) = Self::read_head(&mut f, stamp.size) else { return };
        self.cur.insert(path.to_path_buf(), (stamp, sha, head.len(), stamp.size));
    }

    /// `wanted`: a `.jsonl` directly in the chat dir, or the seat's own dm lane.
    fn wanted(&self, path: &Path) -> bool {
        if path.extension().is_none_or(|x| x != "jsonl") {
            return false;
        }
        path.parent() == Some(self.chat.as_path()) || self.lane.as_deref() == Some(path)
    }

    /// `rows`: the addressed row ids appended since the last read of this file.
    fn rows(&mut self, path: &Path) -> Vec<String> {
        let mut out = Vec::new();
        // Fast stat-skip: an unchanged file already at EOF needs no open() or read().
        let Ok(st_meta) = std::fs::metadata(path) else { return out };
        let st = stamp_of(&st_meta);
        if let Some((prev, _, _, off)) = self.cur.get(path) {
            if *prev == st && *off == st.size {
                return out;
            }
        }
        let Ok(mut f) = std::fs::File::open(path) else { return out };
        let Ok(meta) = f.metadata() else { return out };
        let stamp = stamp_of(&meta);
        let size = stamp.size;
        let Some((head, sha)) = Self::read_head(&mut f, size) else { return out };
        let head_len = head.len();
        let start = match self.cur.get(path) {
            Some((prev, h, hl, off)) if (prev.dev, prev.ino) == (stamp.dev, stamp.ino) && *off <= size => {
                // The same file only if its head still hashes the same (reusing the bytes already read).
                let same = if *hl == head_len {
                    sha == *h
                } else if *hl < head_len {
                    fleetd_infra::crypto::sha256_hex(&head[..*hl]) == *h
                } else {
                    false
                };
                if same {
                    *off
                } else {
                    size.saturating_sub(Self::TAIL)
                }
            }
            Some(_) => size.saturating_sub(Self::TAIL),
            None => 0,
        };
        if start >= size {
            self.cur.insert(path.to_path_buf(), (stamp, sha, head_len, start));
            return out;
        }
        let mut data = Vec::new();
        if f.seek(SeekFrom::Start(start)).is_ok() {
            let _ = f.take(size.saturating_sub(start)).read_to_end(&mut data);
        }
        let cut = data.iter().rposition(|b| *b == b'\n').map(|i| i + 1).unwrap_or(0);
        if cut == 0 {
            self.cur.insert(path.to_path_buf(), (stamp, sha, head_len, start));
            return out;
        }
        self.cur.insert(path.to_path_buf(), (stamp, sha, head_len, start + cut as u64));
        let mut body: &[u8] = &data[..cut];
        if start > 0 && body.first() != Some(&b'{') {
            // The first line is a fragment of a row the tail cut: drop through its newline.
            let skip = body.iter().position(|b| *b == b'\n').map(|i| i + 1).unwrap_or(body.len());
            body = &body[skip..];
            let cut2 = body.iter().rposition(|b| *b == b'\n').map(|i| i + 1).unwrap_or(0);
            if cut2 == 0 {
                return out;
            }
            body = &body[..cut2];
        }
        let file_room = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_string();
        let room = if self.lane.as_deref() == Some(path) {
            format!("dm-{}", self.seat)
        } else {
            file_room
        };
        let mut fresh: Vec<String> = Vec::new();
        for line in body.split(|b| *b == b'\n') {
            if line.is_empty() {
                continue;
            }
            let Ok(Value::Object(raw)) = fleetd_infra::json::decode::<Value>(line) else { continue };
            let parsed = inbox_parse(&raw, &room);
            if !inbox_addressed(&parsed, &self.seat)
                || self.seen.contains(&parsed.id)
                || parsed.ts.as_str() < self.since.as_str()
            {
                continue;
            }
            self.seen.insert(parsed.id.clone());
            fresh.push(parsed.id);
        }
        if !fresh.is_empty() {
            #[cfg(unix)]
            let opened = {
                use std::os::unix::fs::OpenOptionsExt;
                let mut options = std::fs::OpenOptions::new();
                options.append(true).create(true).mode(0o600);
                fleetd_infra::fs::open_no_follow(&self.seen_path, &mut options, false)
            };
            #[cfg(not(unix))]
            // The non-unix spelling of the seen.txt append above (unix goes through open_no_follow).
            // fail-open-allow: its error lands on the watch's fault either way.
            let opened = std::fs::OpenOptions::new().create(true).append(true).open(&self.seen_path);
            match opened {
                Ok(mut f) => {
                    for id in &fresh {
                        if let Err(e) = writeln!(f, "{id}") {
                            self.fault = Some(format!("{}: {e}", self.seen_path.display()));
                            break;
                        }
                    }
                }
                Err(e) => self.fault = Some(format!("{}: {e}", self.seen_path.display())),
            }
        }
        out.extend(fresh);
        out
    }
}

fn dm_lane_name(seat: &str, name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".jsonl") else { return false };
    if stem == seat {
        return true;
    }
    let Some((head, tail)) = stem.rsplit_once('-') else { return false };
    head == seat && tail.len() == 8 && tail.bytes().all(|b| b.is_ascii_hexdigit())
}


#[derive(Clone, Debug, PartialEq)]
pub struct InboxRowFocus {
    pub id: String,
    pub frm: String,
    pub text: String,
    pub room: String,
    pub seat: String,
    pub path: String,
    pub at: f64,
}

pub fn inbox_row_trajectory_id(row_id: &str) -> String {
    let kept: String = row_id
        .chars()
        .filter(|c| c.is_ascii_digit() || c.is_ascii_lowercase())
        .take(12)
        .collect();
    format!("row-{kept}")
}

pub fn inbox_row_focus(row: &InboxRowFocus) -> String {
    let text: String = row.text.chars().take(8000).collect();
    format!(
        "inbox-row: a chat row addressed to {} arrived in #{} (from {}, id {}, file {}): {}",
        row.seat, row.room, row.frm, row.id, row.path, text
    )
}

pub fn red_run_id(tip: &str, since: f64) -> String {
    format!("keeper red {tip}@{}", since.trunc() as i64)
}

pub struct FireInboxRowSub {
    seats: Vec<String>,
}

impl FireInboxRowSub {
    pub fn new(setting: &Setting) -> Self {
        Self { seats: words(setting, "fire.inbox_seats") }
    }

    /// Is this row's trajectory already started?
    fn started(home: &FireHome, id: &str) -> bool {
        home.read_record(&inbox_row_trajectory_id(id))
            .ok()
            .and_then(|rec| rec)
            .is_some()
    }

    pub fn predicate(&self, rows: &[InboxRowFocus], home: &FireHome) -> Option<String> {
        if self.seats.is_empty() {
            return None;
        }
        let ids: Vec<&str> = rows
            .iter()
            .filter(|r| !Self::started(home, &r.id))
            .map(|r| r.id.as_str())
            .collect();
        (!ids.is_empty()).then(|| ids.join(" "))
    }

    pub fn fire<F>(
        &mut self,
        key: &str,
        rows: &[InboxRowFocus],
        held: bool,
        home: &FireHome,
        ts: u64,
        start: &mut F,
    ) where
        F: FnMut(&InboxRowFocus),
    {
        for id in key.split_whitespace() {
            let Some(row) = rows.iter().find(|r| r.id == id) else { continue };
            if Self::started(home, &row.id) {
                continue;
            }
            if held || !self.seats.iter().any(|s| s == &row.seat) {
                continue;
            }
            let goal = inbox_row_focus(row);
            if home
                .start(&inbox_row_trajectory_id(&row.id), &goal, ScopePolicy::default(), ts)
                .is_ok()
            {
                start(row);
            }
        }
    }
}

/// `<fab>/<repo>/.state/trunk-keeper.verdicts.jsonl`, or the explicit `bones.goal.keeper_verdicts_file` override
/// (expanding `~` and `{global}`): the keeper's verdict ledger read by both fire-cure-red subscriptions.
fn keeper_ledger(fab: &Path, repos: &[String], global: &Path, setting: &Setting) -> Option<PathBuf> {
    if let Value::String(raw) = setting("bones.goal.keeper_verdicts_file") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let expanded = trimmed.replace("{global}", &global.to_string_lossy());
            let path = if expanded == "~" {
                std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("~"))
            } else if let Some(rest) = expanded.strip_prefix("~/") {
                std::env::var_os("HOME")
                    .map(|h| PathBuf::from(h).join(rest))
                    .unwrap_or_else(|| PathBuf::from(&expanded))
            } else {
                PathBuf::from(&expanded)
            };
            return Some(path);
        }
    }
    let repo = repos.iter().find(|r| !r.trim().is_empty())?;
    let base = repo.trim_end_matches('/').rsplit('/').next()?;
    Some(fab.join(base).join(".state").join("trunk-keeper.verdicts.jsonl"))
}

/// The keeper verdict rows a red run is read from: the ledger's own lines, as they were written.
fn keeper_rows(path: Option<&Path>) -> Vec<Value> {
    let Some(path) = path else { return Vec::new() };
    // fail-open-allow: the keeper's verdict ledger is another subsystem's record; absent or unreadable means no verdicts are known, which ends the pass empty — never an error on this subscription's clock.
    let Ok(text) = std::fs::read_to_string(path) else { return Vec::new() };
    text.lines()
        .filter_map(|line| match fleetd_infra::json::decode::<Value>(line.as_bytes()) {
            Ok(Value::Object(o)) => Some(Value::Object(o)),
            _ => None,
        })
        .collect()
}

fn land_runs_ledger(global: &Path, setting: &Setting) -> PathBuf {
    const KEY: &str = "release.follow.land_runs";
    let raw = match setting(KEY) {
        Value::String(s) if !s.trim().is_empty() => s.trim().to_string(),
        // The catalog default, for a caller that hands the setting fn no catalog.
        _ => DEFAULT_LAND_RUNS.to_string(),
    };
    expand_path(&raw, global)
}

/// A path setting: `{global}` the fleet global dir, `{fleet}` its parent, `~` the process's home (the same three
/// words `fleetd_bones::threads::expand` reads, kept here beside the one setting that needs them).
fn expand_path(raw: &str, global: &Path) -> PathBuf {
    let fleet = global.parent().unwrap_or(global);
    let expanded = raw.replace("{global}", &global.to_string_lossy()).replace("{fleet}", &fleet.to_string_lossy());
    if expanded == "~" {
        return std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("~"));
    }
    if let Some(rest) = expanded.strip_prefix("~/") {
        return std::env::var_os("HOME").map_or_else(|| PathBuf::from(&expanded), |h| PathBuf::from(h).join(rest));
    }
    PathBuf::from(expanded)
}

/// `release.follow.land_runs`'s shipped default (shipped_fleet.json).
const DEFAULT_LAND_RUNS: &str = "~/.local/state/current-land/land_runs.jsonl";

/// How much of the land door's ledger one pass reads: the record grows by a row per ticket and the trigger only
/// needs the recent reds whose cures have not started, so it reads the tail under the same 4 MiB bound the
/// console's reader takes (fleetd-console estate_readers read_pushed_heads), never the whole record.
const LAND_RUNS_TAIL_BYTES: u64 = 4 << 20;

/// The ledger's recent rows: the whole lines inside its last `LAND_RUNS_TAIL_BYTES`.
pub fn land_runs_rows(path: &Path) -> Vec<Value> {
    // fail-open-allow: the land door's ledger is another subsystem's record; absent or unreadable means no rows are known, which ends the pass empty, never an error on this trigger's clock.
    let Ok((bytes, start)) = fleetd_infra::filecache::read_tail(path, LAND_RUNS_TAIL_BYTES + 1) else { return Vec::new() };
    let lines = bytes.split(|b| *b == b'\n');
    let lines: Box<dyn Iterator<Item = &[u8]>> = if start > 0 { Box::new(lines.skip(1)) } else { Box::new(lines) };
    lines
        .filter(|line| !line.is_empty())
        .filter_map(|line| match fleetd_infra::json::decode::<Value>(line) {
            Ok(Value::Object(o)) => Some(Value::Object(o)),
            _ => None,
        })
        .collect()
}

fn run_end(rows: &[Value], since: f64) -> Option<f64> {
    rows.iter()
        .filter(|row| matches!(row.get("verdict").and_then(Value::as_str), Some("GREEN") | Some("PROVISIONAL")))
        .filter_map(|row| {
            let at = row.get("published_at").and_then(Value::as_f64).or_else(|| row.get("at").and_then(Value::as_f64))?;
            (at > since).then_some(at)
        })
        .fold(None, |best: Option<f64>, at| Some(best.map_or(at, |b| b.min(at))))
}

fn red_run_of(row: &Value) -> Option<(String, f64)> {
    let red = row.get("red_run")?;
    let tip = red.get("tip").and_then(Value::as_str)?.to_string();
    let since = red.get("at").and_then(Value::as_f64)?;
    (!tip.is_empty()).then_some((tip, since))
}

/// The red tests a verdict charges as red, as one flat set: `cures.uncovered`'s `covered` side (the tests an episode
/// already owns).
fn covered_tests(row: &Value) -> HashSet<String> {
    row.get("tests")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|t| t.as_str().map(str::to_string))
        .collect()
}

fn open_red(verdicts: &[Value]) -> Option<(Value, String, f64)> {
    let row = verdicts.iter().find(|r| r.get("current").and_then(Value::as_bool) == Some(true))?;
    let red = row.get("red").and_then(Value::as_u64).unwrap_or(0);
    let (tip, since) = red_run_of(row)?;
    (red > 0).then(|| (row.clone(), tip, since))
}

#[derive(Default)]
pub struct CureRedSub;

impl CureRedSub {
    pub fn new() -> Self {
        Self
    }

    fn on(&self, setting: &Setting) -> bool {
        py_truthy(&setting("fire.cure_red"))
    }

    pub fn predicate(&self, _verdicts: &[Value], _home: &FireHome, _setting: &Setting) -> Option<String> {
        None
    }

    pub fn red_predicate(
        &self,
        verdicts: &[Value],
        home: &FireHome,
        setting: &Setting,
        covered: &HashSet<String>,
    ) -> Option<String> {
        if !self.on(setting) {
            return None;
        }
        let (row, tip, since) = open_red(verdicts)?;
        if run_end(verdicts, since).is_some() {
            return None;
        }
        if !covered.is_empty() && covered_tests(&row).iter().all(|t| covered.contains(t)) {
            return None;
        }
        let run = red_run_id(&tip, since);
        if home.read_record(&run).ok().and_then(|rec| rec).is_some() {
            return None;
        }
        Some(run)
    }

    pub fn red_fire(&self, key: &str, verdicts: &[Value], home: &FireHome, ts: u64, setting: &Setting) {
        if !self.on(setting) || key.is_empty() {
            return;
        }
        let Some(row) = verdicts.iter().find(|row| {
            red_run_of(row).map(|(t, s)| red_run_id(&t, s) == key).unwrap_or(false)
        }) else {
            return;
        };
        if home.read_record(key).ok().and_then(|rec| rec).is_some() {
            return;
        }
        let sha = row
            .get("sha")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let goal = format!(
            "cure-a-red: main went red at {key} (unattributed, verdict {sha}): rerun the red tests where they were seen"
        );
        // fire/cure.py `trajectory_id`: one red, one trajectory — the run's own id, so a restart and an episode
        // routed later for any of its reds reach the same record.
        let _ = home.start(key, &goal, ScopePolicy::default(), ts);
    }
}


/// The ledger id this trigger mounts under (a sibling of the two cure-red rows above; ledger/duty5.jsonl).
pub const LAND_RED_SUB: &str = "timer:kernel:sub:fire-cure-red-land";

/// One RESULT red for one lane (fire_cure.rs owns its shape).
pub use crate::fire_cure::LandRed;

/// The gate job a RESULT red's detail names: `job <id>`, the word `scripts/land`'s answer writes into every red
/// line it prints (`answer "$t" red "... job $job on $p ..."`, or `job unknown` when the gate named none). The first
/// whole `job_`-shaped token after the word `job` is it; a detail with none answers empty.
pub fn red_job_of(detail: &str) -> String {
    let mut words = detail.split_whitespace();
    while let Some(w) = words.next() {
        if w == "job" {
            let id = words.next().unwrap_or_default().trim_matches(|c: char| !(c.is_ascii_alphanumeric() || c == '_'));
            if id.starts_with("job_") && id.len() > 4 {
                return id.to_string();
            }
        }
    }
    String::new()
}

/// One red, one trajectory id, keyed on the WHOLE lane and tip.
///
/// fire's own ids hold no `/` or `.` (`FireHome::validate_id`), which a hex digest satisfies.
pub fn land_red_trajectory_id(lane: &str, tip: &str) -> String {
    format!(
        "land-{}",
        &fleetd_infra::crypto::sha256_hex(format!("{lane}\n{tip}").as_bytes())[..16]
    )
}

/// The cure's goal, as its record carries it: the red, its gate job, the arm it asks and what makes a patch an offer.
/// The context the model reads is built when the step runs (fire_cure.rs `build_context`) and kept beside the record
/// as `files/context.txt`.
pub fn land_red_goal(red: &LandRed, model: &str) -> String {
    let reds = if red.ids.is_empty() { "not itemized".to_owned() } else { red.ids.join(", ") };
    let job = if red.job.is_empty() { "no gate job named".to_owned() } else { format!("gate job {}", red.job) };
    format!(
        "cure-a-red: the land door answered RESULT red for lane {} at tip {} (new reds: {reds}; {job}). \
         Ask the local Qwen4 (model {model}) once, with the failing job's failure lines, the lane's diff and the files the \
         reds name; a patch is offered to its author only when a Fab job runs the failing job's own command green on the \
         tip plus the patch and red on the tip alone. No patch may weaken or skip a test. This cure lands nothing and \
         holds no checkout.",
        red.lane, red.tip
    )
}

/// The model a cure's request names: the one `console.voice_front_model` gives for the endpoint the cure asks
/// (`console.voice_front_url`), else the local Qwen4. Never `fire.default_model`: that is a trajectory's paid arm, and
/// an endpoint that honours names would bill it.
pub fn cure_arm(setting: &Setting) -> String {
    let named = text_setting(setting, "console.voice_front_model");
    if named.is_empty() { crate::fire::LOCAL_MODEL_ARM.to_owned() } else { named }
}

pub fn cure_bridge(setting: &Setting, fire_root: &Path) -> Result<PathBuf, String> {
    let named = match setting("fire.bridge_path") {
        Value::String(s) => s,
        _ => String::new(),
    };
    crate::fire_cure::bridge_path(&named, fire_root)
}

fn text_setting(setting: &Setting, key: &str) -> String {
    match setting(key) {
        Value::String(s) => s.trim().to_owned(),
        _ => String::new(),
    }
}

/// A row's own time, in epoch seconds: the door writes `ts` as an RFC 3339 stamp (a number in older rows).
fn row_at(row: &Value) -> i64 {
    match row.get("ts") {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0) as i64,
        Some(Value::String(s)) => UtcTimestamp::parse_iso_utc(s).map(|t| t.as_unix_f64() as i64).unwrap_or(0),
        _ => 0,
    }
}

/// The trigger's reading of the door's ledger: every RESULT red that names a lane, oldest row first. A row the
/// door wrote with no lane (`lane_unknown`) names no lane, so it owes no cure; a row that is not `red` is not a red.
pub fn land_reds(rows: &[Value]) -> Vec<LandRed> {
    rows.iter()
        .filter(|row| row.get("outcome").and_then(Value::as_str) == Some("red"))
        .filter_map(|row| {
            let text = |k: &str| row.get(k).and_then(Value::as_str).unwrap_or_default().trim().to_owned();
            let (lane, tip) = (text("lane"), text("tip"));
            let detail = text("detail");
            (!lane.is_empty() && !tip.is_empty()).then(|| LandRed {
                lane,
                tip,
                job: red_job_of(&detail),
                seat: text("seat"),
                base: text("base"),
                ids: crate::fire_cure::red_ids_of(&detail),
                at: row_at(row),
            })
        })
        .collect()
}

/// How young a red must be for the mounted trigger to cure it: the criterion's answer is due within 10 minutes, so a
/// red the trigger first sees later than this (a box that was off, a 4 MiB tail full of yesterday) is history.
pub const CURE_FRESH_S: i64 = 1800;

/// How many cures run at once beside the clock: each is one model step and two Fab jobs, and a burst of reds queues
/// behind these rather than all asking the local model and Fab together.
pub const CURES_IN_FLIGHT: usize = 3;

/// The ledger kinds that end a cure: its verdict told to the author, or a box that could not cure (told to nobody).
const CURE_DONE: [&str; 2] = ["told", "cure_unready"];

/// Whether red `id` still owes its cure: no record yet, or a record whose ledger holds no end (a cure a restart cut).
fn cure_due(home: &FireHome, id: &str) -> bool {
    match home.read_record(id) {
        Ok(None) => true,
        Ok(Some(_)) => home
            .log_ledger(id)
            .verify_and_read()
            .map(|events| !events.iter().any(|e| CURE_DONE.contains(&e.kind.as_str())))
            .unwrap_or(false),
        Err(_) => false,
    }
}

#[derive(Default)]
pub struct LandRedSub;

impl LandRedSub {
    pub fn new() -> Self {
        Self
    }

    fn on(&self, setting: &Setting) -> bool {
        py_truthy(&setting("fire.cure_red"))
    }

    /// The ids of the reds whose cure is still owed, as one space-separated key (the same shape the inbox-row
    /// subscription's predicate answers). A red Fire already cured is that red's cure: nothing starts twice, and a
    /// restart re-derives it from the record instead of starting a second one.
    ///
    /// `since` (the mounted trigger's: now less [`CURE_FRESH_S`]) keeps only reds written since then, and of those only
    /// each lane's newest: a lane that queued a new tip has moved past its older red.
    pub fn predicate(&self, rows: &[Value], home: &FireHome, setting: &Setting, since: Option<i64>) -> Option<String> {
        if !self.on(setting) {
            return None;
        }
        let mut reds = land_reds(rows);
        if let Some(since) = since {
            reds.retain(|r| r.at >= since);
            let mut newest: HashSet<String> = HashSet::new();
            reds.reverse();
            reds.retain(|r| newest.insert(r.lane.clone()));
            reds.reverse();
        }
        let mut ids: Vec<String> = Vec::new();
        for red in reds {
            let id = land_red_trajectory_id(&red.lane, &red.tip);
            if !ids.contains(&id) && cure_due(home, &id) {
                ids.push(id);
            }
        }
        (!ids.is_empty()).then(|| ids.join(" "))
    }

    /// Cure each red named by `key` in turn, here, and answer each one's end: `Ok` with the verdict told (the patch's
    /// proof job, or the no), `Err` when the red could not be cured on this box or its record would not start. A red
    /// under a stop is left due, so lifting the stop cures it.
    pub fn fire(&self, key: &str, rows: &[Value], home: &FireHome, setting: &Setting, fab: &dyn Fab, tell: &Tell) -> Vec<Result<String, String>> {
        if !self.on(setting) || key.is_empty() {
            return Vec::new();
        }
        let wanted: HashSet<&str> = key.split_whitespace().collect();
        let mut seen: HashSet<String> = HashSet::new();
        let mut answers = Vec::new();
        for red in land_reds(rows) {
            let id = land_red_trajectory_id(&red.lane, &red.tip);
            if !wanted.contains(id.as_str()) || !seen.insert(id.clone()) {
                continue;
            }
            if let Some(answer) = cure_and_tell(&red, &id, home, setting, fab, tell) {
                answers.push(answer);
            }
        }
        answers
    }
}

/// A red's record, started once (its goal names the red and the arm). The mounted body starts it on the clock thread
/// before the cure's own thread runs: `FireHome::start` appends to the home's one admissions chain, which only one
/// writer may extend at a time.
pub fn start_cure_record(red: &LandRed, id: &str, home: &FireHome, setting: &Setting) -> Result<(), String> {
    match home.read_record(id) {
        Ok(Some(_)) => Ok(()),
        Ok(None) => home
            .start(id, &land_red_goal(red, &cure_arm(setting)), ScopePolicy::default(), crate::now_secs())
            .map(|_| ())
            .map_err(|e| format!("{id}: {e}")),
        Err(e) => Err(format!("{id}: {e}")),
    }
}

pub fn cure_and_tell(red: &LandRed, id: &str, home: &FireHome, setting: &Setting, fab: &dyn Fab, tell: &Tell) -> Option<Result<String, String>> {
    let stops = match home.active_stops(None) {
        Ok(stops) => stops,
        Err(e) => return Some(Err(format!("{id}: cannot read Fire stops: {e}"))),
    };
    if stops.iter().any(|s| matches!(s.scope.as_str(), "*" | "all") || s.scope == id) {
        return None;
    }
    if let Err(e) = start_cure_record(red, id, home, setting) {
        return Some(Err(e));
    }
    let arm = cure_arm(setting);
    let events = home.log_ledger(id).verify_and_read().unwrap_or_default();
    // A verdict a restart cut before its tell is told, not cured again.
    let kept = events.iter().rev().find_map(|e| match e.kind.as_str() {
        "cure_red" => Some(crate::fire_cure::Verdict::Patch {
            patch: e.payload["patch"].as_str().unwrap_or_default().to_owned(),
            job: e.payload["job"].as_str().unwrap_or_default().to_owned(),
            red_job: e.payload["red_job"].as_str().unwrap_or_default().to_owned(),
        }),
        "cure_no" => Some(crate::fire_cure::Verdict::No(e.payload["why"].as_str().unwrap_or_default().to_owned())),
        _ => None,
    });
    let verdict = match kept {
        Some(v) => v,
        None => {
            let env = crate::fire_cure::CureEnv {
                repo: text_setting(setting, "fire.repo"),
                url: text_setting(setting, "console.voice_front_url"),
                arm,
                bridge: cure_bridge(setting, home.root()),
                cfg: crate::fire::FireConfig::read(|key| setting(key)),
                fab,
                home,
            };
            let verdict = crate::fire_cure::cure(red, id, &env);
            let ts = crate::now_secs();
            let recorded = match &verdict {
                crate::fire_cure::Verdict::Patch { patch, job, red_job } => {
                    home.record_event(id, "cure_red", json!({"note": "a patch the Fab job proved", "patch": patch, "job": job, "red_job": red_job}), ts)
                }
                crate::fire_cure::Verdict::No(why) => home.record_event(id, "cure_no", json!({"why": why}), ts),
                crate::fire_cure::Verdict::Unready(why) => home.record_event(id, "cure_unready", json!({"why": why}), ts),
            };
            if let Err((_, why)) = recorded {
                return Some(Err(format!("{id}: the verdict did not record: {why}")));
            }
            verdict
        }
    };
    if let crate::fire_cure::Verdict::Unready(why) = &verdict {
        return Some(Err(format!("{id}: {why}")));
    }
    let patch_path = home.traj_dir(id).join("files").join("patch.diff");
    let text = crate::fire_cure::verdict_text(red, &verdict, &patch_path).unwrap_or_default();
    let said = match &verdict {
        crate::fire_cure::Verdict::Patch { job, .. } => format!("patch proven by {job}"),
        crate::fire_cure::Verdict::No(why) => format!("no: {why}"),
        crate::fire_cure::Verdict::Unready(why) => why.clone(),
    };
    let told = if red.seat.is_empty() { Err("the red's row names no seat to tell".to_owned()) } else { tell(&red.seat, &text, id) };
    let _ = home.record_event(id, "told", json!({"seat": red.seat, "ok": told.is_ok(), "error": told.as_ref().err(), "verdict": said}), crate::now_secs());
    Some(told.map(|_| format!("{id}: {said}")).map_err(|e| format!("{id}: {said}; the tell failed: {e}")))
}

/// `timer:kernel:sub:fire-cure-red-land`'s body: the door's ledger's recent rows in, each owed cure run beside the
/// clock (at most [`CURES_IN_FLIGHT`] at once), never on it: a cure is a model step and Fab jobs, minutes long, and the
/// clock thread runs every other job.
struct LandRedSubBody {
    ledger: PathBuf,
    home: Arc<FireHome>,
    setting: Setting,
    poll: Duration,
    fab: Arc<dyn Fab>,
    tell: Tell,
    /// The reds whose cure runs now: a pass starts none of these again.
    inflight: Arc<Mutex<HashSet<String>>>,
}

impl Body for LandRedSubBody {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        ctx.wake_in(self.poll);
        if !py_truthy(&(self.setting)("fire.cure_red")) {
            return Outcome::Unchanged;
        }
        let rows = land_runs_rows(&self.ledger);
        let now = secs(ctx.now) as i64;
        let Some(key) = LandRedSub::new().predicate(&rows, &self.home, &self.setting, Some(now - CURE_FRESH_S)) else {
            return Outcome::Unchanged;
        };
        let reds = land_reds(&rows);
        let mut started = 0;
        for id in key.split_whitespace() {
            let mut inflight = hold(&self.inflight);
            if inflight.len() >= CURES_IN_FLIGHT {
                break;
            }
            if inflight.contains(id) {
                continue;
            }
            let Some(red) = reds.iter().rev().find(|r| land_red_trajectory_id(&r.lane, &r.tip) == id).cloned() else { continue };
            if let Err(e) = start_cure_record(&red, id, &self.home, &self.setting) {
                return Outcome::Failed(e);
            }
            inflight.insert(id.to_owned());
            drop(inflight);
            let (home, setting, fab, tell, inflight) =
                (Arc::clone(&self.home), Arc::clone(&self.setting), Arc::clone(&self.fab), Arc::clone(&self.tell), Arc::clone(&self.inflight));
            let id = id.to_owned();
            let spawned = std::thread::Builder::new().name("fire-cure-red".into()).spawn(move || {
                let _ = cure_and_tell(&red, &id, &home, &setting, fab.as_ref(), &tell);
                hold(&inflight).remove(&id);
            });
            match spawned {
                Ok(_) => started += 1,
                Err(e) => return Outcome::Failed(format!("a cure thread did not start: {e}")),
            }
        }
        if started == 0 { Outcome::Unchanged } else { Outcome::Changed }
    }
}

/// `timer:kernel:sub:fire-inbox-row`'s body: the fold's rows in, one `fleet fire inbox-row` trajectory per row id out.
struct InboxRowSubBody {
    fold: Arc<Mutex<InboxFold>>,
    home: Arc<FireHome>,
    setting: Setting,
    poll: Duration,
    /// Row ids already observed as started on disk, pruned to the live `InboxFold` window
    /// (`<= INBOX_KEEP`) so quiet ticks avoid re-reading up to 4096 `record.json` files.
    known_started: HashSet<String>,
}

impl Body for InboxRowSubBody {
    fn census(&self) -> Vec<fleetd_infra::heap::Reading> {
        vec![fleetd_infra::heap::Reading::new(
            "actuators.inbox_row_started",
            "resident.rs:InboxRowSubBody",
            "INBOX_KEEP",
        )
        .bound(INBOX_KEEP)
        .entries(self.known_started.len())]
    }

    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        ctx.wake_in(self.poll);
        let mut sub = FireInboxRowSub::new(&self.setting);
        if sub.seats.is_empty() {
            self.known_started.clear();
            return Outcome::Unchanged;
        }
        let rows: Vec<InboxRowFocus> = {
            let fold = hold(&self.fold);
            self.known_started.retain(|id| fold.keys.contains(id));
            fold.rows
                .iter()
                .filter(|r| !self.known_started.contains(&r.id))
                .map(|r| InboxRowFocus {
                    id: r.id.clone(),
                    frm: r.frm.clone(),
                    text: r.text.clone(),
                    room: r.room.clone(),
                    seat: r.seat.clone(),
                    path: r.path.clone(),
                    at: r.at,
                })
                .collect()
        };
        if rows.is_empty() {
            return Outcome::Unchanged;
        }
        let Some(key) = sub.predicate(&rows, &self.home) else {
            for row in &rows {
                self.known_started.insert(row.id.clone());
            }
            return Outcome::Unchanged;
        };
        let unstarted: HashSet<&str> = key.split_whitespace().collect();
        for row in &rows {
            if !unstarted.contains(row.id.as_str()) {
                self.known_started.insert(row.id.clone());
            }
        }
        // Checked lazily only when at least one unstarted row is due to start; fail closed on stop read errors.
        let stops = match self.home.active_stops(None) {
            Ok(stops) => stops,
            Err(e) => return Outcome::Failed(format!("cannot read Fire stops: {e}")),
        };
        let held = stops.iter().any(|s| matches!(s.scope.as_str(), "*" | "all"));
        let effective_key = if held {
            key
        } else {
            key.split_whitespace()
                .filter(|id| {
                    let tid = inbox_row_trajectory_id(id);
                    !stops.iter().any(|s| s.scope == tid)
                })
                .collect::<Vec<_>>()
                .join(" ")
        };
        if !held && effective_key.is_empty() {
            return Outcome::Unchanged;
        }
        let ts = secs(ctx.now) as u64;
        let mut started = Vec::new();
        sub.fire(
            &effective_key,
            &rows,
            held,
            &self.home,
            ts,
            &mut |row: &InboxRowFocus| started.push(row.id.clone()),
        );
        for id in &started {
            self.known_started.insert(id.clone());
        }
        if started.is_empty() { Outcome::Unchanged } else { Outcome::Changed }
    }
}

/// `timer:kernel:sub:fire-cure-red-unattributed`'s body: the keeper's verdict ledger in, one cure-a-red trajectory
/// per due unattributed red run out, while `fire.cure_red` is on.
struct CureRedSubBody {
    ledger: Option<PathBuf>,
    home: Arc<FireHome>,
    setting: Setting,
    poll: Duration,
}

impl Body for CureRedSubBody {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        ctx.wake_in(self.poll);
        if !py_truthy(&(self.setting)("fire.cure_red")) {
            return Outcome::Unchanged;
        }
        let verdicts = keeper_rows(self.ledger.as_deref());
        let covered = covered_tests(
            &verdicts
                .iter()
                .find(|r| r.get("current").and_then(Value::as_bool) == Some(true))
                .cloned()
                .unwrap_or(Value::Null),
        );
        let sub = CureRedSub::new();
        let ts = secs(ctx.now) as u64;
        let Some(key) = sub.red_predicate(&verdicts, &self.home, &self.setting, &covered) else {
            return Outcome::Unchanged;
        };
        sub.red_fire(&key, &verdicts, &self.home, ts, &self.setting);
        match self.home.read_record(&key) {
            Ok(Some(_)) => Outcome::Changed,
            // A record that did not start is a fault, never a silent zero (CLAUDE.md: a wrong number is worse).
            Ok(None) => Outcome::Failed(format!("{key} did not start")),
            Err(e) => Outcome::Failed(format!("{key}: {e}")),
        }
    }
}

#[derive(Debug, Default)]
pub struct InboxFold {
    pub rows: Vec<InboxRow>,
    keys: HashSet<String>,
}

impl InboxFold {
    fn apply(&mut self, row: InboxRow) {
        if self.keys.contains(&row.id) {
            if let Some(slot) = self.rows.iter_mut().find(|r| r.id == row.id) {
                *slot = row;
            }
            return;
        }
        self.keys.insert(row.id.clone());
        self.rows.push(row);
        while self.rows.len() > INBOX_KEEP {
            if let Some(old) = self.rows.first() {
                self.keys.remove(&old.id);
                self.rows.remove(0);
            } else {
                break;
            }
        }
    }
}

/// The `fire-inbox-rows` source body.
struct InboxRows {
    fold: Arc<Mutex<InboxFold>>,
    setting: Setting,
    chat: PathBuf,
    rooms: Rooms,
    path_of: PathOf,
    inbox_state: InboxState,
    stamp: Arc<dyn Fn(f64) -> String + Send + Sync>,
    watches: BTreeMap<String, Watch>,
    /// Parsed rows of this run, folded once the watches are done (the event carries no text).
    fresh: Vec<InboxRow>,
}

fleetd_infra::heap_size!(InboxRow; id, frm, text, ts, dm, to, room, path, seat);
fleetd_infra::heap_size!(InboxFold; rows, keys);

impl Body for InboxRows {
    fn census(&self) -> Vec<fleetd_infra::heap::Reading> {
        vec![fleetd_infra::heap::Reading::new("actuators.inbox", "resident.rs:InboxFold", "INBOX_KEEP").bound(INBOX_KEEP).read(&self.fold, |r, fold| r.of(fold.rows.len(), fold))]
    }

    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let now = secs(ctx.now);
        let named = words(&self.setting, "fire.inbox_seats");
        if named.is_empty() {
            self.watches.clear();
            return Outcome::Unchanged;
        }
        self.watches.retain(|s, _| named.contains(s));
        let mut faults: Vec<String> = Vec::new();
        for seat in &named {
            if !self.watches.contains_key(seat) {
                // A word that is no seat name (`..`, a `/`) names no inbox: the join refuses it, and that is a fault.
                let state = match (self.inbox_state)(seat) {
                    Ok(state) => state,
                    Err(why) => {
                        faults.push(why);
                        continue;
                    }
                };
                #[cfg(unix)]
                let made = {
                    use std::os::unix::fs::DirBuilderExt;
                    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&state)
                };
                #[cfg(not(unix))]
                let made = std::fs::create_dir_all(&state);
                if let Err(e) = made {
                    faults.push(format!("{}: {e}", state.display()));
                    continue;
                }
                // From now: a seat named while rows sit unread does not sort its backlog.
                let since = (self.stamp)(now);
                self.watches.insert(seat.clone(), Watch::new(&self.chat, seat, &state, &since));
            }
        }
        self.fresh.clear();
        for room in (self.rooms)() {
            let Ok(path) = (self.path_of)(&room) else { continue };
            let path_str = path.display().to_string();
            for (seat, w) in self.watches.iter_mut() {
                if !w.wanted(&path) {
                    continue;
                }
                for id in w.rows(&path) {
                    self.fresh.push(InboxRow {
                        id: id.clone(),
                        frm: String::new(),
                        text: String::new(),
                        ts: String::new(),
                        dm: Value::Null,
                        to: Vec::new(),
                        room: room.clone(),
                        path: path_str.clone(),
                        seat: seat.clone(),
                        at: now,
                    });
                    ctx.emit_at(
                        "inbox.row",
                        &id,
                        json!({"seat": seat, "room": room, "id": id, "path": path_str}),
                        instant(now),
                    );
                }
            }
        }
        for w in self.watches.values_mut() {
            if let Some(why) = w.fault.take() {
                faults.push(why);
            }
        }
        let fresh = std::mem::take(&mut self.fresh);
        let had_fresh = !fresh.is_empty();
        if had_fresh {
            let mut fold = hold(&self.fold);
            for r in fresh {
                fold.apply(r);
            }
        }
        if !faults.is_empty() {
            Outcome::Failed(faults.join("; "))
        } else if had_fresh {
            Outcome::Changed
        } else {
            Outcome::Unchanged
        }
    }

    fn query(&self, _args: &[String]) -> Option<Vec<String>> {
        // The source job is not the projection; `fleet q fire-inbox` reads the projection body below.
        None
    }
}

/// The `fire-inbox` projection body (`fleet q fire-inbox`).
struct InboxQuery {
    fold: Arc<Mutex<InboxFold>>,
}

impl Body for InboxQuery {
    fn run(&mut self, _ctx: &mut Ctx) -> Outcome {
        Outcome::Unchanged
    }

    fn query(&self, _args: &[String]) -> Option<Vec<String>> {
        let fold = hold(&self.fold);
        let rows: Vec<&InboxRow> = fold.rows.iter().rev().take(20).collect();
        let mut seats: Vec<String> = rows.iter().map(|r| r.seat.clone()).collect();
        seats.sort();
        seats.dedup();
        let mut out = vec![format!(
            "rows sorted for {} (fire.inbox_seats), newest last; the record: fleet fire inbox",
            if seats.is_empty() { "no seat".to_string() } else { seats.join(", ") }
        )];
        for r in rows {
            out.push(format!("  {} {} #{}", r.seat, r.id, r.room));
        }
        Some(out)
    }
}


pub const EXPERT_EXPIRE_JOB: &str = "timer:pass:expert-expire";

pub struct ExpertExpire {
    setting: Setting,
    dir: PathBuf,
}

impl ExpertExpire {
    pub fn new(setting: Setting, dir: PathBuf, _now: f64) -> Self {
        Self { setting, dir }
    }

    fn expire_idle(&self, now: f64) -> Result<(Vec<Value>, bool), String> {
        let expiry = fleetd_seats::experts::Expiry {
            idle_s: num(&self.setting, "experts.idle_expire_s", 3600.0).trunc(),
            lock_wait_s: num(&self.setting, "handoff.experts_lock_wait_s", 2.0),
            // `_setting_bool`: Python truthiness of the value; absent reads the default (False).
            bg_host: py_truthy(&(self.setting)("experts.claude_bg_host")),
        };
        let expired = fleetd_seats::experts::expire_idle(&self.dir, expiry, true, None, now).map_err(|e| e.to_string())?;
        let changed = expired.iter().any(|e| e["archived"] == json!(true));
        Ok((expired, changed))
    }
}

impl Body for ExpertExpire {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let every = num(&self.setting, "experts.expire_every_s", 300.0).max(1.0);
        ctx.wake_in(fleetd_infra::time::safe_duration_secs(every));
        let now = secs(ctx.now);
        match self.expire_idle(now) {
            Ok((expired, _)) => {
                let archived = expired.iter().filter(|e| e["archived"] == json!(true)).count() as u64;
                let cleanup_errors = expired.iter().filter(|e| e.get("cleanup_error").is_some()).count() as u64;
                if archived > 0 || cleanup_errors > 0 {
                    Outcome::Changed
                } else {
                    Outcome::Unchanged
                }
            }
            Err(e) => Outcome::Failed(e),
        }
    }
}

// ================================================================================================================
// Mount (called by fleetd-front's duties_at with the seams it owns)
// ================================================================================================================

/// The seams duty 14's resident bodies need from the front.
pub struct Resident {
    pub setting: Setting,
    pub tell: Tell,
    pub chat_dir: PathBuf,
    pub rooms: Rooms,
    pub path_of: PathOf,
    /// A served seat's inbox state dir.
    pub inbox_state: InboxState,
    pub experts_dir: PathBuf,
}

/// Every ledger job whose setting says it should run but whose body is not mounted, one line each:
/// `<job>  (<duty>; <setting> reads <value>)`, in ledger order (the id order the registry keeps).
///
/// The setting is the registration's own schedule key (`schedule_setting`, else `interval_setting`): a row whose key
/// names a parenthesised or `LITERAL` word, or a job whose kind is its own body (a unit timer, a remedy, a projection)
/// is not judged. A key that reads off (`false`, `0`, `off`, `never`, `false`, `disabled`, ...) means the setting
/// itself says do not run, so it is not listed; a keyed family (`frictionpilot.*`) reads its `<family>.enabled`.
///
/// The value is the one the served front reads: `bones.settings()` is the file's values, and the shipped catalog
/// default stands in for a key the file omits (an absent key is the default, never "nothing"). `fire.cure_red` ships
/// false, so the cure-red rows (whose body reads that one switch; the ledger names no schedule key for them) are
/// silent until it is flipped on, and then they are named if no body is mounted to read it.
///
/// On a local install a shipped default is nobody's word: only a key its own settings file states is listed (the 0.1.3
/// walk: 39 such rows were most of what a fresh install printed first).
pub fn unmounted_should_run(bones: &fleetd_bones::Bones, kind: InstallKind) -> Vec<String> {
    let owed = |key: &str| kind == InstallKind::Deployed || bones.settings().raw(key).is_some();
    let mut out = Vec::new();
    for r in bones.registrations() {
        if r.is_unit_timer() || r.id.starts_with("timer:kernel:remedy:") || r.id.starts_with("timer:kernel:proj:") {
            continue;
        }
        // A job the ledger says is served elsewhere or dropped owes no body here, whatever its setting reads.
        if bones.job(&r.id).is_some_and(|j| {
            j.mounted || matches!(j.unbuilt(), Outcome::ServedElsewhere(_) | Outcome::Dropped(_))
        }) {
            continue;
        }
        let Some(key) = r.schedule_setting.as_deref().or(r.interval_setting.as_deref()) else {
            // The cure-red subscriptions: the ledger names no schedule key, their body reads `fire.cure_red`.
            if r.id.contains("fire-cure-red") {
                let value = effective_setting(bones, "fire.cure_red");
                if py_truthy(&value) && owed("fire.cure_red") {
                    out.push(format!("{}  ({}; fire.cure_red reads {value})", r.id, duty_of(r)));
                }
            }
            continue;
        };
        if key.is_empty() || key.starts_with('(') || key.starts_with("LITERAL") {
            continue;
        }
        // The ledger notes some keys beside their names (`bones.poll_s (polled each pass)`): the key is the first word.
        let key = key.split_whitespace().next().filter(|word| word.contains('.')).unwrap_or(key);
        let value = effective_setting(bones, key);
        // A keyed family (`frictionpilot.*`, `gcloop.*`) names its switch at `<family>.enabled`: read that when the
        // family key itself is no setting, so a family whose switch is off is not listed as should-run.
        let switch = key.strip_suffix(".*").filter(|_| value.is_null()).map(|family| format!("{family}.enabled"));
        let value = switch.as_deref().map_or(value, |s| effective_setting(bones, s));
        // A dotted key nobody set and no catalog ships is a retired switch: it says nothing.
        if value.is_null() && key.contains('.') {
            continue;
        }
        if setting_says_off(&value) || !owed(switch.as_deref().unwrap_or(key)) {
            continue;
        }
        out.push(format!("{}  ({}; {key} reads {value})", r.id, duty_of(r)));
    }
    out
}

/// The duty whose body a registration is, for a print: `duty 14`, or `unowned`. The ledger's `producer_duty` (whose
/// crate mounts the body) wins over its `duty` (the clock it rides), as `fleet q jobs` lists it.
fn duty_of(r: &fleetd_bones::registry::Registration) -> String {
    r.producer_duty
        .as_u64()
        .and_then(|d| u8::try_from(d).ok())
        .or_else(|| r.duty())
        .map_or("unowned".to_string(), |d| format!("duty {d}"))
}

/// A setting as the file has it, else its shipped catalog default (an absent key is the default, never "nothing").
fn effective_setting(bones: &fleetd_bones::Bones, key: &str) -> Value {
    if let Some(v) = bones.settings().raw(key) {
        return v.clone();
    }
    static CATALOG: std::sync::OnceLock<fleetd_store::settings::catalog::Catalog> = std::sync::OnceLock::new();
    let catalog = CATALOG.get_or_init(fleetd_store::settings::catalog::Catalog::shipped_fleet);
    catalog.default_of(key).map(fleetd_store::settings::val::to_serde).unwrap_or(Value::Null)
}

/// `q.rs setting_disables_interval`'s own reading of a value, one definition: a boolean false, a number <= 0, or one
/// of the words a schedule reads as off.
fn setting_says_off(v: &Value) -> bool {
    match v {
        Value::Bool(false) => true,
        Value::Number(n) => n.as_f64().is_some_and(|x| x <= 0.0),
        Value::String(s) => {
            matches!(s.trim().to_ascii_lowercase().as_str(), "" | "0" | "off" | "never" | "false" | "disabled")
        }
        _ => false,
    }
}

/// The release print: one line per job [`unmounted_should_run`] finds, or one line saying every job whose setting
/// says run is mounted (a local install with none prints nothing). Written to stderr (the start log's stream) and
/// returned, so a test reads what the release said.
pub fn report_unmounted(bones: &fleetd_bones::Bones, kind: InstallKind) -> Vec<String> {
    let rows = unmounted_should_run(bones, kind);
    let lines = if rows.is_empty() && kind == InstallKind::Local {
        Vec::new()
    } else if rows.is_empty() {
        vec!["duty 14 release: every ledger job whose setting says run is mounted".to_string()]
    } else {
        rows.into_iter()
            .map(|row| format!("duty 14 release: unmounted but its setting says run: {row}"))
            .collect()
    };
    for line in &lines {
        eprintln!("{line}");
    }
    lines
}

/// The two homes the fire subscriptions read: `(fire home, fab home)`.
///
/// The fire home is `<global>/fire`, the path the front itself names for the inbox state (`fire_inbox_state`,
/// fleetd-front/src/lib.rs) and fire's own root. The fab home is the one beside the fleet home of `global`: the same
/// two legs [`fleetd_gates::land::duty::homes`] reads (`<fleet home>/_global/fleetd-front` unwraps to the fleet home,
/// any other global takes its parent), reached through [`fleetd_infra::fabhome::beside`] so `FAB_HOME` still wins.
/// fleetd-actuators cannot call `duty::homes` (fleetd-gates is not its dependency), so this is the rule named, not a
/// guess: change one and the other is wrong.
pub fn fire_mounts(fleet_global: &Path) -> (PathBuf, PathBuf) {
    let fleet_home = match fleet_global.file_name().and_then(|n| n.to_str()) {
        Some("fleetd-front")
            if fleet_global.parent().and_then(|p| p.file_name()).and_then(|n| n.to_str()) == Some("_global") =>
        {
            fleet_global.parent().and_then(Path::parent).map(Path::to_path_buf)
        }
        _ => fleet_global.parent().map(Path::to_path_buf),
    }
    .unwrap_or_else(|| fleet_global.to_path_buf());
    (fleet_global.join("fire"), fleetd_infra::fabhome::beside(&fleet_home))
}

/// Mount every duty-14 resident body owned by `fleetd-actuators`. `timer:pass:friction` is mounted by `fleetd-front`
/// (`frictionpass::mount`) because it binds `fleetd-hooks` and `fleetd-tasks`.
pub fn mount(bones: &fleetd_bones::Bones, r: &Resident) -> Result<(), String> {
    let poll = fleetd_infra::time::safe_duration_secs(num(&r.setting, "bones.poll_s", 60.0).max(1.0));
    let add = |job: &str, label: &str, inputs: Vec<Input>, due_in: Option<Duration>, doc: &str, body: Box<dyn Body>| {
        bones
            .mount(job, Mount { inputs, due_in, at_start: true, doc: doc.into(), body })
            .map_err(|e| format!("duty 14 {label}: {e}"))
    };
    let proj = |name: &str, label: &str, doc: &str, body: Box<dyn Body>| {
        bones
            .project(name, 14, Mount { inputs: Vec::new(), due_in: None, at_start: false, doc: doc.into(), body })
            .map_err(|e| format!("duty 14 {label}: {e}"))
    };

    // -- feedback: tail source, projection, kudos subscription ---------------------------------------------
    let feedback = Arc::new(Mutex::new(Feedback::default()));
    let mood = bones.state_root().join(".state").join("seat-mood.jsonl");
    add(
        FEEDBACK_TAIL_JOB,
        "feedback tail",
        vec![Input::File(mood.with_file_name("seat-mood.jsonl.1")), Input::File(mood.clone())],
        None,
        "the check-in history's pain tags and kudos, as feedback.pain/feedback.kudos",
        Box::new(CheckinTail::new(Arc::clone(&feedback), mood)),
    )?;
    proj(
        "feedback",
        "feedback projection",
        "the pains seats name (the planner lifts rows pinned to them) and kudos told to their seat",
        Box::new(FeedbackQuery { state: Arc::clone(&feedback), setting: Arc::clone(&r.setting) }),
    )?;
    add(
        FEEDBACK_SUB,
        "feedback-kudos",
        vec![Input::Job(FEEDBACK_TAIL_JOB.into())],
        Some(poll),
        "each fresh kudos told once to its seat while the teammates control is on",
        Box::new(KudosSub {
            state: Arc::clone(&feedback),
            setting: Arc::clone(&r.setting),
            tell: Arc::clone(&r.tell),
            told: HashSet::new(),
            poll,
        }),
    )?;

    // -- fire inbox: rows source, projection, row subscription ----------------------------------------------
    let inbox = Arc::new(Mutex::new(InboxFold::default()));
    let stamp = Arc::new(crate::fire_store::stamp) as Arc<dyn Fn(f64) -> String + Send + Sync>;
    add(
        INBOX_SOURCE_JOB,
        "fire-inbox-rows",
        vec![Input::Dir(r.chat_dir.clone()), Input::Dir(r.chat_dir.join("dm"))],
        None,
        "new chat rows addressed to the seats fire.inbox_seats names, as inbox.row",
        Box::new(InboxRows {
            fold: Arc::clone(&inbox),
            setting: Arc::clone(&r.setting),
            chat: r.chat_dir.clone(),
            rooms: Arc::clone(&r.rooms),
            path_of: Arc::clone(&r.path_of),
            inbox_state: Arc::clone(&r.inbox_state),
            stamp,
            watches: BTreeMap::new(),
            fresh: Vec::new(),
        }),
    )?;
    proj(
        "fire-inbox",
        "fire-inbox projection",
        "rows sorted for the seats fire.inbox_seats names; the record is `fleet fire inbox`",
        Box::new(InboxQuery { fold: Arc::clone(&inbox) }),
    )?;

    let (fire_root, fab_home) = fire_mounts(&r.experts_dir);
    let fire_home = Arc::new(FireHome::open(&fire_root).map_err(|e| format!("duty 14 fire home: {e}"))?);
    add(
        INBOX_ROW_SUB,
        "fire-inbox-row",
        vec![Input::Job(INBOX_SOURCE_JOB.into())],
        Some(poll),
        "one `fleet fire inbox-row` trajectory per new chat row id, in the seat fire.inbox_seats names",
        Box::new(InboxRowSubBody {
            fold: Arc::clone(&inbox),
            home: Arc::clone(&fire_home),
            setting: Arc::clone(&r.setting),
            poll,
            known_started: HashSet::new(),
        }),
    )?;
    let keeper = keeper_ledger(
        &fab_home,
        &[
            match (r.setting)("land.meter.repo") {
                Value::String(s) => s.trim().to_string(),
                _ => String::new(),
            },
            match (r.setting)("keeper_lag.repo") {
                Value::String(s) => s.trim().to_string(),
                _ => String::new(),
            },
        ],
        bones.state_root(),
        &r.setting,
    );
    add(
        RED_CURE_SUB_UNATTRIBUTED,
        "fire-cure-red-unattributed",
        keeper
            .as_ref()
            .map(|p| vec![Input::File(p.clone())])
            .unwrap_or_default(),
        Some(poll),
        "one cure-a-red trajectory per unattributed red run while fire.cure_red is on",
        Box::new(CureRedSubBody {
            ledger: keeper.clone(),
            home: Arc::clone(&fire_home),
            setting: Arc::clone(&r.setting),
            poll,
        }),
    )?;
    add(
        RED_CURE_SUB,
        "fire-cure-red",
        keeper
            .as_ref()
            .map(|p| vec![Input::File(p.clone())])
            .unwrap_or_default(),
        Some(poll),
        "the attributed cure branch: owes nothing while no reader of the keeper's episodes is wired",
        Box::new(CureRedSubBody {
            ledger: keeper,
            home: Arc::clone(&fire_home),
            setting: Arc::clone(&r.setting),
            poll,
        }),
    )?;

    let land_runs = land_runs_ledger(&r.experts_dir, &r.setting);
    add(
        LAND_RED_SUB,
        "fire-cure-red-land",
        vec![Input::File(land_runs.clone())],
        Some(poll),
        "one cure-a-red trajectory per RESULT red for one lane in land_runs.jsonl, while fire.cure_red is on",
        Box::new(LandRedSubBody {
            ledger: land_runs,
            home: Arc::clone(&fire_home),
            setting: Arc::clone(&r.setting),
            poll,
            fab: Arc::new(crate::fire_cure::FabCli),
            tell: Arc::clone(&r.tell),
            inflight: Arc::new(Mutex::new(HashSet::new())),
        }),
    )?;

    // -- experts idle expiry pass -----------------------------------------------------------------------------
    add(
        EXPERT_EXPIRE_JOB,
        "expert-expire",
        vec![Input::File(r.experts_dir.join("session-experts.json"))],
        Some(fleetd_infra::time::safe_duration_secs(num(&r.setting, "experts.expire_every_s", 300.0).max(1.0))),
        "warm experts idle past experts.idle_expire_s archived, every experts.expire_every_s",
        Box::new(ExpertExpire::new(
            Arc::clone(&r.setting),
            r.experts_dir.clone(),
            secs(now_system_time()),
        )),
    )?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setting_of(pairs: &[(&str, Value)]) -> Setting {
        let map: BTreeMap<String, Value> = pairs.iter().map(|(k, v)| (k.to_string(), v.clone())).collect();
        Arc::new(move |key: &str| map.get(key).cloned().unwrap_or(Value::Null))
    }

    #[test]
    fn pains_of_names_each_slug_once_sorted() {
        assert_eq!(pains_of("pain:deploy-red and PAIN:Deploy-Red again"), vec!["deploy-red"]);
        assert_eq!(pains_of("xpain:nope pain:ok-1 pain:ok-2"), vec!["ok-1", "ok-2"]);
        assert_eq!(pains_of("pain:a"), Vec::<String>::new()); // slug needs 2+ chars
        assert_eq!(pains_of("no pains here"), Vec::<String>::new());
    }

    #[test]
    fn decode_checkin_kudos_and_pain() {
        let now = 1_700_000_000.0;
        let line = r#"{"seat":"lead-a","id":"k1","kind":"kudos","from":"seat-b","sticker":"ship-it","for":"the fix","why":"nice","at":1699999999}"#;
        let DecodeAction::Events(evs) = decode_checkin(line, now) else { panic!("events") };
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].etype, "feedback.kudos");
        assert_eq!(evs[0].key, "kudos/k1");
        assert_eq!(evs[0].data["sticker"], json!("ship-it"));

        let line = r#"{"seat":"seat-b","id":"c1","rating":4,"blocker":"pain:deploy-red stuck","ts":"2026-11-14T00:00:00Z"}"#;
        let DecodeAction::Events(evs) = decode_checkin(line, now) else { panic!("events") };
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].etype, "feedback.pain");
        assert_eq!(evs[0].key, "c1:deploy-red");
        assert_eq!(evs[0].data["rating"], json!(4));

        // A row with no id keys its pain events `seat@<at>`.
        let line = r#"{"seat":"seat-c","rating":2,"win":"pain:flaky-test passed"}"#;
        let DecodeAction::Events(evs) = decode_checkin(line, now) else { panic!("events") };
        assert!(evs[0].key.starts_with("seat-c@"));
        assert!(evs[0].key.ends_with(":flaky-test"));

        // Garbage and seat-less rows decode to nothing.
        assert!(matches!(decode_checkin("not json", now), DecodeAction::Events(e) if e.is_empty()));
        assert!(matches!(decode_checkin(r#"{"rating":3}"#, now), DecodeAction::Events(e) if e.is_empty()));
    }

    #[test]
    fn feedback_projection_ranks_inside_window() {
        let mut st = Feedback::default();
        let now = 1_000_000.0;
        st.apply(&RawEvent {
            etype: "feedback.pain".into(),
            at: now - 10.0,
            key: "a:x".into(),
            data: json!({"seat": "s1", "slug": "deploy-red"}),
        });
        st.apply(&RawEvent {
            etype: "feedback.pain".into(),
            at: now - 20.0,
            key: "b:x".into(),
            data: json!({"seat": "s2", "slug": "deploy-red"}),
        });
        st.apply(&RawEvent {
            etype: "feedback.pain".into(),
            at: now - 30.0,
            key: "c:x".into(),
            data: json!({"seat": "s3", "slug": "old-pain"}),
        });
        let ranked = st.rank(now, 100.0);
        assert_eq!(ranked[0]["slug"], json!("deploy-red"));
        assert_eq!(ranked[0]["count"], json!(2));
        // A narrower window drops the oldest slug.
        let ranked = st.rank(now, 25.0);
        assert_eq!(ranked.len(), 1);
        assert_eq!(ranked[0]["slug"], json!("deploy-red"));
    }

    #[test]
    fn inbox_addressed_forms() {
        let row = |id: &str, frm: &str, text: &str, dm: Value, to: Vec<&str>| InboxRow {
            id: id.into(),
            frm: frm.into(),
            text: text.into(),
            ts: String::new(),
            dm,
            to: to.into_iter().map(str::to_string).collect(),
            room: "r".into(),
            path: String::new(),
            seat: String::new(),
            at: 0.0,
        };
        // The seat's own DM lane.
        assert!(inbox_addressed(&row("1", "other", "hi", json!("lead-a"), vec![]), "lead-a"));
        // An addressee canonical.
        assert!(inbox_addressed(&row("2", "other", "hi", Value::Null, vec!["lead-a"]), "lead-a"));
        // An @mention not followed by a word char.
        assert!(inbox_addressed(&row("3", "other", "hey @lead-a look", Value::Null, vec![]), "lead-a"));
        assert!(!inbox_addressed(&row("4", "other", "hey @lead-a.b nope", Value::Null, vec![]), "lead-a"));
        // From the seat itself, empty id, or nothing addressed: not a row for it.
        assert!(!inbox_addressed(&row("5", "lead-a", "@lead-a", json!("lead-a"), vec!["lead-a"]), "lead-a"));
        assert!(!inbox_addressed(&row("", "other", "@lead-a", Value::Null, vec![]), "lead-a"));
        assert!(!inbox_addressed(&row("6", "other", "no mention", Value::Null, vec![]), "lead-a"));
    }

    #[test]
    fn inbox_parse_reads_addressees() {
        let raw = json!({"id":"r1","from":"seat-b","text":"@lead-a hi","ts":"2026-11-14T00:00:00Z",
            "addressees":[{"canonical":"lead-a"}],"dm":null});
        let parsed = inbox_parse(raw.as_object().unwrap(), "fleet");
        assert_eq!(parsed.id, "r1");
        assert_eq!(parsed.to, vec!["lead-a".to_string()]);
        assert_eq!(parsed.room, "fleet");
    }

    #[test]
    fn expert_expire_archives_idle_warm_expert() {
        let dir = std::env::temp_dir().join(format!("resident-expire-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let registry = dir.join("session-experts.json");
        let old = "2026-11-14T00:00:00Z"; // far past any idle window
        // Plain JSON with a @OLD@ slot filled by replace: no format-string braces.
        let tpl = r#"{"s-expired":{"domain":"dom","state":"warm","last_used":"@OLD@","seat":"lead-a"},
            "s-warm":{"domain":"dom","state":"warm","last_used":"2999-01-01T00:00:00Z"},
            "s-retired":{"domain":"dom","state":"warm","last_used":"@OLD@","retired":"x"},
            "s-cold":{"domain":"dom","state":"cold","last_used":"@OLD@"}}"#;
        std::fs::write(&registry, tpl.replace("@OLD@", old)).unwrap();
        let setting = setting_of(&[("experts.idle_expire_s", json!(3600.0))]);
        let body = ExpertExpire::new(setting, dir.clone(), 1_800_000_000.0);
        let (expired, changed) = body.expire_idle(1_800_000_000.0).unwrap();
        assert!(changed);
        assert_eq!(expired.len(), 1);
        assert_eq!(expired[0]["sid"], json!("s-expired"));
        assert_eq!(expired[0]["archived"], json!(true));
        let after: Value = fleetd_infra::json::decode(&std::fs::read(&registry).unwrap()).unwrap();
        assert_eq!(after["s-expired"]["state"], json!("archived"));
        assert!(after["s-expired"]["archived_at"].is_string());
        assert_eq!(after["s-warm"]["state"], json!("warm"));
        assert_eq!(after["s-retired"]["state"], json!("warm")); // retired rows untouched
        assert_eq!(after["s-cold"]["state"], json!("cold"));
        // A second pass finds nothing to archive.
        let (expired2, changed2) = body.expire_idle(1_800_000_000.0).unwrap();
        assert!(!changed2 && expired2.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn wait_runs(bones: &fleetd_bones::Bones, id: &str, want: u64) -> fleetd_bones::clock::JobBook {
        let began = std::time::Instant::now();
        loop {
            if let Some(job) = bones.job(id).filter(|j| j.runs >= want) {
                return job;
            }
            assert!(
                began.elapsed() < Duration::from_secs(10),
                "{id} did not reach {want} run(s)"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn inbox_rows_reports_changed_when_fresh_rows_arrive() {
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::time::Instant;

        struct WakeProbe(Arc<AtomicU64>);
        impl Body for WakeProbe {
            fn run(&mut self, _ctx: &mut Ctx) -> Outcome {
                self.0.fetch_add(1, Ordering::SeqCst);
                Outcome::Unchanged
            }
        }

        let root = std::env::temp_dir().join(format!("resident-inbox-changed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let chat_dir = root.join("chat");
        let inbox_root = root.join("inbox");
        let experts_dir = root.join("experts");
        std::fs::create_dir_all(chat_dir.join("dm")).unwrap();
        std::fs::create_dir_all(&inbox_root).unwrap();
        std::fs::create_dir_all(&experts_dir).unwrap();
        std::fs::write(experts_dir.join("session-experts.json"), "{}").unwrap();
        let room_path = chat_dir.join("general.jsonl");
        std::fs::write(&room_path, "").unwrap();

        let bones = fleetd_bones::Bones::start_in(&root, &|_: &str| None).unwrap();
        let chat_for_path = chat_dir.clone();
        let resident = Resident {
            setting: setting_of(&[("fire.inbox_seats", json!(["lead-a"]))]),
            tell: Arc::new(|_, _, _| Ok(())),
            chat_dir,
            rooms: Arc::new(|| vec!["general".to_string()]),
            path_of: Arc::new(move |room| Ok(chat_for_path.join(format!("{room}.jsonl")))),
            inbox_state: Arc::new(move |seat| Ok(inbox_root.join(seat))),
            experts_dir,
        };
        mount(&bones, &resident).unwrap();

        let first = wait_runs(&bones, INBOX_SOURCE_JOB, 1);
        assert_eq!(
            first.last.as_ref().expect("recorded start run").outcome,
            Outcome::Unchanged
        );

        let woke = Arc::new(AtomicU64::new(0));
        bones
            .project(
                "inbox-changed-probe",
                14,
                Mount {
                    inputs: vec![Input::Job(INBOX_SOURCE_JOB.into())],
                    due_in: None,
                    at_start: false,
                    doc: "test probe waking when fire-inbox-rows reports Changed".into(),
                    body: Box::new(WakeProbe(Arc::clone(&woke))),
                },
            )
            .unwrap();

        let mut row = json!({
            "id": "row-1",
            "from": "seat-b",
            "text": "@lead-a ping",
            "ts": "2999-01-01T00:00:00Z",
            "dm": null,
            "addressees": [{"canonical": "lead-a"}]
        })
        .to_string();
        row.push('\n');
        std::fs::write(&room_path, row).unwrap();

        let after_row = wait_runs(&bones, INBOX_SOURCE_JOB, first.runs + 1);
        let q = bones.cli(&["q".into(), "fire-inbox".into()]);
        assert_eq!(q.rc, 0, "fleet q fire-inbox failed: {q:?}");
        let lines = &q.lines;
        assert!(
            lines.iter().any(|line| line.contains("row-1")),
            "expected folded row-1 in fire-inbox projection, got: {lines:?}"
        );
        let last = after_row.last.as_ref().expect("recorded run after fresh row");
        let outcome = &last.outcome;
        assert_eq!(
            *outcome,
            Outcome::Changed,
            "fresh inbox rows must report Outcome::Changed, got {outcome:?}"
        );

        let began = Instant::now();
        while woke.load(Ordering::SeqCst) == 0 {
            assert!(
                began.elapsed() < Duration::from_secs(10),
                "downstream job did not wake after INBOX_SOURCE_JOB reported Changed"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(woke.load(Ordering::SeqCst), 1);

        bones.ask(INBOX_SOURCE_JOB).unwrap();
        let quiet = wait_runs(&bones, INBOX_SOURCE_JOB, after_row.runs + 1);
        assert_eq!(
            quiet.last.as_ref().expect("recorded quiet run").outcome,
            Outcome::Unchanged
        );
        assert_eq!(woke.load(Ordering::SeqCst), 1);

        bones.stop();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn checkin_tail_reports_changed_and_wakes_kudos_sub_on_fresh_event() {
        let root = std::env::temp_dir().join(format!("resident-checkin-changed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let state_dir = root.join(".state");
        let chat_dir = root.join("chat");
        let inbox_root = root.join("inbox");
        let experts_dir = root.join("experts");
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::create_dir_all(chat_dir.join("dm")).unwrap();
        std::fs::create_dir_all(&inbox_root).unwrap();
        std::fs::create_dir_all(&experts_dir).unwrap();
        std::fs::write(experts_dir.join("session-experts.json"), "{}").unwrap();
        let mood_path = state_dir.join("seat-mood.jsonl");
        std::fs::write(&mood_path, "").unwrap();

        let told: Arc<Mutex<Vec<(String, String, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let told_cb = Arc::clone(&told);

        let bones = fleetd_bones::Bones::start_in(&root, &|_: &str| None).unwrap();
        let chat_for_path = chat_dir.clone();
        let resident = Resident {
            // Long poll interval so FEEDBACK_SUB can only wake from FEEDBACK_TAIL_JOB reporting Changed.
            setting: setting_of(&[("bones.poll_s", json!(3600.0))]),
            tell: Arc::new(move |seat, text, key| {
                hold(&told_cb).push((seat.to_string(), text.to_string(), key.to_string()));
                Ok(())
            }),
            chat_dir,
            rooms: Arc::new(Vec::<String>::new),
            path_of: Arc::new(move |room| Ok(chat_for_path.join(format!("{room}.jsonl")))),
            inbox_state: Arc::new(move |seat| Ok(inbox_root.join(seat))),
            experts_dir,
        };
        mount(&bones, &resident).unwrap();

        let first_tail = wait_runs(&bones, FEEDBACK_TAIL_JOB, 1);
        assert_eq!(
            first_tail.last.as_ref().expect("recorded start tail run").outcome,
            Outcome::Unchanged
        );
        let first_sub = wait_runs(&bones, FEEDBACK_SUB, 1);
        assert_eq!(
            first_sub.last.as_ref().expect("recorded start sub run").outcome,
            Outcome::Unchanged
        );
        assert!(hold(&told).is_empty());

        let now_s = secs(now_system_time()) as i64;
        let mut row = json!({
            "seat": "lead-a",
            "id": "k1",
            "kind": "kudos",
            "from": "seat-b",
            "sticker": "ship-it",
            "for": "the fix",
            "why": "nice",
            "at": now_s
        })
        .to_string();
        row.push('\n');
        std::fs::OpenOptions::new()
            .append(true)
            .open(&mood_path)
            .unwrap()
            .write_all(row.as_bytes())
            .unwrap();

        let after_kudos = wait_runs(&bones, FEEDBACK_TAIL_JOB, first_tail.runs + 1);
        let q = bones.cli(&["q".into(), "feedback".into()]);
        assert_eq!(q.rc, 0, "fleet q feedback failed: {q:?}");
        let lines = &q.lines;
        assert!(
            lines.iter().any(|line| line.contains("1 kudos kept")),
            "expected folded kudos in feedback projection, got: {lines:?}"
        );
        let tail_outcome = &after_kudos
            .last
            .as_ref()
            .expect("recorded tail run after fresh kudos")
            .outcome;
        assert_eq!(
            *tail_outcome,
            Outcome::Changed,
            "fresh check-in events must report Outcome::Changed, got {tail_outcome:?}"
        );

        let after_sub = wait_runs(&bones, FEEDBACK_SUB, first_sub.runs + 1);
        assert_eq!(
            after_sub.last.as_ref().expect("recorded kudos sub run").outcome,
            Outcome::Changed
        );
        {
            let delivered = hold(&told);
            assert_eq!(delivered.len(), 1);
            assert_eq!(delivered[0].0, "lead-a");
            assert_eq!(delivered[0].2, "kudos/k1");
        }

        bones.ask(FEEDBACK_TAIL_JOB).unwrap();
        let quiet = wait_runs(&bones, FEEDBACK_TAIL_JOB, after_kudos.runs + 1);
        assert_eq!(
            quiet.last.as_ref().expect("recorded quiet tail run").outcome,
            Outcome::Unchanged
        );
        assert_eq!(
            bones.job(FEEDBACK_SUB).expect("kudos sub job").runs,
            after_sub.runs
        );

        bones.stop();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn inbox_rows_skips_unchanged_rooms_without_rereading_heads() {
        let root = std::env::temp_dir().join(format!("resident-inbox-stat-skip-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let chat_dir = root.join("chat");
        let inbox_root = root.join("inbox");
        let experts_dir = root.join("experts");
        std::fs::create_dir_all(chat_dir.join("dm")).unwrap();
        std::fs::create_dir_all(&inbox_root).unwrap();
        std::fs::create_dir_all(&experts_dir).unwrap();
        std::fs::write(experts_dir.join("session-experts.json"), "{}").unwrap();

        let room_count = 60usize;
        let mut room_names = Vec::with_capacity(room_count);
        let mut filler = json!({
            "id": "old",
            "from": "seat-x",
            "text": "x".repeat(2048),
            "ts": "2020-01-01T00:00:00Z"
        })
        .to_string();
        filler.push('\n');
        for i in 0..room_count {
            let name = format!("room-{i:02}");
            std::fs::write(chat_dir.join(format!("{name}.jsonl")), &filler).unwrap();
            room_names.push(name);
        }

        let bones = fleetd_bones::Bones::start_in(&root, &|_: &str| None).unwrap();
        let chat_for_path = chat_dir.clone();
        let rooms_list = room_names.clone();
        let resident = Resident {
            setting: setting_of(&[("fire.inbox_seats", json!(["lead-a"]))]),
            tell: Arc::new(|_, _, _| Ok(())),
            chat_dir: chat_dir.clone(),
            rooms: Arc::new(move || rooms_list.clone()),
            path_of: Arc::new(move |room| Ok(chat_for_path.join(format!("{room}.jsonl")))),
            inbox_state: Arc::new(move |seat| Ok(inbox_root.join(seat))),
            experts_dir,
        };
        mount(&bones, &resident).unwrap();

        let first = wait_runs(&bones, INBOX_SOURCE_JOB, 1);
        let before_read = first.cost.read;
        let mut expected_runs = first.runs;

        // 10 quiet wakeups (simulating unrelated writes like stopbeacons in chat_dir).
        for _ in 0..10 {
            bones.ask(INBOX_SOURCE_JOB).unwrap();
            expected_runs += 1;
            let _ = wait_runs(&bones, INBOX_SOURCE_JOB, expected_runs);
        }
        let after_quiet = wait_runs(&bones, INBOX_SOURCE_JOB, expected_runs);
        let quiet_delta = match (before_read, after_quiet.cost.read) {
            (Some(b), Some(a)) => Some(a.saturating_sub(b)),
            _ => None,
        };

        // Append 1 real addressed row to room-00 only.
        let mut row = json!({
            "id": "fresh-1",
            "from": "seat-b",
            "text": "@lead-a hello",
            "ts": "2999-01-01T00:00:00Z",
            "dm": null,
            "addressees": [{"canonical": "lead-a"}]
        })
        .to_string();
        row.push('\n');
        {
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(chat_dir.join("room-00.jsonl"))
                .unwrap();
            f.write_all(row.as_bytes()).unwrap();
            f.sync_all().unwrap();
        }
        let after_append = wait_runs(&bones, INBOX_SOURCE_JOB, expected_runs + 1);
        let append_delta = match (after_quiet.cost.read, after_append.cost.read) {
            (Some(b), Some(a)) => Some(a.saturating_sub(b)),
            _ => None,
        };

        eprintln!(
            "INBOX_READ_METRICS rooms={} quiet_10_delta={:?}B append_1_delta={:?}B",
            room_count, quiet_delta, append_delta
        );

        let q = bones.cli(&["q".into(), "fire-inbox".into()]);
        assert_eq!(q.rc, 0, "fleet q fire-inbox failed: {q:?}");
        assert!(
            q.lines.iter().any(|l| l.contains("fresh-1")),
            "expected fresh-1 in fire-inbox projection, got: {:?}",
            q.lines
        );

        if let Some(qd) = quiet_delta {
            assert!(
                qd < 4_096,
                "10 quiet wakeups across {room_count} unchanged rooms read {qd}B (expected < 4 KiB via stat-skip)"
            );
        }
        if let Some(ad) = append_delta {
            assert!(
                ad < 8_192,
                "1 append to 1 of {room_count} rooms read {ad}B (expected < 8 KiB without rereading 59 unchanged rooms)"
            );
        }

        bones.stop();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn keeper_verdicts_file_setting_overrides_default_keeper_ledger_path() {
        let fab = Path::new("/fab-home");
        let global = Path::new("/fleet-global");
        let repos = vec!["akapug/fleet".to_string()];

        let empty_setting = setting_of(&[]);
        assert_eq!(
            keeper_ledger(fab, &repos, global, &empty_setting),
            Some(PathBuf::from("/fab-home/fleet/.state/trunk-keeper.verdicts.jsonl"))
        );

        let override_setting = setting_of(&[(
            "bones.goal.keeper_verdicts_file",
            json!("{global}/custom-verdicts.jsonl"),
        )]);
        assert_eq!(
            keeper_ledger(fab, &repos, global, &override_setting),
            Some(PathBuf::from("/fleet-global/custom-verdicts.jsonl"))
        );
    }

    #[test]
    fn red_job_of_reads_the_job_scripts_land_names() {
        // The two shapes scripts/land writes: a pre-gate red, and a train red with a set after it.
        assert_eq!(
            red_job_of("alone onto main 5c1d9bc2c599 (pre-gate): job job_08af73dcaf0f88034ac11f59 on fc8365fe038c; new reds: a, b"),
            "job_08af73dcaf0f88034ac11f59"
        );
        assert_eq!(red_job_of("job job_1a2b3c on head1234; sets: x"), "job_1a2b3c");
        // A gate that named none says `job unknown`: no id, so the cure names none.
        assert_eq!(red_job_of("job unknown on head1234"), "");
        // No `job` word at all, or a word that is not a job id.
        assert_eq!(red_job_of("at enqueue, before any ticket (LAND_PREFLIGHT): new reds: x"), "");
        assert_eq!(red_job_of("job not-an-id on head"), "");
        // The first whole id after the word wins; a later mention does not replace it.
        assert_eq!(red_job_of("job job_aa on b; then job job_bb"), "job_aa");
    }

    #[test]
    fn land_runs_rows_keeps_the_first_whole_line_when_the_cut_falls_on_a_boundary() {
        let dir = std::env::temp_dir().join(format!("land-runs-tail-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("land_runs.jsonl");
        let row = |n: usize, pad: usize| json!({"n": n, "pad": "x".repeat(pad)}).to_string() + "\n";
        let last = row(2, 100);
        let first_whole = row(1, LAND_RUNS_TAIL_BYTES as usize - last.len() - row(1, 0).len());
        let head = row(0, 50);
        std::fs::write(&path, format!("{head}{first_whole}{last}")).unwrap();
        assert_eq!((first_whole.len() + last.len()) as u64, LAND_RUNS_TAIL_BYTES, "the fixture's tail starts on a row");
        let rows = land_runs_rows(&path);
        let ns: Vec<u64> = rows.iter().filter_map(|r| r["n"].as_u64()).collect();
        assert_eq!(ns, vec![1, 2], "the row the cut starts on is whole, and must be kept; the one before it is outside");
        // A cut inside the row before: that partial row is dropped and the whole one after it kept.
        let shorter = row(1, LAND_RUNS_TAIL_BYTES as usize - last.len() - row(1, 0).len() - 1);
        std::fs::write(&path, format!("{head}{shorter}{last}")).unwrap();
        let ns: Vec<u64> = land_runs_rows(&path).iter().filter_map(|r| r["n"].as_u64()).collect();
        assert_eq!(ns, vec![1, 2], "the cut falls inside row 0, which is dropped");
        std::fs::write(&path, format!("{head}{}{last}", &first_whole[1..])).unwrap();
        let ns: Vec<u64> = land_runs_rows(&path).iter().filter_map(|r| r["n"].as_u64()).collect();
        assert_eq!(ns, vec![2], "a row the cut falls inside is partial and dropped");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
