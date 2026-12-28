
use crate::needs_act::owner_message_with_names;
use crate::rows::{read_checked, Checked};
use crate::store::{slug, ChatStore};
use fleetd_infra::time::parse_ts_epoch;
use fleetd_infra::fs::{open_no_follow, replace_atomic, ReplaceError, ReplaceOptions};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::fs::OpenOptions;
use std::io::Read;
use std::path::PathBuf;

/// The mark file's suffix beside the room's log.
pub const SUFFIX: &str = ".owner-read";

/// task/357: the "all seen up to the drawing" file's suffix beside a private lane's log — one small object
/// `{"at": epoch seconds}`, mode 600, no setting. Nothing else moves it; his own word in the lane never clears it.
pub const ALL_SEEN_SUFFIX: &str = ".lane-seen";

const MARK_MAX_BYTES: u64 = 4096;

/// The mark's object, read without following a symlink and only up to `MARK_MAX_BYTES`; anything else is no mark.
fn read_mark(store: &ChatStore, room: &str) -> Option<serde_json::Map<String, Value>> {
    let file = open_no_follow(&mark_path(store, room), OpenOptions::new().read(true), true).ok()?;
    if !file.metadata().ok()?.is_file() { return None; }
    let mut bytes = Vec::new();
    file.take(MARK_MAX_BYTES + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > MARK_MAX_BYTES { return None; }
    match serde_json::from_slice(&bytes).ok()? { Value::Object(st) => Some(st), _ => None }
}

/// Full-authority doors, retained for callers of the original API.
pub use crate::owneraway::OWNER_RAILS;

/// What landed past the owner's mark in one room.
#[derive(Clone, Debug, PartialEq)]
pub struct Unread {
    pub unread: usize,
    pub mentions: usize,
    /// How many unread rows lie past the `cap` newest and were counted without being looked at.
    pub more: usize,
    /// The rows that name him, newest first: {room, id, from, ts, text}.
    pub answers: Vec<Value>,
}

impl Unread {
    pub fn to_value(&self) -> Value {
        json!({"unread": self.unread, "mentions": self.mentions, "more": self.more, "answers": self.answers})
    }
}

pub fn mark_path(store: &ChatStore, room: &str) -> PathBuf { store.chat_dir.join(format!("{}{SUFFIX}", slug(room))) }

/// The rooms of `rooms` the owner has a mark in: one listing of the chat folder, matched on the mark's file name.
pub fn marked(store: &ChatStore, rooms: &[String]) -> BTreeSet<String> {
    let Ok(entries) = std::fs::read_dir(&store.chat_dir) else { return BTreeSet::new() };
    let names: BTreeSet<String> = entries
        .filter_map(|e| e.ok()?.file_name().into_string().ok()?.strip_suffix(SUFFIX).map(str::to_owned))
        .collect();
    rooms.iter().filter(|r| names.contains(&slug(r))).cloned().collect()
}

pub fn cursor(store: &ChatStore, room: &str, src: &Checked) -> usize {
    let Some(st) = read_mark(store, room) else { return 0 };
    if let Some(last) = st.get("rid").and_then(Value::as_str).filter(|s| !s.is_empty()).and_then(|rid| src.matching(rid).pop()) {
        return last + 1;
    }
    st.get("n").and_then(Value::as_u64).map(|n| n as usize).filter(|n| *n <= src.total()).unwrap_or(0)
}

pub fn mentions(text: &str, names: &[String]) -> bool {
    let word = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-');
    let lower = text.to_lowercase();
    lower.char_indices().any(|(i, c)| {
        if c != '@' || lower[..i].chars().next_back().is_some_and(word) { return false; }
        let rest = &lower[i + 1..];
        names.iter().any(|n| {
            let n = n.to_lowercase();
            !n.is_empty() && rest.starts_with(&n) && !rest[n.len()..].chars().next().is_some_and(word)
        })
    })
}

/// What landed past the owner's mark in `room` (read from `src`, or the room's file), or None when it cannot be read.
pub fn unread(store: &ChatStore, room: &str, cap: usize, names: &[String], src: Option<&Checked>) -> Option<Unread> {
    let owned;
    let src = match src { Some(s) => s, None => { owned = read_checked(store, room); &owned } };
    if src.fault.as_deref() == Some("unreadable") { return None; }
    let (start, total) = (cursor(store, room, src), src.total());
    if start >= total { return Some(Unread { unread: 0, mentions: 0, more: 0, answers: Vec::new() }); }
    let first = start.max(total.saturating_sub(cap));
    let omitted = first - start;
    let mut out = Unread { unread: omitted, mentions: 0, more: omitted, answers: Vec::new() };
    for row in &src.rows[first..] {
        let text = row.get("text").and_then(Value::as_str).unwrap_or("");
        if text.is_empty() || crate::render::truthy(row.get("react")) || owner_message_with_names(row, names) { continue; }
        out.unread += 1;
        if mentions(text, names) {
            out.mentions += 1;
            let from = row.get("from").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("?");
            out.answers.insert(0, json!({"room": room, "id": row.get("id"), "from": from, "ts": row.get("ts"), "text": text}));
        }
    }
    Some(out)
}

/// What the owner's own door did with a row: the voice page played it to its end (`heard`), or his chat page of that agent's
/// lane had it open, visible and inside the window for a second (`seen`). Numbers and ids only, no text.
pub const SEEN_HOW: &str = "seen";

/// The rows the voice page played to their end and the chat page showed him, one `{"row", "at_ms", "how"}` line each, beside
/// the call sheets.
pub fn heard_path(global_dir: &std::path::Path) -> PathBuf { global_dir.join("voice-calls/heard.jsonl") }

/// One `{"since_ms"}` line in that record, written once at the console's start when the record is missing: from that time on
/// the record covers every row, so a row with no sign of its own reads `not yet` and an older one reads that it was sent.
pub const SINCE_KEY: &str = "since_ms";

/// The newest part of that record that is read; a row older than its first line is not covered.
const HEARD_TAIL_BYTES: u64 = 256 * 1024;

/// What the record of his door says: the rows it signs and when, oldest first, and the `since_ms` line that opens coverage.
type Marks = (Vec<(String, i64, bool)>, Option<i64>);

/// What is known of one row an agent wrote to him, for its writer. The marks are read once, at the first row asked about.
/// The room is no longer named: a DM lane's read mark and all-seen floor are written by nobody (`mark_read` refuses a
/// `dm-` room, fleetd-console chat.rs room_of), so neither says anything of a row here.
pub struct Told<'a> {
    store: &'a ChatStore,
    marks: std::cell::OnceCell<Marks>,
}

impl<'a> Told<'a> {
    pub fn of(store: &'a ChatStore) -> Self { Self { store, marks: Default::default() } }

    pub fn word(&self, id: &str, ts: &str) -> String {
        let (marks, since) = self.marks.get_or_init(|| self.load());
        let clock = crate::ownerclock::OwnerClock::of(&self.store.settings());
        let at = parse_ts_epoch(ts).map(|t| t.floor() as i64);
        if let Some((_, t, seen)) = marks.iter().find(|(row, _, _)| row == id) {
            return format!("{} {}", if *seen { SEEN_HOW } else { "heard" }, clock.when_epoch(*t));
        }
        let (Some(at), Some(since)) = (at, *since) else { return "unknown".into() };
        if at < since { "sent, not known whether seen".into() } else { "not yet".into() }
    }

    fn load(&self) -> Marks {
        heard_marks(&self.store.global_dir)
    }
}

/// The rows his door signed (id, epoch seconds, `seen` rather than `heard`) oldest first, and the `since_ms` line: no record,
/// or one that does not open, signs nothing and covers nothing.
pub fn heard_marks(global_dir: &std::path::Path) -> (Vec<(String, i64, bool)>, Option<i64>) {
    use std::io::{Seek, SeekFrom};
    // fail-open-allow: no record reads as `unknown`, never as heard or seen and never as not yet
    let Ok(mut file) = open_no_follow(&heard_path(global_dir), OpenOptions::new().read(true), true) else { return (Vec::new(), None) };
    let start = file.metadata().map_or(0, |m| m.len().saturating_sub(HEARD_TAIL_BYTES));
    let mut text = Vec::new();
    if file.seek(SeekFrom::Start(start)).is_err() || file.take(HEARD_TAIL_BYTES).read_to_end(&mut text).is_err() { return (Vec::new(), None); }
    // A cut first line does not parse and is dropped with any other that does not.
    let mut since = None;
    let rows = text.split(|b| *b == b'\n').filter_map(|line| {
        let v: Value = serde_json::from_slice(line).ok()?;
        // The console's `since_ms` line opens coverage and signs no row; a record's own lines carry the row they signed.
        if let Some(ms) = v.get(SINCE_KEY).and_then(Value::as_i64) { since = Some(ms / 1000); return None; }
        // `how` is optional: the record the voice page wrote before the chat page signed anything carries no `how`, and those
        // rows were played to their end, so they read heard.
        Some((v.get("row")?.as_str()?.to_owned(), v.get("at_ms")?.as_i64()? / 1000, v.get("how").and_then(Value::as_str) == Some(SEEN_HOW)))
    }).collect();
    (rows, since)
}

/// Move the owner's mark on to the first `drawn` rows of the room, the ones his page had, or to its end without one; never
/// back. -> (room, rows now read), or None when the room cannot be read.
pub fn mark_read(store: &ChatStore, room: &str, drawn: Option<usize>) -> std::io::Result<Option<(String, usize)>> {
    let src = read_checked(store, room);
    if src.fault.as_deref() == Some("unreadable") { return Ok(None); }
    let read = drawn.map_or(src.total(), |n| n.max(cursor(store, room, &src)).min(src.total()));
    let rid = src.rows[..read].last().and_then(|r| r.get("id")).and_then(Value::as_str);
    let body = serde_json::to_vec(&json!({"n": read, "rid": rid})).map_err(std::io::Error::other)?;
    replace_atomic(&mark_path(store, room), &body, ReplaceOptions { mode: 0o600 })
        .map_err(|e| match e { ReplaceError::NotPublished(err) | ReplaceError::PublishedButNotSynced(err) => err })?;
    Ok(Some((room.to_string(), read)))
}

#[cfg(test)]
mod tests {
    use super::{mark_path, mentions, read_mark, MARK_MAX_BYTES};
    use crate::store::ChatStore;

    #[test]
    fn a_mark_is_read_only_from_a_small_regular_file_never_through_a_symlink() {
        let root = std::env::temp_dir().join(format!("ownerread-mark-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("chat")).unwrap();
        let store = ChatStore::new(root.join("chat"), root.join("global"));
        let mark = mark_path(&store, "alpha");
        std::fs::write(&mark, br#"{"n":1,"rid":"a00000000001"}"#).unwrap();
        assert_eq!(read_mark(&store, "alpha").and_then(|m| m.get("n").cloned()), Some(1.into()));
        std::fs::remove_file(&mark).unwrap();
        let elsewhere = root.join("planted.json");
        std::fs::write(&elsewhere, br#"{"n":3}"#).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &mark).unwrap();
        assert!(read_mark(&store, "alpha").is_none(), "a mark was read through a symlink");
        std::fs::remove_file(&mark).unwrap();
        let mut big = br#"{"n":2}"#.to_vec();
        big.resize(MARK_MAX_BYTES as usize + 1, b' ');
        std::fs::write(&mark, &big).unwrap();
        assert!(read_mark(&store, "alpha").is_none(), "an oversized mark was read");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_word_reads_the_record_of_what_his_door_did_and_nothing_else() {
        use super::{SEEN_HOW, SINCE_KEY, Told};
        use fleetd_infra::time::epoch_ts;
        use serde_json::{json, Value};
        let root = std::env::temp_dir().join(format!("ownerread-word-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("chat")).unwrap();
        let store = ChatStore::new(root.join("chat"), root.join("global"));
        let record = store.global_dir.join("voice-calls/heard.jsonl");
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64;
        let word = |ago: i64| Told::of(&store).word("a1", &epoch_ts(now - ago));
        let put = |body: Value| std::fs::write(&record, body.to_string() + "\n").unwrap();

        std::fs::create_dir_all(record.parent().unwrap()).unwrap();
        assert_eq!(word(60), "unknown", "no record at all says nothing");

        put(json!({SINCE_KEY: (now - 300) * 1000}));
        assert_eq!(word(60), "not yet", "a row after the since line is covered");
        assert_eq!(word(600), "sent, not known whether seen", "a row older than the since line was sent");

        std::fs::write(&record, json!({SINCE_KEY: (now - 300) * 1000}).to_string() + "\n"
            + &(json!({"row": "a1", "at_ms": (now - 60) * 1000, "how": SEEN_HOW}).to_string() + "\n")).unwrap();
        assert!(word(60).starts_with("seen "), "a row his page showed him reads seen: {}", word(60));
        put(json!({"row": "a1", "at_ms": (now - 60) * 1000, "how": "heard"}));
        assert!(word(60).starts_with("heard "), "a row the voice page played reads heard: {}", word(60));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_mention_is_a_whole_at_word() {
        let names = vec!["owner-fixture".to_string()];
        assert!(mentions("@owner-fixture please look", &names));
        assert!(mentions("hi (@Owner-Fixture)", &names));
        assert!(!mentions("@owner-fixtures", &names));
        assert!(!mentions("me@owner-fixture", &names));
        assert!(!mentions("owner-fixture", &names));
    }
}
