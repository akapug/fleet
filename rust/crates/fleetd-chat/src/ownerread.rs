
use crate::needs_act::owner_message_with_names;
use crate::rows::{read_checked, Checked};
use crate::store::{slug, ChatStore};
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

/// Move the owner's mark to the room's end: (room, rows now read), or None when the room cannot be read.
pub fn mark_read(store: &ChatStore, room: &str) -> std::io::Result<Option<(String, usize)>> {
    let src = read_checked(store, room);
    if src.fault.as_deref() == Some("unreadable") { return Ok(None); }
    let total = src.total();
    let rid = src.rows.last().and_then(|r| r.get("id")).and_then(Value::as_str);
    let body = serde_json::to_vec(&json!({"n": total, "rid": rid})).map_err(std::io::Error::other)?;
    replace_atomic(&mark_path(store, room), &body, ReplaceOptions { mode: 0o600 })
        .map_err(|e| match e { ReplaceError::NotPublished(err) | ReplaceError::PublishedButNotSynced(err) => err })?;
    Ok(Some((room.to_string(), total)))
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
    fn a_mention_is_a_whole_at_word() {
        let names = vec!["owner-fixture".to_string()];
        assert!(mentions("@owner-fixture please look", &names));
        assert!(mentions("hi (@Owner-Fixture)", &names));
        assert!(!mentions("@owner-fixtures", &names));
        assert!(!mentions("me@owner-fixture", &names));
        assert!(!mentions("owner-fixture", &names));
    }
}
