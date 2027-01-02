//! Refusals: an unknown or ambiguous id, recursive `rel-...` ids, a withdrawn row (or a withdrawal sidecar that does
//! not read), an empty row text, and a sender that does not own the row's seat (the row's own `seat`, else the seat its
//! session is bound to in the directives file; no seat is never guessed). A replay on the same `(source_id, recipient)`
//! writes nothing and answers `replayed`.

use crate::ackop_cache::load_directive_acts;
use crate::render::py_repr;
use crate::store::ChatStore;
use fleetd_infra::ownerwords::SentFrom;
use fleetd_infra::fs::{open_no_follow, read_regular, LockGuard};
use fleetd_infra::time::UtcTimestamp;
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::io::{Read as _, Seek as _, SeekFrom};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub fn relay_id(source_id: &str, recipient: &str) -> String {
    let digest = fleetd_infra::crypto::sha256_hex(format!("{source_id}\u{0}{recipient}").as_bytes());
    format!("rel-{}", &digest[..12])
}

pub(crate) struct OwnerRow {
    pub(crate) id: String,
    pub(crate) at: String,
    pub(crate) seat: Option<String>,
    pub(crate) session: Option<String>,
    /// Who typed it, as the record names them: one name, or one per tagged segment; empty on a row older than the field.
    pub(crate) speakers: Vec<String>,
    /// The transcript message the prompt stands in, in its `session`.
    pub(crate) place: String,
    /// That transcript's file and the byte its line starts at, on rows the record places.
    pub(crate) line: Option<(PathBuf, u64)>,
    /// The chat room of a message he typed in his console, where `place` is the row, and the seat it was sent to.
    pub(crate) console: Option<String>,
    pub(crate) to: Option<String>,
    /// What that message was sent from, as his own page names it.
    pub(crate) device: Option<String>,
    /// The joined home where he typed it, signed in there (`ownerwords::typed_there`), and not in this console.
    pub(crate) there: Option<String>,
    /// A DM he typed in the console: only he and that seat are shown its words.
    pub(crate) private: bool,
    /// Whom the words are from when no trusted source gives them to a person: such a prompt backs nothing.
    pub(crate) not_his: Option<&'static str>,
    /// He said it by phone (`ownerwords::phoned_to`): shown as heard, never as proven nor as another's.
    pub(crate) phoned: bool,
    /// What a person typed of it; the whole of a prompt that is not his.
    pub(crate) text: String,
}

impl OwnerRow {
    /// Proven his, and every name on it is one of his.
    pub(crate) fn is_his(&self, owners: &[String]) -> bool {
        self.not_his.is_none() && self.speakers.iter().map(|s| s.to_lowercase()).all(|s| matches!(s.as_str(), "owner" | "default") || owners.contains(&s))
    }

    /// A record line as a prompt; None without an id.
    pub(crate) fn of(m: &Map<String, Value>) -> Option<Self> {
        let id = m.get("id").and_then(Value::as_str).filter(|s| !s.is_empty())?;
        let given = fleetd_infra::ownerwords::attributed(m);
        Some(OwnerRow {
            not_his: given.as_ref().err().copied(),
            id: id.to_string(),
            at: m.get("at").and_then(Value::as_str).unwrap_or("").to_string(),
            speakers: crate::askedbefore::speakers(m),
            place: m.get("place").and_then(|p| p.get("record")).and_then(Value::as_str).unwrap_or(id).to_string(),
            line: m.get("place").and_then(|p| Some((PathBuf::from(p.get("file")?.as_str()?), p.get("offset")?.as_u64()?))),
            console: m.get("place").and_then(|p| p.get("room")).and_then(Value::as_str).map(str::to_owned),
            device: match m.get("device").and_then(Value::as_str) {
                Some(d) if d == SentFrom::Hub.word() => Some("the computer fleet runs on".to_owned()),
                _ => m.get("device_name").and_then(Value::as_str).map(str::to_owned),
            },
            there: fleetd_infra::ownerwords::typed_there(m).map(str::to_owned),
            private: fleetd_infra::ownerwords::private(m),
            phoned: fleetd_infra::ownerwords::phoned_to(m).is_some(),
            to: fleetd_infra::ownerwords::sent_to(m).map(str::to_owned),
            seat: m.get("seat").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned),
            session: m.get("session").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned),
            text: given.map_or_else(|_| m.get("text").and_then(Value::as_str).unwrap_or("").to_string(), |his| his.into_owned()),
        })
    }

    /// The seat the prompt was typed at: the one a private message from his console was sent to, the row's own, else the one its
    /// session is bound to in the directives file.
    pub(crate) fn typed_at<'a>(&'a self, acts: &'a crate::ackop_cache::DirectiveActs) -> Option<&'a str> {
        self.to.as_deref().or(self.seat.as_deref()).or_else(|| self.session.as_ref().and_then(|s| acts.sessions.get(s).map(String::as_str)))
    }

    /// Whether that seat is `seat`; what he sent from his console names it in any case.
    pub(crate) fn is_typed_at(&self, seat: &str, acts: &crate::ackop_cache::DirectiveActs) -> bool {
        self.typed_at(acts).is_some_and(|at| at == seat || (self.to.is_some() && at.eq_ignore_ascii_case(seat)))
    }
}

fn read_record(record: &Path) -> Result<Vec<OwnerRow>, String> {
    let bytes = match read_regular(record) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(format!("the owner's record {} is missing", record.display()));
        }
        Err(e) => return Err(format!("the owner's record {} does not read: {e}", record.display())),
    };
    let mut rows = Vec::new();
    for line in bytes.split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
        let Ok(Value::Object(m)) = fleetd_infra::json::decode::<Value>(line) else { continue };
        rows.extend(OwnerRow::of(&m));
    }
    Ok(rows)
}

/// The ids standing withdrawn: `withdraw` adds, `restore` removes. A sidecar that exists but does not read or parse
/// fails closed (which rows stand is UNKNOWN, so no relay is recorded).
fn withdrawn_ids(record: &Path) -> Result<BTreeSet<String>, String> {
    let path = fleetd_infra::ownerwords::withdrawn_path(record);
    let bytes = match read_regular(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeSet::new()),
        Err(e) => return Err(format!("the withdrawal sidecar {} does not read: {e}", path.display())),
    };
    let mut out = BTreeSet::new();
    for line in bytes.split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
        let Ok(Value::Object(m)) = fleetd_infra::json::decode::<Value>(line) else {
            return Err(format!("the withdrawal sidecar {} is corrupt", path.display()));
        };
        let Some(id) = m.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
            return Err(format!("the withdrawal sidecar {} has a row with no id", path.display()));
        };
        match m.get("act").and_then(Value::as_str) {
            Some("withdraw") => {
                out.insert(id.to_string());
            }
            Some("restore") => {
                out.remove(id);
            }
            _ => {}
        }
    }
    Ok(out)
}

/// Words to one agent this soon after the last line about it make no line of their own.
const TOLD_WITHIN_S: f64 = 300.0;
/// A row older than this when it reaches the record (a backfill's history) is news to nobody.
const NEWS_FOR_S: f64 = 600.0;
/// How much of the record's end holds the words of one such while.
const RECENT_BYTES: u64 = 256 * 1024;

/// Whether he typed this row: no other person's word, and none that nobody typed.
fn his(m: &Map<String, Value>, r: &OwnerRow, owners: &[String]) -> bool {
    r.is_his(owners) && m.get("speaker").is_none_or(|s| s.is_string() || s.is_array() || s.is_null())
}

/// The length of what he said to an agent in this row, or None where it says nothing to one: no person's typed word, another
/// person's, a slash command alone or pasted text alone.
fn said(m: &Map<String, Value>, r: &OwnerRow, owners: &[String]) -> Option<usize> {
    if !his(m, r, owners) { return None; }
    let words = fleetd_infra::ownerwords::strip_pasted(&r.text);
    let words = words.trim();
    let command = words.starts_with('/') && !words.contains(char::is_whitespace);
    (!words.is_empty() && !command).then(|| words.chars().count())
}

fn epoch(at: &str) -> Option<f64> {
    UtcTimestamp::parse_iso_utc(at).map(|at| at.as_unix_f64())
}

/// A row just written to the record of his words, by whichever door: where he is now follows from it, and the lead of the
/// agent he wrote to hears of it. -> what of the two could not be done.
pub fn he_wrote(store: &ChatStore, row: &Map<String, Value>, now: f64) -> Result<(), String> {
    let (there, told) = (he_is_there(store, row), tell_lead(store, row, now));
    match (there, told) {
        (Ok(()), Ok(_)) => Ok(()),
        (Err(why), Ok(_)) => Err(format!("his away mark was not moved: {why}")),
        (Ok(()), Err(why)) => Err(format!("the lead was not told he wrote to an agent: {why}")),
        (Err(one), Err(two)) => Err(format!("his away mark was not moved: {one}; the lead was not told he wrote to an agent: {two}")),
    }
}

/// A word proven his ends the away mark or sets it ([`crate::owneraway::he_wrote`]), at a pane as in the console. Only his newest
/// word says where he is: one that reaches the record late, behind a newer one, moves nothing.
fn he_is_there(store: &ChatStore, row: &Map<String, Value>) -> Result<(), String> {
    let settings = store.settings();
    let owners = crate::needs_act::owner_names(&settings);
    let proven = |m: &Map<String, Value>| OwnerRow::of(m).filter(|r| his(m, r, &owners)).and_then(|r| Some((epoch(&r.at)?, r)));
    let Some((at, r)) = proven(row) else { return Ok(()) };
    for line in recent(&crate::ackop::owner_record_path(store, &settings))?.split(|b| *b == b'\n') {
        let Ok(Value::Object(m)) = fleetd_infra::json::decode::<Value>(line) else { continue };
        if proven(&m).is_some_and(|(then, _)| then > at) { return Ok(()); }
    }
    let door = r.seat.as_deref().map_or_else(|| crate::owneraway::OWNER_RAILS[0].to_owned(), |seat| format!("{}{seat}", crate::owneraway::PROMPT_DOOR_PREFIX));
    crate::owneraway::he_wrote(&store.chat_dir, &crate::ownerproof::owner_label(&settings), &door, &r.text, at)
}

fn tell_lead(store: &ChatStore, row: &Map<String, Value>, now: f64) -> Result<bool, String> {
    let settings = store.settings();
    let (global, owners) = (store.fleet_global(), crate::needs_act::owner_names(&settings));
    let Some(r) = OwnerRow::of(row) else { return Ok(false) };
    let (Some(chars), Some(at)) = (said(row, &r, &owners), epoch(&r.at)) else { return Ok(false) };
    if now - at > NEWS_FOR_S {
        return Ok(false);
    }
    let record = crate::ackop::owner_record_path(store, &settings);
    let acts = load_directive_acts(&fleetd_infra::ownerwords::acts_path(&record)).map_err(|e| e.to_string())?;
    let Some(seat) = r.typed_at(&acts) else { return Ok(false) };
    let Some(project) = fleetd_seats::carryoptin::record_of(None, global, seat).and_then(|s| s.get("project")?.as_str().map(str::to_owned)) else { return Ok(false) };
    let Some(key) = fleetd_seats::duty::project_key_from_global(global, &project)? else { return Ok(false) };
    let Some(authored) = fleetd_seats::duty::project_lead(global, &key)? else { return Ok(false) };
    let Some(lead) = fleetd_seats::standin::lead_now(global, &key, now)? else { return Ok(false) };
    if [&authored, &lead].iter().any(|l| l.eq_ignore_ascii_case(seat)) {
        return Ok(false);
    }
    // The record itself says when the lead was last told: the first words of each five minutes are the ones it was told of.
    let mut told: Option<f64> = None;
    for line in recent(&record)?.split(|b| *b == b'\n') {
        let Ok(Value::Object(m)) = fleetd_infra::json::decode::<Value>(line) else { continue };
        let Some(before) = OwnerRow::of(&m) else { continue };
        if before.id == r.id {
            break;
        }
        let Some(then) = epoch(&before.at).filter(|_| said(&m, &before, &owners).is_some() && before.is_typed_at(seat, &acts)) else { continue };
        if told.is_none_or(|told| then - told >= TOLD_WITHIN_S) {
            told = Some(then);
        }
    }
    if told.is_some_and(|told| at - told < TOLD_WITHIN_S) {
        return Ok(false);
    }
    let zone = fleetd_infra::stepins::owner_zone(settings.foreign("clock.zone").as_ref().and_then(Value::as_str)).1;
    let (clock, abbr, id) = (zone.clock_12h(at as i64), zone.abbr_at(at as i64), r.id.chars().take(8).collect::<String>());
    let line = format!("[FYI] [OWNER] he wrote to {seat} at {clock} {abbr}, {chars} characters, record {id}");
    let room = store.resolve_dm_target(&crate::store::dm_room(&lead)).map_err(|e| e.to_string())?;
    let seed = crate::agreement::load_machine_seed(store).map_err(|e| format!("the machine key does not read: {e}"))?;
    let key = format!("owner-word/{}", r.id);
    crate::post::machine_row(store, &room, "bones", &crate::store::address_dm_text(&lead, &line), seed.as_ref(), Some(&key)).map_err(|e| e.to_string())?;
    Ok(true)
}

/// The last [`RECENT_BYTES`] of the record. A first line cut in two does not decode and is passed over.
fn recent(record: &Path) -> Result<Vec<u8>, String> {
    let read = || -> std::io::Result<Vec<u8>> {
        let mut file = open_no_follow(record, OpenOptions::new().read(true), true)?;
        let from = file.metadata()?.len().saturating_sub(RECENT_BYTES);
        file.seek(SeekFrom::Start(from))?;
        let mut bytes = Vec::new();
        file.take(RECENT_BYTES).read_to_end(&mut bytes)?;
        Ok(bytes)
    };
    read().map_err(|e| format!("the owner's record {} does not read: {e}", record.display()))
}

fn lock_path_for(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(".lock");
    PathBuf::from(os)
}

/// Resolve `word` (a whole owner record id, or a prefix naming exactly one row) to an authenticated, non-withdrawn
/// owner record row `(full_id, text)`; with `sender`, refuses a row whose seat is not the sender's.
pub fn resolve_owner_source(record: &Path, word: &str, sender: Option<&str>) -> Result<(String, String), String> {
    let raw = word.trim();
    if raw.is_empty() {
        return Err("relay requires an owner record id".to_string());
    }
    if raw.starts_with("rel-") {
        return Err("recursive relay of a relayed reminder is forbidden".to_string());
    }
    let rows = read_record(record)?;
    let hits: BTreeSet<String> = rows.iter().filter(|r| r.id.starts_with(raw)).map(|r| r.id.clone()).collect();
    let ident = match hits.len() {
        1 => hits.into_iter().next().unwrap_or_default(),
        n => return Err(format!("{n} rows of the record have an id starting {raw}; name one row")),
    };
    if withdrawn_ids(record)?.contains(&ident) {
        return Err(format!("owner record {ident} is withdrawn"));
    }
    let row = rows.iter().find(|r| r.id == ident).ok_or_else(|| format!("owner record {ident} is missing or empty"))?;
    if row.text.trim().is_empty() {
        return Err(format!("owner record {ident} is missing or empty"));
    }
    if let Some(from) = row.not_his {
        return Err(format!("owner record {ident} is not proven to be the owner's: {from}"));
    }
    if let Some(sender) = sender {
        let acts_path = fleetd_infra::ownerwords::acts_path(record);
        let acts = load_directive_acts(&acts_path).map_err(|e| format!("the directives file {} does not read: {e}", acts_path.display()))?;
        let owner_seat = row.typed_at(&acts);
        if !row.is_typed_at(sender, &acts) {
            return Err(format!(
                "sender {} is not authorized to relay owner record {ident} (owned by {})",
                py_repr(&json!(sender)),
                owner_seat.map_or("None".to_string(), |s| py_repr(&json!(s)))
            ));
        }
    }
    Ok((ident, row.text.clone()))
}

fn append_line(path: &Path, row: &Value) -> Result<(), String> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).map_err(|e| format!("create directives dir {}: {e}", parent.display()))?;
    }
    let mut bytes = serde_json::to_vec(row).map_err(|e| format!("encode relay row: {e}"))?;
    bytes.push(b'\n');
    let mut opts = OpenOptions::new();
    opts.create(true).append(true).mode(0o600);
    let mut file = open_no_follow(path, &mut opts, false).map_err(|e| format!("open directives {}: {e}", path.display()))?;
    use std::io::Write as _;
    file.write_all(&bytes).map_err(|e| format!("append directives {}: {e}", path.display()))
}

pub fn relay(record: &Path, source_id: &str, recipient: &str, by: &str, relay_row_id: &str) -> Result<Value, String> {
    let recip = recipient.trim();
    let sender = by.trim();
    let row_ref = relay_row_id.trim();
    if recip.is_empty() || sender.is_empty() || row_ref.is_empty() {
        return Err("relay requires recipient, authenticated sender, and relay_row_id".to_string());
    }
    let (ident, _text) = resolve_owner_source(record, source_id, Some(sender))?;
    let acts_path = fleetd_infra::ownerwords::acts_path(record);
    let rid = relay_id(&ident, recip);
    let held = load_directive_acts(&acts_path).map_err(|e| format!("the directives file {} does not read: {e}", acts_path.display()))?;
    if held.relays.contains_key(&rid) {
        return Ok(json!({"status": "replayed", "id": rid}));
    }
    let lock = lock_path_for(&acts_path);
    let _guard = LockGuard::exclusive_until(&lock, Instant::now() + Duration::from_secs(2), Duration::from_millis(5))
        .map_err(|e| format!("lock directives {}: {e}", lock.display()))?;
    // Re-read under the lock: a concurrent writer may have recorded this relay.
    let held = load_directive_acts(&acts_path).map_err(|e| format!("the directives file {} does not read: {e}", acts_path.display()))?;
    if held.relays.contains_key(&rid) {
        return Ok(json!({"status": "replayed", "id": rid}));
    }
    let at = UtcTimestamp::now()
        .map(|ts| ts.format_utc_seconds())
        .unwrap_or_else(|| "1970-01-01T00:00:00Z".to_string());
    let mut doc = Map::new();
    doc.insert("act".into(), json!("relay"));
    doc.insert("id".into(), json!(rid));
    doc.insert("source_id".into(), json!(ident));
    doc.insert("recipient".into(), json!(recip));
    doc.insert("by".into(), json!(sender));
    doc.insert("relay_row_id".into(), json!(row_ref));
    doc.insert("at".into(), json!(at));
    append_line(&acts_path, &Value::Object(doc))?;
    Ok(json!({"status": "recorded", "id": rid}))
}

pub fn relay_from_committed_row(record: &Path, row: &Map<String, Value>) -> Vec<Result<Value, String>> {
    let Some(source_id) = row.get("relay_owner").and_then(Value::as_str).filter(|s| !s.trim().is_empty()) else {
        return Vec::new();
    };
    let sender = row.get("from").and_then(Value::as_str).unwrap_or("").trim();
    let row_ref = row.get("id").and_then(Value::as_str).unwrap_or("").trim();
    if sender.is_empty() || row_ref.is_empty() {
        return Vec::new();
    }
    let mut recipients: Vec<String> = Vec::new();
    let mut add = |name: &str| {
        let name = name.trim();
        if !name.is_empty() && !recipients.iter().any(|r| r == name) {
            recipients.push(name.to_string());
        }
    };
    if let Some(dm) = row.get("dm").and_then(Value::as_str).filter(|s| crate::render::truthy(Some(&json!(s)))) {
        add(dm);
    } else if let Some(caps) = row.get("addressees").and_then(Value::as_array) {
        for cap in caps {
            if let Some(name) = cap.get("canonical").and_then(Value::as_str) {
                add(name);
            }
        }
    }
    recipients.into_iter().map(|recip| relay(record, source_id, &recip, sender, row_ref)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "g5-ownerrelay-{tag}-{}-{}",
            std::process::id(),
            fleetd_infra::crypto::hex_encode(&fleetd_infra::crypto::random_bytes::<4>().unwrap())
        ));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(d.join(".state")).unwrap();
        d
    }

    fn seed_record(d: &Path) -> PathBuf {
        let record = d.join(".state").join("owner-words.jsonl");
        let lines = [
            json!({"id": "aaaa1111-0000-4000-8000-000000000001", "seat": "seat-a", "session": "s-1", "text": "keep the heron ledger whole"}),
            json!({"id": "aaaa2222-0000-4000-8000-000000000002", "seat": "seat-b", "session": "s-2", "text": "ship on friday"}),
            json!({"id": "bbbb3333-0000-4000-8000-000000000003", "session": "s-bound", "text": "never restart a seat by hand"}),
            json!({"id": "cccc4444-0000-4000-8000-000000000004", "seat": "seat-a", "text": "   "}),
        ];
        let body: String = lines.iter().map(|l| l.to_string() + "\n").collect();
        fs::write(&record, body).unwrap();
        record
    }

    fn act_lines(record: &Path) -> Vec<Value> {
        let acts = fleetd_infra::ownerwords::acts_path(record);
        match fs::read_to_string(&acts) {
            Ok(s) => s.lines().filter(|l| !l.is_empty()).map(|l| serde_json::from_str::<Value>(l).unwrap()).collect(),
            Err(_) => Vec::new(),
        }
    }

    #[test]
    fn a_relay_of_an_owner_record_row_writes_one_act_line_and_a_replay_writes_none() {
        let d = dir("relay");
        let record = seed_record(&d);
        let first = relay(&record, "aaaa1111", "seat-c", "seat-a", "0123456789ab").expect("relay recorded");
        assert_eq!(first["status"], json!("recorded"));
        let rid = relay_id("aaaa1111-0000-4000-8000-000000000001", "seat-c");
        assert_eq!(first["id"], json!(rid));
        let lines = act_lines(&record);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert_eq!(lines[0]["act"], json!("relay"));
        assert_eq!(lines[0]["id"], json!(rid));
        assert_eq!(lines[0]["source_id"], json!("aaaa1111-0000-4000-8000-000000000001"));
        assert_eq!(lines[0]["recipient"], json!("seat-c"));
        assert_eq!(lines[0]["by"], json!("seat-a"));
        assert_eq!(lines[0]["relay_row_id"], json!("0123456789ab"));
        let again = relay(&record, "aaaa1111", "seat-c", "seat-a", "0123456789ab").expect("replay answers");
        assert_eq!(again["status"], json!("replayed"));
        assert_eq!(act_lines(&record).len(), 1, "a replay writes no second row");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_relay_refuses_unknown_ambiguous_recursive_withdrawn_unowned_and_empty_rows() {
        let d = dir("refuse");
        let record = seed_record(&d);
        let err = |word: &str, sender: &str| relay(&record, word, "seat-c", sender, "0123456789ab").unwrap_err();
        assert!(err("dddd9999", "seat-a").contains("0 rows of the record have an id starting"), "{}", err("dddd9999", "seat-a"));
        assert!(err("aaaa", "seat-a").contains("2 rows of the record have an id starting"), "{}", err("aaaa", "seat-a"));
        assert!(err("rel-abc123", "seat-a").contains("recursive relay"), "{}", err("rel-abc123", "seat-a"));
        assert!(err("aaaa2222", "seat-a").contains("not authorized to relay owner record"), "{}", err("aaaa2222", "seat-a"));
        assert!(err("cccc4444", "seat-a").contains("missing or empty"), "{}", err("cccc4444", "seat-a"));
        assert!(act_lines(&record).is_empty(), "a refused relay writes nothing");

        // Withdrawn: the sidecar stands until restored.
        let withdrawn = fleetd_infra::ownerwords::withdrawn_path(&record);
        fs::write(&withdrawn, format!("{}\n", json!({"id": "aaaa1111-0000-4000-8000-000000000001", "act": "withdraw", "by": "owner", "at": "2026-12-17T00:00:00Z"}))).unwrap();
        assert!(err("aaaa1111", "seat-a").contains("is withdrawn"), "{}", err("aaaa1111", "seat-a"));
        fs::write(&withdrawn, format!("{}\n{}\n", json!({"id": "aaaa1111-0000-4000-8000-000000000001", "act": "withdraw"}), json!({"id": "aaaa1111-0000-4000-8000-000000000001", "act": "restore"}))).unwrap();
        assert_eq!(relay(&record, "aaaa1111", "seat-c", "seat-a", "0123456789ab").unwrap()["status"], json!("recorded"));
        // A corrupt sidecar fails closed.
        fs::write(&withdrawn, "{not json\n").unwrap();
        assert!(err("aaaa2222", "seat-b").contains("withdrawal sidecar"), "{}", err("aaaa2222", "seat-b"));
        assert_eq!(act_lines(&record).len(), 1, "no relay lands under a corrupt sidecar");
        fs::remove_file(&withdrawn).unwrap();

        // A row with no seat of its own is owned by the seat its session is bound to in the directives file.
        let acts = fleetd_infra::ownerwords::acts_path(&record);
        let mut f = OpenOptions::new().append(true).open(&acts).unwrap();
        use std::io::Write as _;
        writeln!(f, "{}", json!({"act": "bind", "at": "2026-12-17T00:00:00Z", "seat": "seat-b", "session": "s-bound"})).unwrap();
        drop(f);
        assert_eq!(relay(&record, "bbbb3333", "seat-c", "seat-b", "0123456789ab").unwrap()["status"], json!("recorded"));
        assert!(err("bbbb3333", "seat-a").contains("not authorized"), "{}", err("bbbb3333", "seat-a"));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn relay_from_committed_row_relays_to_dm_or_each_addressee_once() {
        let d = dir("row");
        let record = seed_record(&d);
        let dm_row = serde_json::json!({"id": "0123456789ab", "from": "seat-a", "dm": "seat-c", "relay_owner": "aaaa1111"}).as_object().unwrap().clone();
        let dm = relay_from_committed_row(&record, &dm_row);
        assert_eq!(dm.len(), 1, "{dm:?}");
        assert_eq!(dm[0].as_ref().unwrap()["status"], json!("recorded"));
        let again = relay_from_committed_row(&record, &dm_row);
        assert_eq!(again[0].as_ref().unwrap()["status"], json!("replayed"));
        let room_row = serde_json::json!({"id": "0123456789ac", "from": "seat-a",
            "addressees": [{"canonical": "seat-c"}, {"canonical": "seat-d"}, {"canonical": "seat-c"}],
            "relay_owner": "aaaa1111"}).as_object().unwrap().clone();
        let room = relay_from_committed_row(&record, &room_row);
        assert_eq!(room.len(), 2, "each addressee once: {room:?}");
        assert!(room.iter().all(|r| r.is_ok()), "{room:?}");
        assert_eq!(room[0].as_ref().unwrap()["status"], json!("replayed"), "seat-c was relayed by the dm row: {room:?}");
        assert_eq!(room[1].as_ref().unwrap()["status"], json!("recorded"), "{room:?}");
        assert_eq!(act_lines(&record).len(), 2, "seat-c replayed, seat-d recorded");
        let _ = fs::remove_dir_all(&d);
    }
}
