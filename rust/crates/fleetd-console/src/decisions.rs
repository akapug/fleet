//! Decisions queue, owner posture, `/on-you` page, and live `ConsoleDoorBackend`.

use crate::backing::{PageData, SourceReport};
use crate::door::{BackendOutcome, OwnerDoorBackend};
use crate::home_work::TaskRows;
use crate::http::{DomainWrite, WriteError, WriteOutcome};
use crate::registry::DECIDE_ROUTES;
use crate::render::esc;
use crate::settings::ConsoleSettings;
use fleetd_chat::owneraway;
use fleetd_chat::owner_cards::{pyrepr, sk, By, Cards, Refused, Row, StoreChat, DECISIONS_LEDGER};
use fleetd_chat::settings::Settings as ChatSettings;
use fleetd_infra::crypto::{hex_encode, sha256};
use fleetd_infra::fs::{open_no_follow, replace_atomic, ReplaceError, ReplaceOptions};
use fleetd_infra::ledger::Bounds;
use fleetd_infra::time::{days_from_civil, UtcTimestamp, Zone};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

const ASKS_LEDGER: &str = "owner-asks.jsonl";
const NOTICE_FILE: &str = "owner-notice";
const DEFAULT_NOTICE_MAX: usize = 240;
const OWNER: &str = "owner";
const WEB: By<'static> = By::Owner("web");

const OWNER_WORDS_CACHE_MAX_FILES: usize = 8;
const OWNER_WORDS_CACHE_MAX_BYTES: usize = 16 << 20;

#[derive(Clone, Copy, Eq, PartialEq)]
struct FileMetaStamp {
    dev: u64,
    ino: u64,
    len: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
}

fn meta_stamp_of(meta: &fs::Metadata) -> FileMetaStamp {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        FileMetaStamp {
            dev: meta.dev(),
            ino: meta.ino(),
            len: meta.len(),
            mtime: (meta.mtime(), meta.mtime_nsec()),
            ctime: (meta.ctime(), meta.ctime_nsec()),
        }
    }
    #[cfg(not(unix))]
    {
        FileMetaStamp {
            dev: 0,
            ino: 0,
            len: meta.len(),
            mtime: (0, 0),
            ctime: (0, 0),
        }
    }
}

struct AsksCacheEntry {
    path: PathBuf,
    stamp: FileMetaStamp,
    max_bytes: usize,
    latest: Arc<BTreeMap<String, Value>>,
}

/// File-backed Decisions + Posture service.
#[derive(Clone)]
pub struct DecisionStore {
    global_dir: PathBuf,
    chat_dir: PathBuf,
    state_root: PathBuf,
    owner_name: String,
    /// The owner's decision cards (fleetd-chat owner_cards), folded on read under one lock across this door's threads.
    cards: Arc<Mutex<Cards>>,
    /// Stat-keyed cache for `owner-asks.jsonl`, avoiding repeated full-file reads and JSON parses across Home / `/on-you`.
    asks_cache: Arc<Mutex<Option<AsksCacheEntry>>>,
    notice_max: usize,
    max_bytes: usize,
    rest_door: Option<Door<fleetd_seats::atrest::Press>>,
    seat_verb: Option<Door<crate::live::OwnerVerb>>,
    ops: crate::live::Bound,
    /// Duty 8's open task rows, bound by the front (`with_tasks`): the records `/on-you`'s owner-asks section reads for
    /// state, owner, by-when and the link of each ask, never a list typed by hand. The closure is not `Debug`, so the
    /// store's `Debug` (below) names it as bound or unbound rather than printing it.
    tasks: Option<TaskRows>,
}

/// `DecisionStore`'s `Debug`: every field but `tasks`, which is a closure and not `Debug`. The store stays `Debug` for
/// the front's diagnostics without printing the task reader itself.
impl std::fmt::Debug for DecisionStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DecisionStore")
            .field("global_dir", &self.global_dir)
            .field("chat_dir", &self.chat_dir)
            .field("state_root", &self.state_root)
            .field("owner_name", &self.owner_name)
            .field("cards", &self.cards)
            .field("notice_max", &self.notice_max)
            .field("max_bytes", &self.max_bytes)
            .field("rest_door", &self.rest_door)
            .field("seat_verb", &self.seat_verb)
            .field("ops", &self.ops)
            .field("tasks", &self.tasks.as_ref().map(|_| "bound"))
            .finish()
    }
}

#[derive(Clone)]
struct Door<T>(T);

impl<T> std::fmt::Debug for Door<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Door")
    }
}

impl DecisionStore {
    pub fn new(global_dir: PathBuf, chat_dir: PathBuf, state_root: PathBuf) -> Self {
        let chat_settings = ChatSettings::new(&global_dir);
        let owner_names = fleetd_chat::needs_act::owner_names(&chat_settings);
        let owner_name = chat_settings.words("chat.owner_names").iter()
            .map(|s| s.trim()).find(|s| !s.is_empty()).map(str::to_owned)
            .or_else(|| ["LOGNAME", "USER", "LNAME", "USERNAME"].iter().find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty())))
            .unwrap_or_else(|| OWNER.to_owned());
        let mut cards = Cards::new(global_dir.join(DECISIONS_LEDGER), Bounds::default());
        cards.set_owner_names(owner_names);
        Self {
            cards: Arc::new(Mutex::new(cards)),
            asks_cache: Arc::new(Mutex::new(None)),
            global_dir, chat_dir, state_root, owner_name,
            notice_max: DEFAULT_NOTICE_MAX, max_bytes: ConsoleSettings::default().decisions_read_bytes,
            rest_door: None, seat_verb: None, ops: crate::live::Bound::default(), tasks: None,
        }
    }

    /// The read bound of the decision and ask ledgers: `console.decisions_read_bytes` from the settings the front loaded.
    pub fn with_max_bytes(self, max_bytes: usize) -> Self { Self { max_bytes, ..self } }

    /// Bind the seat domain's rest door, so a Rest press quiets a mid-turn seat as `fleet seat rest` does.
    pub fn with_rest_door(mut self, press: fleetd_seats::atrest::Press) -> Self { self.rest_door = Some(Door(press)); self }

    /// Bind the owner's seat verbs, so a press runs the verb his terminal runs.
    pub fn with_seat_verb(mut self, verb: crate::live::OwnerVerb) -> Self { self.seat_verb = Some(Door(verb)); self }

    pub(crate) fn seat_verb(&self) -> Option<&crate::live::OwnerVerb> { self.seat_verb.as_ref().map(|door| &door.0) }

    pub(crate) fn rest_door(&self) -> Option<&fleetd_seats::atrest::Press> { self.rest_door.as_ref().map(|door| &door.0) }

    /// Bind the front's in-process read ops so owner forms read duty 8's live task ledger.
    pub fn with_ops(mut self, ops: crate::live::LocalOp) -> Self { self.ops = crate::live::Bound(Some(ops)); self }

    pub(crate) fn ops(&self) -> Option<&crate::live::LocalOp> { self.ops.0.as_ref() }

    /// Bind duty 8's open task rows so `/on-you`'s owner-asks section reads state, owner, by-when and the link of each
    /// ask from the records (the same reader the Work page uses), never from a list typed by hand.
    pub fn with_tasks(mut self, tasks: TaskRows) -> Self { self.tasks = Some(tasks); self }

    pub(crate) fn global_dir(&self) -> &Path { &self.global_dir }
    pub(crate) fn chat_dir(&self) -> &Path { &self.chat_dir }
    pub(crate) fn state_root(&self) -> &Path { &self.state_root }
    pub(crate) fn max_bytes(&self) -> usize { self.max_bytes }
    pub fn owner_name(&self) -> &str { &self.owner_name }
    fn cards_path(&self) -> PathBuf { self.global_dir.join(DECISIONS_LEDGER) }
    fn asks_path(&self) -> PathBuf { self.global_dir.join(ASKS_LEDGER) }

    /// The last row per id of the asks ledger, streamed line-by-line within `console.decisions_read_bytes`,
    /// stat-keyed cached by `(dev, ino, len, mtime, ctime, max_bytes)` so unchanged draws read 0 bytes.
    fn read_jsonl_latest(&self, path: &Path) -> Result<Arc<BTreeMap<String, Value>>, String> {
        use std::io::BufRead;
        let (p, ledger_max, line_max) = (path.display(), self.max_bytes, self.max_bytes.min(256 * 1024));
        let clear_cache = || {
            *self.asks_cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        };
        let pre_stamp = match fs::symlink_metadata(path) {
            Ok(meta) if meta.file_type().is_file() => {
                let stamp = meta_stamp_of(&meta);
                let guard = self.asks_cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(entry) = guard.as_ref() {
                    if entry.path == path && entry.stamp == stamp && entry.max_bytes == ledger_max {
                        return Ok(Arc::clone(&entry.latest));
                    }
                }
                Some(stamp)
            }
            Ok(_) => {
                clear_cache();
                None
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                clear_cache();
                return Ok(Arc::new(BTreeMap::new()));
            }
            Err(_) => {
                clear_cache();
                None
            }
        };
        let file = match open_no_follow(path, OpenOptions::new().read(true), true) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                clear_cache();
                return Ok(Arc::new(BTreeMap::new()));
            }
            Err(e) => {
                clear_cache();
                return Err(format!("cannot open {p}: {e}"));
            }
        };
        if !file.metadata().map_err(|e| { clear_cache(); format!("cannot stat {p}: {e}") })?.is_file() {
            clear_cache();
            return Err(format!("{p} is not a regular file"));
        }
        let (mut rdr, mut latest, mut line, mut total, mut idx) =
            (io::BufReader::new(file.take(ledger_max as u64 + 1)), BTreeMap::new(), Vec::new(), 0usize, 0usize);
        loop {
            line.clear();
            let n = (&mut rdr).take(line_max as u64 + 1).read_until(b'\n', &mut line)
                .map_err(|e| { clear_cache(); format!("cannot read {p}: {e}") })?;
            if n == 0 { break; }
            total = total.saturating_add(n);
            if total > ledger_max {
                clear_cache();
                return Err(format!("{p} exceeds {ledger_max} byte limit"));
            }
            idx += 1;
            if line.len() > line_max {
                clear_cache();
                return Err(format!("{p} line {idx} exceeds {line_max} byte limit"));
            }
            if line.iter().all(|b| b.is_ascii_whitespace()) { continue; }
            let row: Value = serde_json::from_slice(&line).map_err(|e| {
                clear_cache();
                format!("{p} line {idx} invalid JSON: {e}")
            })?;
            let Some(obj) = row.as_object() else { continue };
            if let Some(id) = obj.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                latest.insert(id.to_owned(), row);
            }
        }
        let post_stamp = rdr.into_inner().into_inner().metadata().ok().map(|m| meta_stamp_of(&m));
        let latest = Arc::new(latest);
        if let (Some(pre), Some(post)) = (pre_stamp, post_stamp) {
            if pre == post {
                *self.asks_cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(AsksCacheEntry {
                    path: path.to_path_buf(),
                    stamp: post,
                    max_bytes: ledger_max,
                    latest: Arc::clone(&latest),
                });
            }
        }
        Ok(latest)
    }

    /// The chat a card's DM goes through: this door's chat store.
    fn chat(&self) -> StoreChat {
        StoreChat::new(&self.chat_dir, &self.state_root).with_settings_root(&self.global_dir)
    }

    /// The cards for one press or one read. A press that panicked mid-arm poisons the lock; the ledger, not this fold,
    /// is the record, and the fold catches up to it on its next read, so the door reads on.
    fn cards(&self) -> std::sync::MutexGuard<'_, Cards> {
        let mut cards = self.cards.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        cards.book.set_web_read_bytes(self.max_bytes);
        cards
    }

    pub fn web_queue(&self) -> Value {
        self.cards().web_queue(&self.chat())
    }

    pub fn handle_post(&self, path: &str, payload: &Map<String, Value>) -> Option<(u16, Value)> {
        match path {
            "/api/decisions/verdict" => Some(self.verdict_route(payload, WEB)),
            "/api/decisions/deliver" => Some(self.deliver_route(payload)),
            "/api/decisions/comment" => Some(self.comment_route(payload)),
            "/api/decisions/file" => Some(self.file_route(payload)),
            "/api/decisions/revise" => Some(self.revise_request_route(payload)),
            "/api/decisions/withdraw" => Some(self.withdraw_route(payload)),
            "/api/decisions/dismiss" => Some(self.dismiss_route(payload)),
            "/api/owner/posture" => Some(self.post_posture(payload)),
            _ => crate::owner_writes::handle_post(self, path, payload)
                .or_else(|| crate::owner_writes_b2::handle_post(self, path, payload)),
        }
    }

    pub(crate) fn verdict_route(&self, payload: &Row, by: By<'_>) -> (u16, Value) {
        let (rid, choice) = (field(payload, "id"), field(payload, "choice"));
        if rid.is_empty() || choice.is_empty() { return err_json(400, "id and choice are required"); }
        let rev = match parse_rev(payload.get("rev")) { Ok(r) => r, Err(why) => return err_json(400, why) };
        let chat = self.chat();
        let mut cards = self.cards();
        let row = match cards.decide(&rid, &choice, &sk(payload, "comment"), by, rev) {
            Err(Refused::No(why)) if why == fleetd_chat::owner_cards::WINDOW_REFUSAL => return err_json(403, why),
            Ok(row) => row,
            Err(Refused::Stale(why, now)) => return (409, json!({"error": why, "code": "stale_rev", "rev": now})),
            Err(Refused::Withdrawn(why)) => return err_code(409, why, "withdrawn"),
            Err(why) => return card_refusal(why),
        };
        let delivered = cards.deliver(&chat, &rid);
        let verdict = row.get("verdict").cloned().unwrap_or(Value::Null);
        let status = delivered.as_ref().map_or_else(|_| row.get("status"), |(d, _)| d.get("status"));
        let mut out = json!({"ok": true, "id": rid, "choice": verdict["choice"], "label": verdict["label"], "status": status,
            "delivered": delivered.is_ok()});
        if let Err(why) = delivered { out["delivery_error"] = json!(why.text()); }
        (200, out)
    }

    fn deliver_route(&self, payload: &Row) -> (u16, Value) {
        let rid = match req_id(payload) { Ok(id) => id, Err(resp) => return resp };
        match self.cards().deliver(&self.chat(), &rid) {
            Err(why) => card_refusal(why),
            Ok((row, _)) => (200, json!({"ok": true, "id": rid, "status": row.get("status"), "delivered_ref": sk(&row, "delivered_ref")})),
        }
    }

    fn comment_route(&self, payload: &Row) -> (u16, Value) {
        let (rid, text) = (field(payload, "id"), field(payload, "text"));
        if rid.is_empty() || text.is_empty() { return err_json(400, "id and text are required"); }
        match self.cards().comment(&self.chat(), &rid, &text, WEB) {
            Err(Refused::Withdrawn(why)) => err_code(409, why, "withdrawn"),
            Err(why) => card_refusal(why),
            Ok((row, problem)) => status_ok(&rid, &row, problem),
        }
    }

    fn file_route(&self, payload: &Row) -> (u16, Value) {
        match self.cards().file_request(&self.chat(), &sk(payload, "title"), &sk(payload, "context"), None, &sk(payload, "to"), WEB, Vec::new()) {
            Err(why) => err_json(400, why),
            Ok((row, problem)) => answered(json!({"ok": true, "id": row.get("id"), "title": row.get("title"), "to": sk(&row, "to"), "status": row.get("status")}), problem),
        }
    }

    fn revise_request_route(&self, payload: &Row) -> (u16, Value) {
        let rid = match req_id(payload) { Ok(id) => id, Err(resp) => return resp };
        let rev = match parse_rev(payload.get("rev")) { Ok(r) => r, Err(why) => return err_json(400, why) };
        let mut cards = self.cards();
        if let Err(why) = cards.book.read() { return err_json(503, format!("decision ledger unavailable: {why}")); }
        let Some(existing) = cards.book.rows.get(&rid) else {
            return err_json(400, format!("no such decision card: {rid} (fleet decide list)"));
        };
        let options = existing.get("options").and_then(Value::as_array).cloned().unwrap_or_default();
        match cards.revise(&self.chat(), &rid, &sk(payload, "context"), options, &sk(payload, "title"), rev, WEB, None) {
            Err(Refused::Same(line)) => same_ok(&rid, line),
            Err(why) => card_refusal(why),
            Ok((row, problem)) => answered(json!({"ok": true, "id": rid, "rev": row.get("rev"), "status": row.get("status")}), problem),
        }
    }

    fn withdraw_route(&self, payload: &Row) -> (u16, Value) {
        let rid = match req_id(payload) { Ok(id) => id, Err(resp) => return resp };
        match self.cards().withdraw(&self.chat(), &rid, &sk(payload, "because"), WEB) {
            Err(Refused::Same(line)) => same_ok(&rid, line),
            Err(why) => card_refusal(why),
            Ok((row, problem)) => status_ok(&rid, &row, problem),
        }
    }

    fn dismiss_route(&self, payload: &Row) -> (u16, Value) {
        let rid = match req_id(payload) { Ok(id) => id, Err(resp) => return resp };
        match self.cards().dismiss(&self.chat(), &rid, &sk(payload, "because"), WEB) {
            Err(Refused::Same(line)) => same_ok(&rid, line),
            Err(Refused::Withdrawn(why)) => err_code(409, why, "withdrawn"),
            Err(Refused::Dismissed(why)) => err_code(409, why, "dismissed"),
            Err(why) => card_refusal(why),
            Ok((row, problem)) => status_ok(&rid, &row, problem),
        }
    }

    pub fn read_posture(&self) -> Value {
        json!({ "away": self.read_away(), "notice": self.read_notice(), "notice_max": self.notice_max })
    }

    fn read_away(&self) -> Value {
        match owneraway::read(&self.chat_dir) {
            owneraway::Flag::Present => json!({"state": "present", "fp": fp_hash("present")}),
            owneraway::Flag::Unknown(why) => json!({"state": "unknown", "fp": fp_hash(&why), "why": why}),
            owneraway::Flag::Away { by, via, since } => {
                let (by, via) = (by.unwrap_or_default(), via.unwrap_or_default());
                json!({
                    "state": "away", "owner_door": owneraway::is_owner_rail(&via, &self.prompt_door_prefix()),
                    "fp": fp_hash(&format!("away|{by}|{via}")), "t": since.map(|t| t as i64), "by": by, "via": via,
                })
            }
        }
    }

    fn prompt_door_prefix(&self) -> String {
        ChatSettings::new(&self.global_dir)
            .foreign("away.prompt_door_prefix")
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_else(|| owneraway::PROMPT_DOOR_PREFIX.to_owned())
    }

    fn read_notice(&self) -> Value {
        let unknown = |why: String| json!({"state": "unknown", "why": why});
        let path = self.chat_dir.join(NOTICE_FILE);
        let bytes = match crate::owner_reads::read_regular(&path, 8192) {
            Ok(Some(b)) => b,
            Ok(None) => return json!({"state": "none"}),
            Err(why) => return unknown(why),
        };
        let Ok(rec) = serde_json::from_slice::<Value>(&bytes) else {
            return unknown(format!("the notice at {} is unreadable", path.display()));
        };
        let Some(text) = rec.get("text").and_then(Value::as_str).filter(|t| !t.trim().is_empty()) else {
            return unknown("the notice file does not hold a valid notice".into());
        };
        if text.chars().count() > self.notice_max { return unknown("the notice exceeds away.notice_max".into()); }
        let (door, by, ts) = (str_field(&rec, "door"), str_field(&rec, "by"), str_field(&rec, "ts"));
        if !owneraway::is_owner_rail(door, &self.prompt_door_prefix()) {
            return json!({"state": "ignored", "why": format!("door {door:?} is not one of the owner's doors")});
        }
        json!({"state": "set", "text": text, "by": by, "door": door, "ts": ts, "id": fp_hash(&format!("{text}|{by}|{door}|{ts}"))})
    }

    pub fn post_posture(&self, payload: &Map<String, Value>) -> (u16, Value) {
        let res: Result<&'static str, String> = match trim_str(payload.get("action")) {
            "away" => self.declare_away(),
            "back" => self.lift_away(),
            "notice" => self.write_notice(trim_str(payload.get("text"))),
            "clear" => self.clear_notice(),
            _ => return self.posture_err("action must be \"away\", \"back\", \"notice\" or \"clear\""),
        };
        match res {
            Ok(said) => (200, json!({"ok": true, "said": said, "posture": self.read_posture()})),
            Err(why) => self.posture_err(not_saved(&why)),
        }
    }

    fn posture_err(&self, error: impl Into<String>) -> (u16, Value) {
        (400, json!({"error": error.into(), "code": "refused", "posture": self.read_posture()}))
    }

    fn declare_away(&self) -> Result<&'static str, String> {
        match owneraway::declare(&self.chat_dir, &self.owner_name, "web")? {
            owneraway::Declared::Published => Ok("You are marked away. Agents learn it at their next turn; nobody was woken."),
            owneraway::Declared::Standing(_) => Ok("You were already marked away."),
        }
    }

    fn lift_away(&self) -> Result<&'static str, String> {
        Ok(if owneraway::lift(&self.chat_dir)? {
            "Welcome back. Agents learn it at their next turn."
        } else {
            "You were not marked away."
        })
    }

    fn write_notice(&self, raw: &str) -> Result<&'static str, String> {
        let text = collapse_ws(raw);
        if text.is_empty() {
            return Err("a notice needs some words".into());
        }
        let len = text.chars().count();
        if len > self.notice_max {
            return Err(format!("a notice is at most {} characters and this one is {len}", self.notice_max));
        }
        let path = owneraway::private_parent(&self.chat_dir)?.join(NOTICE_FILE);
        let rec = json!({"v": 1, "text": text, "by": self.owner_name, "door": "web", "ts": now_ts()});
        let mut bytes = serde_json::to_vec(&rec).map_err(|e| format!("encode notice: {e}"))?;
        bytes.push(b'\n');
        replace_atomic(&path, &bytes, ReplaceOptions { mode: 0o600 }).map_err(|e| match e {
            ReplaceError::NotPublished(io) | ReplaceError::PublishedButNotSynced(io) => {
                format!("could not write notice: {io}")
            }
        })?;
        Ok("Notice saved. Agents see it once, at their next turn; nobody was woken.")
    }

    fn clear_notice(&self) -> Result<&'static str, String> {
        let path = self.chat_dir.join(NOTICE_FILE);
        match fs::remove_file(&path) {
            Ok(()) => Ok("Notice cleared. Agents are told once, at their next turn."),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok("There was no notice to clear."),
            Err(e) => Err(format!("could not clear notice: {e}")),
        }
    }

    /// Compact "On you" tile fact for Home (`home_work::on_you_fact`): reads ONLY the open decision count
    /// (`owner-decisions.jsonl`, incremental fold) and open asks counts (`owner-asks.jsonl`, stat-keyed cache).
    /// Skips `tasks()`, the 4 MiB `owner-words.jsonl` scan, `registered_projects`, and posture reads that Home
    /// never renders, keeping every warm Home draw fresh and fast.
    pub(crate) fn read_on_you_tile(&self) -> Value {
        let queue = match gone(&self.cards_path()) {
            Some(why) => json!({"unavailable": true, "why": why}),
            None => self.web_queue(),
        };
        let (open, decisions_why) = if queue.get("unavailable").and_then(Value::as_bool) == Some(true) {
            let why = queue.get("why").and_then(Value::as_str).unwrap_or("unknown").to_owned();
            (None, Some(why))
        } else {
            (queue.get("counts").and_then(|c| c.get("open")).and_then(Value::as_u64), None)
        };
        let (asks_counts, asks_why) = match gone(&self.asks_path()).map_or_else(|| self.read_jsonl_latest(&self.asks_path()), Err) {
            Ok(asks) => {
                let (mut clear, mut vague) = (0usize, 0usize);
                for r in asks.values() {
                    if str_field(r, "status") == "open" {
                        if SAYS_WHAT.iter().all(|k| !str_field(r, k).is_empty()) {
                            clear += 1;
                        } else {
                            vague += 1;
                        }
                    }
                }
                (Some((clear, vague)), None)
            }
            Err(why) => (None, Some(why)),
        };
        match (open, asks_counts) {
            (Some(d), Some((clear, vague))) => json!({"state": "ok", "decisions": d, "asks": clear, "vague_asks": vague}),
            _ => {
                let why = [decisions_why.as_deref(), asks_why.as_deref()]
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>()
                    .join("; ");
                json!({"state": "unknown", "why": if why.is_empty() { "the queues could not be read".to_owned() } else { why }})
            }
        }
    }

    pub fn read_on_you(&self, settings: &ConsoleSettings) -> PageData {
        let mut queue = match gone(&self.cards_path()) {
            Some(why) => json!({"unavailable": true, "why": why}),
            None => self.web_queue(),
        };
        // A card from another project's agent says so, and waits behind this project's own (`console.ledger_projects`).
        let projects = fleetd_chat::owner_cards::registered_projects(&self.global_dir).unwrap_or_default();
        let elsewhere = |seat: &str| fleetd_chat::owner_cards::project_of(&projects, seat)
            .filter(|p| !settings.ledger_projects.iter().any(|own| own == p)).map(str::to_owned);
        for card in queue.get_mut("entries").and_then(Value::as_array_mut).into_iter().flatten() {
            if let Some(project) = elsewhere(str_field(card, "asker")) { card["project"] = Value::String(project); }
        }
        let mut reports = Vec::new();
        let (decisions, decisions_why) = if queue.get("unavailable").and_then(Value::as_bool) == Some(true) {
            let why = queue.get("why").and_then(Value::as_str).unwrap_or("unknown").to_owned();
            reports.push(SourceReport::unknown("owner decision ledger", &self.cards_path(), true, &why));
            (Value::Null, Value::String(why))
        } else {
            reports.push(SourceReport::ready("owner decision ledger", &self.cards_path(), true, 0));
            (queue, Value::Null)
        };
        let (asks, asks_why) = match gone(&self.asks_path()).map_or_else(|| self.read_jsonl_latest(&self.asks_path()), Err) {
            Ok(asks) => {
                reports.push(SourceReport::ready("owner ask ledger", &self.asks_path(), true, 0));
                let mut open: Vec<Value> = asks.values()
                    .filter(|r| str_field(r, "status") != "reported")
                    .map(|r| {
                        let mut row = json!({
                            "id": str_field(r, "id"), "ts": str_field(r, "ts"), "ask": str_field(r, "ask"),
                            "source": str_field(r, "source"), "needs": r.get("needs").cloned().unwrap_or(Value::Null),
                            "status": str_field(r, "status"), "done_ref": r.get("done_ref").cloned().unwrap_or(Value::Null),
                        });
                        for said in SAYS_WHAT.iter().filter(|k| !str_field(r, k).is_empty()) { row[*said] = r[*said].clone(); }
                        if let Some(project) = elsewhere(str_field(r, "source")) { row["project"] = Value::String(project); }
                        row
                    }).collect();
                open.sort_by_key(ts_id_key);
                (Value::Array(open), Value::Null)
            }
            Err(why) => {
                reports.push(SourceReport::unknown("owner ask ledger", &self.asks_path(), true, &why));
                (Value::Null, Value::String(why))
            }
        };
        // The owner's asks from the records: the owner's own words (owner-words.jsonl), state/owner/by-when/link (task
        // rows carrying the owner-ask label, `console.owner_ask_label`). A closed ask leaves within one refresh because
        // the record is read fresh on every read.
        let (owner_asks, owner_asks_why) = self.read_owner_asks(settings);
        reports.push(match &owner_asks_why {
            Some(why) => SourceReport::unknown("owner asks", &self.owner_record_path(), true, why),
            None => SourceReport::ready("owner asks", &self.owner_record_path(), true, 0),
        });
        let mut answers: Vec<Value> = DECIDE_ROUTES.iter()
            .filter(|r| settings.write_routes.contains(**r))
            .filter_map(|r| r.rsplit('/').next())
            .map(|k| Value::String(k.to_owned())).collect();
        answers.sort_by(|a, b| a.as_str().cmp(&b.as_str()));
        let Value::Object(facts) = json!({
            "decisions": decisions, "decisions_why": decisions_why, "asks": asks, "asks_why": asks_why,
            "posture": self.read_posture(), "write": !answers.is_empty(), "answers": answers,
            "owner_asks": owner_asks, "owner_asks_why": owner_asks_why, "owner_name": self.owner_name,
        }) else { unreachable!("json object") };
        PageData::ready(reports, facts)
    }

    /// The owner's record path: `quote_check.record_file` resolved through the fleet global dir. Read here so the section
    /// reads the owner's words from the one record the writer and the hooks read (fleetd-infra `ownerwords::record_path`).
    fn owner_record_path(&self) -> PathBuf {
        fleetd_infra::ownerwords::record_path(&self.global_dir, None, None)
    }

    /// The owner's asks from the records: each open task row carrying the owner-ask label (`console.owner_ask_label`),
    /// with the owner's own words from the owner's record (`quote_check.record_file`), and state, owner, by-when and the
    /// link to the task from the row itself. A closed row is absent from the task record, so it leaves within one
    /// refresh; the records are read fresh on every read, so nothing is held and nothing is typed by hand. Returns the
    /// array and, on a record that did not read, why.
    fn read_owner_asks(&self, settings: &ConsoleSettings) -> (Value, Option<String>) {
        let Some(tasks) = self.tasks.as_ref() else {
            return (Value::Null, Some(crate::home_work::TASKS_NOT_BOUND.to_owned()));
        };
        let rows = match tasks() {
            Ok(rows) => rows,
            Err(why) => return (Value::Null, Some(why)),
        };
        // Each open task row carrying the owner-ask label: its id, its own owner/state/due, and the task id its words
        // answer. A row carries `words` only when the owner's words name the task id. The label is a setting, not a name.
        let label = settings.owner_ask_label.trim();
        let mut wanted: HashMap<String, Value> = HashMap::new();
        for row in &rows {
            let labelled = row.get("labels").and_then(Value::as_array).is_some_and(|ls| {
                ls.iter().filter_map(Value::as_str).any(|l| l == label)
            });
            if !labelled { continue; }
            let id = str_field(row, "id");
            if id.is_empty() { continue; }
            wanted.insert(id.to_owned(), row.clone());
        }
        // The owner's words for those tasks, from the owner's record. A record that does not read is UNKNOWN, never a guess.
        let record = self.owner_record_path();
        let words = match read_owner_words(&record, settings, &wanted) {
            Ok(words) => words,
            Err(why) => return (Value::Null, Some(why)),
        };
        let mut asks: Vec<Value> = wanted.iter()
            .map(|(id, row)| {
                let w = words.get(id);
                let owner = {
                    let row_owner = str_field(row, "owner").trim();
                    if row_owner.eq_ignore_ascii_case("unowned") || row_owner == "-" { self.owner_name.to_owned() } else { row_owner.to_owned() }
                };
                // The title is the task's own: never empty (the record's rows carry no title). The words are the passage
                // the row's own text quotes of the owner, shown with the record's own `at` when found, marked when the
                // passage is older than what this page reads, and absent when the row quotes no passage.
                let words = w.map(|w| {
                    if w.found { json!({"text": w.passage.as_str(), "at": w.at.as_str(), "found": true}) }
                    else { json!({"text": w.passage.as_str(), "at": "", "found": false}) }
                });
                json!({
                    "id": id, "title": format!("{}{}", intent_prefix_dec(row), str_field(row, "title")),
                    "words": words.unwrap_or(Value::Null),
                    "state": str_field(row, "state"), "owner": owner,
                    // `due` as the task record carries it: a NUMBER (`fab task list --json` writes 1797480000), and
                    // `str_field` reads "" from a number, so every row used to say "no date".
                    "due": field_str(row, "due"), "link": format!("/work#{id}"),
                    // Whose move it is, from the row's own words (fleetd_infra::owner_wait): the owner's when the row's
                    // next step, note or last clock move says he must act, and since when he was asked.
                    "waits": fleetd_infra::owner_wait::waits_on_owner(row, &self.owner_name, &settings.owner_wait_phrases),
                    "since": fleetd_infra::owner_wait::asked_at(row, label).map_or(String::new(), |t| (t as i64).to_string()),
                })
            })
            .collect();
        asks.sort_by_key(ts_id_key);
        (Value::Array(asks), None)
    }
}

/// One task's owner words for the section: the passage the row's own text quotes of the owner, and whether the owner's
/// record carries it. `found` is true when a record row's text CONTAINS the passage (white space folded) — his proven
/// words, shown with the record's own `at`. False when the passage is older than what the page reads — shown marked,
/// never as proven words. None when the row carries no quote — no words line at all.
struct OwnerWords {
    /// The passage quoted of the owner, taken from the row's own text.
    passage: String,
    /// The record row's own `at`, when the passage is found in the record.
    at: String,
    /// True when a record row's text contains the passage (white space folded): his proven words.
    found: bool,
}

/// The longest quoted passage ("…" or "…") in `texts`, the owner's own words a task row carries about him. None when no
/// text quotes a passage. This is the passage the section looks for in the owner's record.
fn longest_quoted(texts: &[&str]) -> Option<String> {
    let mut best: Option<(usize, String)> = None;
    for t in texts {
        let mut chars = t.char_indices().peekable();
        while let Some((start, ch)) = chars.next() {
            // A straight or curly open quote: scan to its close, keep the passage inside.
            let closer: Option<char> = match ch { '"' => Some('"'), '\u{201c}' => Some('\u{201d}'), _ => None };
            let Some(closer) = closer else { continue };
            for (j, c2) in chars.by_ref() {
                if c2 == closer {
                    let passage = t[start + ch.len_utf8()..j].trim().to_owned();
                    // A passage too short to be a quote of his words (a stray quotation mark) is not one.
                    if passage.chars().count() >= 8 && best.as_ref().is_none_or(|(bl, _)| passage.chars().count() > *bl) {
                        best = Some((passage.chars().count(), passage));
                    }
                    break;
                }
            }
        }
    }
    best.map(|(_, p)| p)
}

/// Fold white space and case for owner-record containment searches (matching `quote_check`).
fn fold_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if !c.is_whitespace() {
            for lc in c.to_lowercase() {
                out.push(lc);
            }
        }
    }
    out
}

struct OwnerWordsCacheEntry {
    stamp: FileMetaStamp,
    rows: Arc<[(String, String)]>,
    approx_bytes: usize,
    last_used: u64,
}

#[derive(Default)]
struct OwnerWordsCache {
    tick: u64,
    bytes: usize,
    entries: HashMap<(PathBuf, usize), OwnerWordsCacheEntry>,
}

impl OwnerWordsCache {
    fn remove_key(&mut self, key: &(PathBuf, usize)) {
        if let Some(old) = self.entries.remove(key) {
            self.bytes = self.bytes.saturating_sub(old.approx_bytes);
        }
    }

    fn evict_over_budget(&mut self, keep: &(PathBuf, usize)) {
        while self.entries.len() > OWNER_WORDS_CACHE_MAX_FILES || self.bytes > OWNER_WORDS_CACHE_MAX_BYTES {
            let victim = self
                .entries
                .iter()
                .filter(|(k, _)| *k != keep)
                .min_by_key(|(_, e)| e.last_used)
                .map(|(k, _)| k.clone())
                .or_else(|| self.entries.iter().min_by_key(|(_, e)| e.last_used).map(|(k, _)| k.clone()));
            let Some(victim) = victim else { break };
            self.remove_key(&victim);
        }
    }

    fn insert_entry(&mut self, key: (PathBuf, usize), stamp: FileMetaStamp, rows: Arc<[(String, String)]>, approx_bytes: usize) {
        if approx_bytes > OWNER_WORDS_CACHE_MAX_BYTES {
            self.remove_key(&key);
            return;
        }
        self.remove_key(&key);
        self.tick = self.tick.wrapping_add(1);
        let entry = OwnerWordsCacheEntry {
            stamp,
            rows,
            approx_bytes,
            last_used: self.tick,
        };
        self.bytes = self.bytes.saturating_add(approx_bytes);
        self.entries.insert(key.clone(), entry);
        self.evict_over_budget(&key);
    }
}

static OWNER_WORDS_CACHE: OnceLock<Mutex<OwnerWordsCache>> = OnceLock::new();

fn owner_words_cache_census() -> fleetd_infra::heap::Reading {
    let base = fleetd_infra::heap::Reading::new(
        "console.decisions.owner_words",
        "decisions.rs:OWNER_WORDS_CACHE",
        "stat-keyed parsed and folded tail cache for owner-words.jsonl",
    )
    .bound(OWNER_WORDS_CACHE_MAX_FILES)
    .bound_bytes(OWNER_WORDS_CACHE_MAX_BYTES as u64);
    match OWNER_WORDS_CACHE.get() {
        Some(lock) => base.read(lock, |r, c| r.entries(c.entries.len()).bytes(c.bytes as u64)),
        None => base.entries(0).bytes(0),
    }
}

fn owner_words_cache() -> &'static Mutex<OwnerWordsCache> {
    OWNER_WORDS_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| Some(vec![owner_words_cache_census()]));
        Mutex::new(OwnerWordsCache::default())
    })
}

fn read_owner_words_rows(record: &Path, max_bytes: usize) -> Result<Arc<[(String, String)]>, String> {
    let key = (record.to_path_buf(), max_bytes);
    let pre_stamp = match fs::symlink_metadata(record) {
        Ok(meta) if meta.file_type().is_file() => {
            let stamp = meta_stamp_of(&meta);
            let mut cache = owner_words_cache().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if cache.entries.get(&key).is_some_and(|e| e.stamp == stamp) {
                cache.tick = cache.tick.wrapping_add(1);
                let tick = cache.tick;
                if let Some(entry) = cache.entries.get_mut(&key) {
                    entry.last_used = tick;
                    return Ok(Arc::clone(&entry.rows));
                }
            }
            Some(stamp)
        }
        _ => {
            if let Some(lock) = OWNER_WORDS_CACHE.get() {
                lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove_key(&key);
            }
            None
        }
    };
    let (raw, start) = crate::backing::read_cached_append_tail_bytes(record, max_bytes).map_err(|e| {
        if let Some(lock) = OWNER_WORDS_CACHE.get() {
            lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove_key(&key);
        }
        format!("cannot read the owner's record: {e}")
    })?;
    let slice: &[u8] = if start > 0 {
        match raw.iter().position(|&b| b == b'\n') { Some(nl) => &raw[nl + 1..], None => &[] }
    } else {
        &raw
    };
    // The record's rows, in read order: each carries its own `at` and pre-folded `text`.
    let mut rows: Vec<(String, String)> = Vec::new();
    let mut approx_bytes = record.as_os_str().len().saturating_add(std::mem::size_of::<OwnerWordsCacheEntry>());
    for line in String::from_utf8_lossy(slice).lines() {
        if line.trim().is_empty() { continue; }
        let Ok(Value::Object(row)) = serde_json::from_str::<Value>(line) else { continue };
        let row = Value::Object(row);
        let text = str_field(&row, "text");
        if text.trim().is_empty() { continue; }
        let at = str_field(&row, "at").to_owned();
        let folded = fold_text(text);
        approx_bytes = approx_bytes
            .saturating_add(std::mem::size_of::<(String, String)>())
            .saturating_add(at.capacity())
            .saturating_add(folded.capacity());
        rows.push((at, folded));
    }
    let rows: Arc<[(String, String)]> = rows.into();
    if let Some(pre) = pre_stamp {
        if let Ok(post_meta) = fs::symlink_metadata(record) {
            if post_meta.file_type().is_file() && meta_stamp_of(&post_meta) == pre {
                owner_words_cache()
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert_entry(key, pre, Arc::clone(&rows), approx_bytes);
            }
        }
    }
    Ok(rows)
}

/// The owner's words for the open asks, read from the owner's record (`quote_check.record_file`). The record is the
/// owner's own words as chat messages (the `owner_words` timer appends them; its rows carry message ids and a `text`,
/// never a task id), so a task's words are found by CONTENT, not by id: the passage the task row's own text quotes of
/// the owner (`longest_quoted`), matched against the record's pre-folded rows by containment (`fold_text`).
///
/// Bounded by the LIVE `console.decisions_read_bytes` (not a hardcoded default, so an operator's setting raises this
/// reader too), and reads only the TAIL of the record: a draw needs the recent words, not the whole ~7 MiB file. A
/// record that grows past the bound no longer blows the read — the tail within the bound is what a page can cite. Err
/// is why the record did not read, so the section says UNKNOWN rather than guessing.
fn read_owner_words(record: &Path, settings: &ConsoleSettings, wanted: &HashMap<String, Value>) -> Result<HashMap<String, OwnerWords>, String> {
    let rows = read_owner_words_rows(record, settings.decisions_read_bytes)?;
    // Each ask: the longest quoted passage of its own text, matched against the record's pre-folded rows.
    let mut out: HashMap<String, OwnerWords> = HashMap::new();
    for (id, row) in wanted {
        let next = str_field(row, "next");
        let criteria = row.get("criteria").and_then(Value::as_array).map(|a| {
            a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(" ")
        }).unwrap_or_default();
        let Some(passage) = longest_quoted(&[next, &criteria]) else { continue };
        let needle = fold_text(&passage);
        // The record row whose text CONTAINS the passage (white space folded), latest first: his proven words, shown
        // with the record's own `at`. Not found: the passage is older than what this page reads — shown marked, never
        // as his proven words.
        let found = rows.iter().rev().find(|(_, folded)| folded.contains(&needle));
        out.insert(id.clone(), OwnerWords {
            passage,
            at: found.map(|(at, _)| at.clone()).unwrap_or_default(),
            found: found.is_some(),
        });
    }
    Ok(out)
}

/// Free text for a page, escaped, with break opportunities inside long tokens only: after "/" and "_" and before
/// ".", so a long path or name wraps at its separators instead of between letters. It composes the two helpers
/// already doing this job (pages_b1::code_path for "/", pages_ops_supply::break_identities for "@"/"_"/"."), and
/// adds nothing to the text: a <wbr> is a zero-width tag, and every other character is escaped as esc does. A token
/// shorter than `LONG` is never broken, so plain words and short numbers stay untouched; `LONG` is 32 because below
/// it a token already fits any console column (the escaped form of a 25-character payload is 37 and would otherwise
/// be split).
pub fn free_text(s: &str) -> String {
    const LONG: usize = 32;
    let e = crate::render::esc(s);
    let mut out = String::with_capacity(e.len() + 8);
    for token in e.split_inclusive(' ') {
        // The token's own length, not its escaped length: a quote is one character to the reader, "&quot;" six.
        let visible = token.trim_end().replace("&amp;", "&").replace("&quot;", "\"").replace("&#39;", "'").replace("&lt;", "<").replace("&gt;", ">").chars().count();
        if visible < LONG { out.push_str(token); continue; }
        let mut rest = token;
        while let Some(amp) = rest.find('&') {
            let (head, tail) = rest.split_at(amp);
            break_token(head, &mut out);
            // An entity ("&quot;") is copied whole: never a <wbr> inside one.
            let ent = tail.find(';').map_or(tail.len(), |semi| semi + 1);
            out.push_str(&tail[..ent]);
            rest = &tail[ent..];
        }
        break_token(rest, &mut out);
    }
    out
}

/// The separators a long token breaks at: after "/" and "_", before ".".
fn break_token(token: &str, out: &mut String) {
    for ch in token.chars() {
        match ch {
            '/' | '_' => { out.push(ch); out.push_str("<wbr>"); }
            '.' => { out.push_str("<wbr>"); out.push(ch); }
            _ => out.push(ch),
        }
    }
}

/// What an ask says before the page draws it as a card: the one thing to do, where, and how long it takes
/// (`fleet asks add --do --where --takes`). An ask without all three is folded with a button that asks its agent.
const SAYS_WHAT: [&str; 3] = ["do", "where", "takes"];
/// How many cards the page opens with; the rest wait in one fold.
const OPENS_WITH: usize = 3;
/// How long a sent answer stands above the cards, where the person who sent it is looking.
const JUST_SENT_S: i64 = 600;
/// How many of the owner's own asks are drawn with their words, state and date; the live hub has 126 open.
const ASKS_SHOWN: usize = 10;
/// How much of a card's story is read before "Read the rest".
const STORY_CHARS: usize = 600;

/// The open asks, counted as the page draws them: those that say what to do, and those that do not.
pub(crate) fn asks_waiting(asks: &[Value]) -> (Vec<&Value>, Vec<&Value>) {
    asks.iter().filter(|r| str_field(r, "status") == "open")
        .partition(|r| SAYS_WHAT.iter().all(|k| !str_field(r, k).is_empty()))
}

/// One thing that waits for the person: a question with its options, or something to do by hand.
#[derive(Clone, Copy)]
enum Waiting<'a> { Question(&'a Value), Errand(&'a Value) }

/// `/on-you`: first what needs this person now (late and due soonest first, then this project's before others, questions
/// before errands), each as one card; then folds for everything else. What did not read is one quiet line that keeps its
/// reason inside.
#[cfg(test)]
fn draw_on_you(data: &PageData) -> String {
    draw_on_you_with(data, &ConsoleSettings::default())
}

/// [`draw_on_you`], with the console's settings: the owner's clock (`clock.zone`) is what his times read in.
pub fn draw_on_you_with(data: &PageData, settings: &ConsoleSettings) -> String {
    let facts = &data.facts;
    let zone = owner_zone(settings);
    let mut out = String::from("<div class=\"onyou\"><div class=\"onyou-col\"><h1>On you <small>what your agents need from you</small></h1>");
    let cards = facts.get("decisions").and_then(Value::as_object);
    let asks = facts.get("asks").and_then(Value::as_array);
    let write = facts.get("write").and_then(Value::as_bool).unwrap_or(false);
    let answers: Vec<&str> = if write {
        facts.get("answers").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect()
    } else { Vec::new() };
    let window = facts.get("window") == Some(&Value::Bool(true));
    let owner = str_of(facts, "owner_name");
    let list_of = |k: &str| cards.and_then(|c| c.get(k)).and_then(Value::as_array).map_or(&[][..], Vec::as_slice);
    let (open, stuck): (Vec<&Value>, Vec<&Value>) = list_of("entries").iter().partition(|c| str_field(c, "status") == "open");
    let (errands, mut vague) = asks_waiting(asks.map_or(&[][..], Vec::as_slice));
    vague.sort_by_key(|r| std::cmp::Reverse(ts_id_key(r)));
    let mut waiting: Vec<Waiting<'_>> = open.into_iter().map(Waiting::Question).chain(errands.into_iter().map(Waiting::Errand)).collect();
    waiting.sort_by_key(|w| {
        let (row, errand) = match w { Waiting::Question(r) => (r, false), Waiting::Errand(r) => (r, true) };
        let due = stamp_epoch(&field_str(row, "due")).map(|e| e as i64);
        (due.map_or(1, |_| 0), due.unwrap_or(i64::MAX), errand, std::cmp::Reverse(ts_id_key(row)))
    });

    let complete = cards.is_some() && asks.is_some();
    let unread = match (cards.is_some(), asks.is_some()) {
        (false, true) => "Your questions",
        (true, false) => "The things only you can do",
        _ => "Your questions and the things only you can do",
    };
    let lead = match (waiting.len(), complete) {
        (0, true) => "Nothing needs you right now.".to_owned(),
        (0, false) => format!("{unread} could not be read. Something may be waiting for you."),
        (1, _) => "One thing needs you.".to_owned(),
        (n, _) if n <= OPENS_WITH => format!("{n} things need you."),
        (n, _) => format!("{} things need you. Start with these.", crate::render::capped(n)),
    };
    let _ = write!(out, "<p class=\"lead\">{lead}</p>");
    if waiting.is_empty() && complete {
        out.push_str("<p class=\"sub\">When an agent needs a decision from you, or something only you can do, it shows up here.</p>");
    }
    if !answers.is_empty() { out.push_str("<p id=\"said\" class=\"said\" role=\"status\"></p>"); }
    if !complete { push_unread(&mut out, facts, &[("decisions", "your questions"), ("asks", "things only you can do")]); }

    let (just, earlier): (Vec<&Value>, Vec<&Value>) = list_of("sent").iter().partition(|r| age_s(str_field(r, "ts")).is_some_and(|s| s < JUST_SENT_S));
    for r in &just {
        let _ = write!(out, "<p class=\"notice sent\">Sent to <b>{}</b>: {} <small>{}, {}</small></p>",
            who(str_field(r, "asker")), his_answer(r), free_text(str_field(r, "title")), when(r));
    }
    let now = UtcTimestamp::now().map(|n| n.as_unix_f64()).unwrap_or(0.0) as i64;
    let draw = |w: &Waiting<'_>, o: &mut String| match w {
        Waiting::Question(c) => draw_card(c, &answers, owner, window, &zone, now, o),
        Waiting::Errand(r) => draw_errand(r, &zone, now, o),
    };
    let (first, rest) = waiting.split_at(waiting.len().min(OPENS_WITH));
    if !first.is_empty() {
        out.push_str("<div class=\"cards needs\">");
        for w in first { draw(w, &mut out); }
        out.push_str("</div>");
    }
    fold(&mut out, "More that waits for you", rest.len(), false, |o| {
        o.push_str("<div class=\"cards needs\">");
        for w in rest { draw(w, o); }
        o.push_str("</div>");
    });
    fold(&mut out, "Answered, but not delivered yet", stuck.len(), true, |o| {
        o.push_str("<div class=\"cards needs\">");
        for c in &stuck { draw_card(c, &answers, owner, window, &zone, now, o); }
        o.push_str("</div>");
    });
    let requests = list_of("requests");
    fold(&mut out, "Other asks from your agents", vague.len(), false, |o| {
        o.push_str("<p class=\"sub\">These are not written as one thing to do, with a place and a time. Press Ask, and the agent says exactly that.</p><div class=\"cards needs\">");
        for r in &vague { draw_vague(r, requests, &answers, o); }
        o.push_str("</div>");
    });
    out.push_str("</div><div class=\"onyou-col\">");
    push_owner_asks(&mut out, facts, &zone, now);
    let may_file = answers.contains(&"file");
    if may_file || !requests.is_empty() {
        let title = if may_file { "Ask an agent for something" } else { "What you asked agents for" };
        fold_any(&mut out, title, requests.len(), false, |o| {
            if may_file {
                o.push_str(
                    "<div class=\"node card\" id=\"file-card\">\
                     <label class=\"sub\">Which agent <input id=\"file-to\" size=\"14\" autocomplete=\"off\" placeholder=\"its name\"></label>\
                     <label class=\"sub\">What you need <input id=\"file-title\" size=\"48\" autocomplete=\"off\" placeholder=\"in one line\"></label>\
                     <label class=\"sub\">Why, and what it is for<textarea id=\"file-context\" rows=\"2\"></textarea></label>\
                     <button type=\"button\" data-decide=\"file\">Send the request</button></div>",
                );
            }
            o.push_str("<div class=\"cards needs\">");
            for r in requests { draw_request(r, &answers, &zone, now, o); }
            o.push_str("</div>");
        });
    }
    let closed = list_of("closed");
    fold(&mut out, "Answered or closed lately", closed.len() + earlier.len(), false, |o| {
        o.push_str("<ul>");
        for r in &earlier {
            let _ = write!(o, "<li>{} <span class=\"sub\">answered, {}: {}</span></li>", free_text(str_field(r, "title")), when(r), his_answer(r));
        }
        for c in closed {
            let _ = write!(o, "<li>{} <span class=\"sub\">{}, {}: {}</span></li>",
                free_text(str_field(c, "title")), esc(str_field(c, "status")), when(c), free_text(str_field(c, "because")));
        }
        o.push_str("</ul>");
    });
    push_unread(&mut out, facts, &[("owner_asks", "what you asked for")]);
    out.push_str("<p class=\"sub\"><a href=\"/work\">Who has what, on Work</a></p>");
    // Close the two columns: the cards' column, then the page.
    out.push_str("</div></div>");
    out
}

/// A closed fold with its count, or nothing when it would be empty. The count stands in its own tag: a refresh finds an
/// opened fold again by the words before it (console.js).
fn fold(out: &mut String, title: &str, n: usize, open: bool, body: impl FnOnce(&mut String)) {
    if n > 0 { fold_any(out, title, n, open, body); }
}

fn fold_any(out: &mut String, title: &str, n: usize, open: bool, body: impl FnOnce(&mut String)) {
    let count = if n > 0 { format!("<small>{n}</small>") } else { String::new() };
    let _ = write!(out, "<details class=\"fold\"{}><summary>{title} {count}</summary>", if open { " open" } else { "" });
    body(out);
    out.push_str("</details>");
}

/// Why a ledger that was written once is not there to read: its hash chain stands beside it and the ledger does not. A fleet
/// that never asked anything has neither, and there an absent ledger is an empty one.
fn gone(ledger: &Path) -> Option<String> {
    let mut chain = ledger.as_os_str().to_owned();
    chain.push(".chain");
    (!ledger.exists() && Path::new(&chain).exists()).then(|| format!("{} is gone, and its chain is still there", ledger.display()))
}

/// The parts that did not read, as one quiet line; each reason is inside, for whoever repairs it.
fn push_unread(out: &mut String, facts: &Map<String, Value>, parts: &[(&str, &str)]) {
    let unread: Vec<_> = parts.iter().filter(|(key, _)| !facts.get(*key).is_some_and(|v| v.is_object() || v.is_array())).collect();
    if unread.is_empty() { return; }
    let names: Vec<&str> = unread.iter().map(|(_, name)| *name).collect();
    let _ = write!(out, "<details class=\"quiet\"><summary>Part of this page did not load: {}</summary>", names.join(" and "));
    for (key, name) in unread {
        let why = facts.get(&format!("{key}_why")).and_then(Value::as_str).unwrap_or("the record was not read");
        let _ = write!(out, "<p class=\"sub\">{name}: UNKNOWN: {}</p>", free_text(why));
    }
    out.push_str("</details>");
}

/// What the owner asked for, from the records: the owner's own words, state, by-when and the task. A closed ask is absent
/// from the task record, so it leaves within one refresh. Nobody is named here: the reader is the owner. The ones whose
/// words the owner's record carries come first, newest first; past `ASKS_SHOWN` a row is its title and its link.
fn push_owner_asks(out: &mut String, facts: &Map<String, Value>, zone: &Zone, now: i64) {
    let mut items: Vec<&Value> = facts.get("owner_asks").and_then(Value::as_array).into_iter().flatten().collect();
    let proven = |r: &Value| r["words"]["found"] == true;
    let number = |r: &Value| str_field(r, "id").rsplit('/').next().and_then(|n| n.parse::<u64>().ok()).unwrap_or(0);
    // A row waiting on the owner stands first of all: it is his move, and nothing else moves it.
    items.sort_by_cached_key(|r| std::cmp::Reverse((waits_on_you(r), proven(r), str_field(&r["words"], "at").to_owned(), number(r))));
    let (shown, rest) = items.split_at(items.len().min(ASKS_SHOWN));
    fold(out, "What you asked for", items.len(), true, |o| {
        o.push_str("<div class=\"scroll\"><table class=\"cols\"><tr><th>Your words</th><th class=\"nowrap\">State</th><th class=\"nowrap\">By when</th><th class=\"nowrap\">Task</th></tr>");
        for r in shown {
            // A passage the owner's record, as far as it is read, does not carry is never shown as proven words.
            let (words, at) = (str_field(&r["words"], "text"), str_field(&r["words"], "at"));
            // His words are the headline; the time is his words' own stamp, beside them in his own clock ("Tue 5:39pm").
            let mark = match (words.is_empty(), proven(r)) {
                (true, _) => String::new(),
                (false, true) => owner_when(at, zone, now),
                (false, false) => "as noted in the task, older than what this page reads".to_owned(),
            };
            let line = |before: &str, text: &str| if text.is_empty() { String::new() } else { format!("<p class=\"sub\">{before}{text}</p>") };
            let _ = write!(o, "<tr><td>{}{}{}{}</td><td class=\"nowrap\">{}</td><td class=\"nowrap\">{}</td><td class=\"nowrap\"><a href=\"{}\">{}</a></td></tr>",
                free_text(words), line("", &mark), line("", &free_text(str_field(r, "title"))), line("with ", &free_text(str_field(r, "owner"))),
                esc(&ask_state(r, zone, now)), esc(&by_when(r, zone, now)), esc(str_field(r, "link")), esc(str_field(r, "id")));
        }
        o.push_str("</table></div>");
        let late = |r: &Value| by_when(r, zone, now).starts_with("late");
        let mut rest_sorted: Vec<&Value> = rest.to_vec();
        rest_sorted.sort_by_cached_key(|r| std::cmp::Reverse((waits_on_you(r), late(r))));
        fold(o, "The rest of what you asked for", rest_sorted.len(), false, |o| {
            o.push_str("<ul>");
            for r in &rest_sorted {
                let _ = write!(o, "<li><a href=\"{}\">{}</a> <span class=\"sub\">{}, {}, {}</span></li>",
                    esc(str_field(r, "link")), free_text(str_field(r, "title")),
                    esc(&ask_state(r, zone, now)), esc(&by_when(r, zone, now)), esc(str_field(r, "owner")));
            }
            o.push_str("</ul>");
        });
    });
}

/// Seconds since an RFC 3339 stamp (negative: still ahead), or None when it does not read.
fn age_s(ts: &str) -> Option<i64> {
    stamp_epoch(ts).map(|then| (UtcTimestamp::now().map(|n| n.as_unix_f64()).unwrap_or(0.0) - then) as i64)
}

/// The Unix second a row's stamp reads as: a bare NUMBER (the task record's own `due`, e.g. 1797480000) first, then an
/// RFC 3339 stamp. `str_field` gives "" for a number, so a row whose `due` is a number used to read "no date" on every
/// page — the task record's `due` is a number, and 15211 of the 17582 open/active rows carry one. None reads nothing.
fn stamp_epoch(ts: &str) -> Option<f64> {
    let ts = ts.trim();
    if ts.is_empty() { return None; }
    ts.parse::<i64>().ok().map(|n| n as f64).or_else(|| UtcTimestamp::parse_rfc3339(ts).map(UtcTimestamp::as_unix_f64))
}

/// The owner's clock: `clock.zone` (the owner's IANA zone, the same key the morning report and the intent log read),
/// loaded from zoneinfo. A name zoneinfo cannot load reads UTC, as every other reader of `clock.zone` does.
pub fn owner_zone(settings: &ConsoleSettings) -> Zone {
    Zone::load(Path::new("/usr/share/zoneinfo"), &settings.clock_zone).unwrap_or_else(|_| Zone::utc())
}

/// A stamp as the owner reads his own clock: "today 8:39pm" when it falls today, "tomorrow 8:39pm" tomorrow,
/// "yesterday 8:39pm" yesterday, else "Tue 8:39pm" (the weekday's own three letters). A stamp that does not read stays
/// as it stands, never as a guess.
fn owner_when(ts: &str, zone: &Zone, now: i64) -> String {
    let Some(epoch) = stamp_epoch(ts) else { return ts.to_owned() };
    let at = epoch.floor() as i64;
    let (y, m, d, hh, mi) = civil_day(at + zone.offset_at(at));
    let days = (at + zone.offset_at(at)).div_euclid(86_400);
    let day_word = if days == now.days_in(zone) {
        "today".to_owned()
    } else if days == now.days_in(zone) + 1 {
        "tomorrow".to_owned()
    } else if days == now.days_in(zone) - 1 {
        "yesterday".to_owned()
    } else {
        weekday_abbr(days_from_civil(y, m, d)).to_owned()
    };
    let h12 = if hh % 12 == 0 { 12 } else { hh % 12 };
    let suffix = if hh < 12 { "am" } else { "pm" };
    format!("{day_word} {h12}:{mi:02}{suffix}")
}

/// The local (y, m, d, hour, minute) of a Unix second read in `zone`'s wall clock.
fn civil_day(at: i64) -> (i64, i64, i64, i64, i64) {
    let (y, m, d) = fleetd_infra::time::civil_from_days(at.div_euclid(86_400));
    let sod = at.rem_euclid(86_400);
    (y, m, d, sod / 3600, (sod % 3600) / 60)
}

/// Which local day a Unix second falls in, read in `zone`'s wall clock: days since 1970-01-01. "Today", "tomorrow" and
/// "yesterday" are days apart in the owner's own clock, not in UTC's.
trait LocalDay {
    fn days_in(self, zone: &Zone) -> i64;
}

impl LocalDay for i64 {
    fn days_in(self, zone: &Zone) -> i64 {
        (self + zone.offset_at(self)).div_euclid(86_400)
    }
}

/// The weekday's three letters for a day `days` since 1970-01-01 (1970-01-01 was Thursday).
fn weekday_abbr(days: i64) -> &'static str {
    const NAMES: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    NAMES[(days + 4).rem_euclid(7) as usize]
}

/// A span of time as people say it: "3 minutes", "2 hours", "20 days".
fn span_words(secs: i64) -> String {
    let (n, unit) = match secs {
        s if s < 3_600 => ((s / 60).max(1), "minute"),
        s if s < 86_400 => (s / 3_600, "hour"),
        s if s < 60 * 86_400 => (s / 86_400, "day"),
        s => (s / (30 * 86_400), "month"),
    };
    format!("{n} {unit}{}", if n == 1 { "" } else { "s" })
}

/// A row's by-when in the owner's own clock: "today 8pm", "Thu 5pm", "in 3 days", or "late, was Thu 5pm" when it has
/// passed. The row's `due` reads as a NUMBER (the task record's own form) or as an RFC 3339 stamp; a stamp that does not
/// read stays as it stands. Nothing reads "no date" only when the row carries no due at all.
fn by_when(item: &Value, zone: &Zone, now: i64) -> String {
    let due = field_str(item, "due");
    if due.trim().is_empty() { return "no date".to_owned(); }
    let Some(epoch) = stamp_epoch(&due) else { return due.to_owned() };
    let at = epoch.floor() as i64;
    let friendly = owner_when(&due, zone, now);
    match (at < now, waits_on_you(item)) {
        (true, true) => format!("late since {friendly}"),
        (true, false) => format!("late, was {friendly}"),
        (false, _) => friendly,
    }
}

/// True when the ask's own words say the owner must act: it is his move, not an agent's.
fn waits_on_you(ask: &Value) -> bool { ask["waits"] == true }

/// The State cell of an ask: its task state, and for a row waiting on the owner "waiting on you since <when>" in his clock.
fn ask_state(ask: &Value, zone: &Zone, now: i64) -> String {
    if !waits_on_you(ask) { return str_field(ask, "state").to_owned(); }
    match str_field(ask, "since") {
        "" => "waiting on you".to_owned(),
        since => format!("waiting on you since {}", owner_when(since, zone, now)),
    }
}

/// When a row was written, escaped: "just now", "2 hours ago". A stamp that does not read stays as it is.
fn when(item: &Value) -> String {
    let ts = str_field(item, "ts");
    match age_s(ts) {
        None => esc(ts),
        Some(s) if s < 60 => "just now".to_owned(),
        Some(s) => format!("{} ago", span_words(s)),
    }
}

/// Who wrote a row, escaped: an agent's name, or words for a sender that has only a number.
fn who(sender: &str) -> String {
    let name = sender.split(':').next().unwrap_or("").trim();
    let numbered = name.len() == 36 && name.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-');
    if name.is_empty() || name == "cli" || numbered { "an agent".to_owned() } else { free_text(name) }
}

fn his_answer(r: &Value) -> String {
    let (label, comment) = (free_text(str_field(r, "label")), free_text(str_field(r, "comment")));
    match (str_field(r, "choice") == fleetd_chat::owner_cards::OWN_WORDS, comment.is_empty()) {
        (true, _) => comment,
        (false, true) => label,
        (false, false) => format!("{label}. {comment}"),
    }
}

/// A long story is cut at a paragraph or a sentence, and the rest opens in place.
fn push_story(out: &mut String, text: &str) {
    if text.trim().is_empty() { return; }
    let limit = text.char_indices().nth(STORY_CHARS).map(|(at, _)| at);
    let cut = limit.and_then(|at| {
        let head = &text[..at];
        head.rfind("\n\n").or_else(|| head.rfind('\n')).or_else(|| head.rfind(". ").map(|i| i + 1)).or_else(|| head.rfind(' ')).filter(|i| *i > 0)
    });
    let (head, rest) = text.split_at(cut.unwrap_or(text.len()));
    let _ = write!(out, "<div class=\"ctx\">{}</div>", free_text(head));
    if !rest.trim().is_empty() {
        let _ = write!(out, "<details><summary>Read the rest</summary><div class=\"ctx\">{}</div></details>", free_text(rest.trim()));
    }
}

/// The owner's clock for a card head: the zone every stamp reads in, and the instant to read from.
struct CardClock<'a> {
    zone: &'a Zone,
    now: i64,
}

/// A card's opening tag, its question, and who wrote it when. `says` is the verb line before the name.
fn push_card_head(out: &mut String, item: &Value, title: &str, says: &str, by: &str, extra: &str, clock: CardClock<'_>) {
    let rev = item.get("rev").and_then(Value::as_u64).unwrap_or(1);
    let project = match str_field(item, "project") { "" => String::new(), p => format!(", for the project {}", free_text(p)) };
    let state = str_field(item, "status");
    let state = if state.is_empty() { String::new() } else { format!("<span class=\"st\">{}</span>", esc(state)) };
    let due = by_when(item, clock.zone, clock.now);
    let due = if due == "no date" { String::new() } else { format!("<span class=\"by\">{}</span>", esc(&due)) };
    let _ = write!(
        out, "<div class=\"node card\" data-id=\"{}\" data-rev=\"{rev}\" data-who=\"{}\"{extra}><h3>{}</h3><p class=\"sub\">{}{}{says} {}, {}{project}</p>",
        esc(str_field(item, "id")), who(by).replace("<wbr>", ""), free_text(title), state, due, who(by), when(item)
    );
    // Positional `{}`: id, who, title, state, due, by, when = 7. Inline names: rev, extra, says, project.
}

fn draw_card(card: &Value, answers: &[&str], owner: &str, window: bool, zone: &Zone, now: i64, out: &mut String) {
    let (id, status) = (str_field(card, "id"), str_field(card, "status"));
    let restricted = window && card.get("device_required") == Some(&Value::Bool(true));
    let answers = if restricted { &[][..] } else { answers };
    let open = status == "open";
    let replies = card.get("replies").and_then(Value::as_array).map_or(&[][..], Vec::as_slice);
    let by_him = |r: &&Value| matches!(str_field(r, "by"), OWNER) || str_field(r, "by") == owner;
    // His last comment stands as the reason when he dismisses the card after it: nobody says the same thing twice.
    let said = replies.iter().rev().find(by_him).map_or_else(String::new, |r| format!(" data-said=\"{}\"", esc(str_field(r, "text"))));
    push_card_head(out, card, str_field(card, "title"), "Asked by", str_field(card, "asker"), &said, CardClock { zone, now });
    push_story(out, str_field(card, "context"));
    if restricted { out.push_str("<p>Press this on your phone or laptop.</p>"); }
    for r in replies.iter().skip(replies.len().saturating_sub(2)) {
        let name = if by_him(&r) { "You".to_owned() } else { who(str_field(r, "by")) };
        let _ = write!(out, "<p class=\"reply\"><b>{name}</b>, {}: {}</p>", when(r), free_text(str_field(r, "text")));
    }
    if card.get("revised_after_comment") == Some(&Value::Bool(true)) { out.push_str("<p class=\"sub\">Changed after your comment.</p>"); }
    if !open {
        let verdict = card.get("verdict").unwrap_or(&Value::Null);
        let _ = write!(out, "<p>You answered: {}</p>", his_answer(verdict));
        if answers.contains(&"deliver") { out.push_str("<button type=\"button\" data-decide=\"deliver\">Send it again</button>"); }
        out.push_str("</div>");
        return;
    }
    let options = card.get("options").and_then(Value::as_array).map_or(&[][..], Vec::as_slice);
    if !options.is_empty() {
        out.push_str("<ul class=\"opts\">");
        for o in options {
            let best = o.get("recommended").and_then(Value::as_bool) == Some(true);
            let words = format!("<b>{}</b>{}<small>{}</small>", free_text(str_field(o, "label")),
                if best { " <span class=\"pill ok\">Recommended</span>" } else { "" }, free_text(str_field(o, "consequence")));
            let class = if best { " class=\"best\"" } else { "" };
            let grant = draw_option_grant(o);
            let _ = if answers.contains(&"verdict") {
                write!(out, "<li{class}><button type=\"button\" data-decide=\"verdict\" data-choice=\"{}\">{words}</button>{grant}</li>", esc(str_field(o, "key")))
            } else {
                write!(out, "<li{class}><div>{words}</div>{grant}</li>")
            };
        }
        out.push_str("</ul>");
    }
    let (verdict, comment) = (answers.contains(&"verdict"), answers.contains(&"comment"));
    if verdict || comment {
        let _ = write!(out, "<label class=\"sub\">{}<textarea data-draft name=\"comment-{}\" rows=\"2\" autocomplete=\"off\"></textarea></label>",
            if verdict { "Or answer in your own words" } else { "Comment" }, esc(id));
    }
    if verdict {
        let _ = write!(out, "<button type=\"button\" data-decide=\"verdict\" data-choice=\"{}\">Send as my answer</button>", fleetd_chat::owner_cards::OWN_WORDS);
    }
    if comment { out.push_str("<button type=\"button\" class=\"soft\" data-decide=\"comment\">Comment, keep it open</button>"); }
    if answers.contains(&"dismiss") { out.push_str("<button type=\"button\" class=\"soft\" data-decide=\"dismiss\">Dismiss it</button>"); }
    out.push_str("</div>");
}

/// Something only this person can do: what, where and how long first, then the story behind it.
fn draw_errand(ask: &Value, zone: &Zone, now: i64, out: &mut String) {
    push_card_head(out, ask, str_field(ask, "do"), "Asked by", str_field(ask, "source"), "", CardClock { zone, now });
    let _ = write!(out, "<dl class=\"say\"><dt>Where</dt><dd>{}</dd><dt>How long</dt><dd>{}</dd></dl>",
        free_text(str_field(ask, "where")), free_text(str_field(ask, "takes")));
    push_story(out, str_field(ask, "ask"));
    let _ = write!(out, "<p class=\"sub\">When it is done, tell {} in <a href=\"/chat\">Chat</a>.</p></div>", who(str_field(ask, "source")));
}

/// An ask that does not say what to do: its words, and a button that asks its agent, through the same request a person can
/// file by hand. Once asked, the row says so instead.
fn draw_vague(ask: &Value, requests: &[Value], answers: &[&str], out: &mut String) {
    let (id, from) = (str_field(ask, "id"), str_field(ask, "source"));
    let _ = write!(out, "<div class=\"node card\" data-id=\"{}\" data-who=\"{}\"><div class=\"ctx\">{}</div><p class=\"sub\">Written by {}, {}</p>",
        esc(id), who(from).replace("<wbr>", ""), free_text(str_field(ask, "ask")), who(from), when(ask));
    let asked = requests.iter().find(|r| str_field(r, "status") == "open" && str_field(r, "context").contains(&format!("your ask {id}")));
    if let Some(r) = asked {
        let _ = write!(out, "<p class=\"sub\">You asked {} what to do, {}.</p>", who(str_field(r, "to")), when(r));
    } else if answers.contains(&"file") && who(from) == free_text(from) && from != "an agent" {
        let _ = write!(out, "<button type=\"button\" data-decide=\"ask\" data-to=\"{}\">Ask {} what to do</button>", esc(from), who(from));
    }
    out.push_str("</div>");
}

fn draw_option_grant(o: &Value) -> String {
    let Some(g) = o.get("authorize").and_then(Value::as_object) else {
        return String::new();
    };
    let kind = g.get("kind").and_then(Value::as_str).unwrap_or("settings");
    let action = g.get("action").and_then(Value::as_str).unwrap_or("");
    let key = g.get("key").and_then(Value::as_str).unwrap_or("");
    let val = match g.get("value") {
        None => String::new(),
        Some(Value::String(s)) => format!(" {s}"),
        Some(other) => format!(" {other}"),
    };
    let text = format!("authorize {kind} {action} {key}{val}");
    format!("<p class=\"sub\"><code>{}</code></p>", free_text(&text))
}

fn draw_request(req: &Value, answers: &[&str], zone: &Zone, now: i64, out: &mut String) {
    let live = str_field(req, "status") == "open";
    push_card_head(out, req, str_field(req, "title"), "You asked", str_field(req, "to"), "", CardClock { zone, now });
    push_story(out, str_field(req, "context"));
    if let Some(a) = req.get("answer").filter(|a| a.is_object()) {
        let _ = write!(out, "<p class=\"reply\"><b>{}</b>, {}: {}</p>", who(str_field(a, "by")), when(a), his_answer(a));
    }
    if live && answers.contains(&"revise") {
        let _ = write!(
            out,
            "<details><summary>Edit this request</summary><label class=\"sub\">What you need <input data-field=\"title\" value=\"{}\" size=\"40\"></label><label class=\"sub\">Why, and what it is for<textarea data-field=\"context\" rows=\"3\">{}</textarea></label><button type=\"button\" data-decide=\"revise\">Save the change</button></details>",
            esc(str_field(req, "title")), esc(str_field(req, "context"))  // an attribute value and a textarea's own text: no <wbr> inside either, it would be typed back into the field
        );
    }
    if live && answers.contains(&"withdraw") {
        let _ = write!(
            out,
            "<label class=\"sub\">Why you are withdrawing it<textarea data-draft name=\"why-{}\" rows=\"2\" autocomplete=\"off\" placeholder=\"Why (kept with the card)\"></textarea></label><button type=\"button\" data-decide=\"withdraw\">Withdraw it</button>",
            esc(str_field(req, "id"))
        );
    }
    out.push_str("</div>");
}

fn not_saved(why: &str) -> String {
    let mut chars = why.chars();
    let first = chars.next().map(|c| c.to_uppercase().collect::<String>()).unwrap_or_default();
    format!("Not saved. {first}{}.", chars.as_str())
}

/// Real `OwnerDoorBackend` + `DomainWrite` wired into `fleetd-front` and `fleetd-console`.
pub struct ConsoleDoorBackend {
    decisions: Arc<DecisionStore>,
    chat: crate::chat::ChatPage,
}

impl ConsoleDoorBackend {
    pub fn new(decisions: Arc<DecisionStore>) -> Self {
        let chat = crate::chat::ChatPage::with_settings_root(
            decisions.chat_dir(),
            decisions.state_root(),
            decisions.global_dir(),
        );
        Self { decisions, chat }
    }

    pub fn with_tasks(mut self, tasks: Arc<fleetd_tasks::Tasks>) -> Self {
        self.chat = self.chat.with_tasks(tasks);
        self
    }

    fn handle_post(&self, path: &str, fields: &Map<String, Value>) -> Option<(u16, Value)> {
        match path {
            "/api/owner/chat" => Some(self.chat.post(fields)),
            "/api/owner/chat/open" => Some(self.chat.open(fields)),
            "/api/owner/chat/read" => Some(self.chat.mark_read(fields)),
            "/api/owner/meld/open" => Some(self.chat.open_meld(fields)),
            "/api/owner/reply" => Some(self.chat.reply(fields)),
            "/api/owner/react" => Some(self.chat.react(fields)),
            "/api/owner/dm" => Some(self.chat.dm(fields)),
            _ => self.decisions.handle_post(path, fields),
        }
    }
}

impl OwnerDoorBackend for ConsoleDoorBackend {
    fn read_api(&self, path: &str, param: &str) -> Result<Value, (u16, String)> {
        match path {
            "/api/decisions" => Ok(self.decisions.web_queue()),
            "/api/owner/posture" => Ok(self.decisions.read_posture()),
            _ => match crate::owner_reads::read_api(&self.decisions, path, param) {
                Some(res) => res,
                None => Err((404, "no such page".into())),
            },
        }
    }

    fn write_api(&self, path: &str, payload: Value) -> BackendOutcome {
        let Some(fields) = payload.as_object() else {
            return BackendOutcome::Refused("the body is a JSON object".into());
        };
        let Some((status, body)) = self.handle_post(path, fields) else {
            return BackendOutcome::NotFound("no such page".into());
        };
        let err_msg = |b: &Value, fb: &str| b.get("error").and_then(Value::as_str).unwrap_or(fb).to_owned();
        match status {
            200 => BackendOutcome::Ok(body),
            409 => BackendOutcome::Conflict(body),
            400 => BackendOutcome::Refused(err_msg(&body, "refused")),
            _ => BackendOutcome::Unknown(err_msg(&body, "unknown")),
        }
    }
}

impl DomainWrite for ConsoleDoorBackend {
    fn write(&self, path: &str, payload: Value) -> Result<WriteOutcome, WriteError> {
        let Some(fields) = payload.as_object() else {
            return Err(WriteError::new(400, "the body is a JSON object", Some("invalid_shape")));
        };
        let Some((status, body)) = self.handle_post(path, fields) else {
            return Err(WriteError::new(404, "no such page", None));
        };
        Ok(WriteOutcome { status, body })
    }
}

fn str_field<'a>(v: &'a Value, key: &str) -> &'a str { v.get(key).and_then(Value::as_str).unwrap_or("") }
fn intent_prefix_dec(v: &Value) -> String {
    match v.get("intent").and_then(Value::as_str) {
        Some("work") | Some("scale") => format!("[{}] ", v.get("intent").and_then(Value::as_str).unwrap_or("")),
        _ => String::new(),
    }
}
/// A field read however the record carries it: a string as itself, a NUMBER as its own digits (the task record's `due`
/// is one: 1797480000), and nothing when there is none. `str_field` gives "" for a number, which is how every row came
/// to read "no date" while 15211 of the 17582 open/active rows carry a numeric due.
fn field_str(v: &Value, key: &str) -> String {
    match v.get(key) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}
fn str_of<'a>(m: &'a Map<String, Value>, key: &str) -> &'a str { m.get(key).and_then(Value::as_str).unwrap_or("") }
fn trim_str(v: Option<&Value>) -> &str { v.and_then(Value::as_str).map(str::trim).unwrap_or("") }
fn collapse_ws(s: &str) -> String { s.split_whitespace().collect::<Vec<_>>().join(" ") }
fn ts_id_key(v: &Value) -> (String, String) { (str_field(v, "ts").to_owned(), str_field(v, "id").to_owned()) }

/// Python's `str(payload.get(key) or "").strip()`: a press's field.
fn field(payload: &Row, key: &str) -> String { sk(payload, key).trim().to_owned() }
fn err_json(status: u16, msg: impl Into<String>) -> (u16, Value) { (status, json!({"error": msg.into()})) }
fn err_code(status: u16, msg: impl Into<String>, code: &str) -> (u16, Value) { (status, json!({"error": msg.into(), "code": code})) }
fn same_ok(rid: &str, line: String) -> (u16, Value) { (200, json!({"ok": true, "id": rid, "said": line})) }
fn status_ok(rid: &str, row: &Row, problem: Option<String>) -> (u16, Value) {
    answered(json!({"ok": true, "id": rid, "status": row.get("status")}), problem)
}

fn req_id(payload: &Row) -> Result<String, (u16, Value)> {
    let rid = field(payload, "id");
    if rid.is_empty() { Err(err_json(400, "id is required")) } else { Ok(rid) }
}

fn card_refusal(why: Refused) -> (u16, Value) {
    err_json(if matches!(why, Refused::Unavailable(_)) { 503 } else { 400 }, why.text())
}

fn answered(mut out: Value, problem: Option<String>) -> (u16, Value) {
    if let Some(problem) = problem {
        out["warning"] = Value::String(problem);
    }
    (200, out)
}

fn parse_rev(raw: Option<&Value>) -> Result<Option<i64>, String> {
    let text = match raw {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::Bool(_)) => None,
        Some(Value::String(s)) => Some(s.trim().to_owned()),
        Some(other) => Some(other.to_string()),
    };
    text.filter(|t| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|t| t.parse::<i64>().ok())
        .map(Some)
        .ok_or_else(|| format!("rev must be the card's revision number, not {}", pyrepr(raw)))
}

fn now_ts() -> String {
    UtcTimestamp::now()
        .map(UtcTimestamp::format_utc_seconds)
        .unwrap_or_else(|| "1970-01-01T00:00:00Z".to_owned())
}

fn fp_hash(input: &str) -> String {
    let digest = sha256(&[input.as_bytes()]);
    hex_encode(&digest[..8])
}

#[cfg(test)]
mod stamp_tests {
    use super::*;

    #[test]
    fn what_is_due_soonest_stands_on_top() {
        let mk = |id: &str, due: Value| json!({"id": id, "title": format!("the {id} ask"), "asker": "lead", "status": "open", "due": due, "ts": "2026-12-16T00:00:00Z"});
        let now = UtcTimestamp::now().unwrap().as_unix_f64() as i64;
        // Late (two days ago), due today, due tomorrow, and one with no date at all.
        let rows = vec![
            mk("task/late", json!(now - 2 * 86_400)),
            mk("task/today", json!(now + 3 * 3600)),
            mk("task/tomorrow", json!(now + 86_400)),
            mk("task/nodue", Value::Null),
        ];
        let Value::Object(facts) = json!({"decisions": {"entries": rows}, "asks": []}) else { unreachable!() };
        let html = draw_on_you(&PageData::ready(Vec::new(), facts));
        let at = |id: &str| html.find(id).unwrap_or_else(|| panic!("{id} is not on the page: {html}"));
        let order = [at("task/late"), at("task/today"), at("task/tomorrow"), at("task/nodue")];
        assert!(order.windows(2).all(|w| w[0] < w[1]), "late, then due soonest, then no date: {order:?} — {html}");
        // A row that is late reads "late", and stands above a row that is not.
        assert!(html.contains("late, was "), "a late row says it was late: {html}");
    }

    /// Every row of the page says how long ago it was written; none prints the raw UTC instant.
    #[test]
    fn each_row_on_the_page_says_how_long_ago_it_was_written() {
        let ts = UtcTimestamp::from_unix_parts(UtcTimestamp::now().unwrap().unix_parts().0 - 3 * 86_400 - 60, 0).unwrap().format_utc_seconds();
        let row = json!({"id": "a", "title": "t", "asker": "lead", "to": "lead", "source": "lead", "status": "open", "ts": ts});
        let Value::Object(facts) = json!({"decisions": {"entries": [row], "requests": [row], "closed": [row]}, "asks": [row]}) else { unreachable!() };
        let html = draw_on_you(&PageData::ready(Vec::new(), facts));
        assert_eq!(html.matches("3 days ago").count(), 4, "{html}");
        assert!(!html.contains(&ts), "{html}");
    }
}

#[cfg(test)]
mod free_text_tests {
    use super::*;

    /// 120 characters of path in an ask at 1024 px: a long token in free text must offer breaks after "/" and "_" and
    /// before ".", inside long tokens only, and copied text must read back with no extra character. Plain words are
    /// untouched.
    #[test]
    fn a_long_path_in_an_ask_breaks_at_its_separators_and_copies_back_whole() {
        let long = "/srv/node-a/var/lib/project-p/builds/release-2026-12-16/crates/console/src/decisions.rs_checked";
        assert!(long.chars().count() > 64, "the fixture is long: {}", long.chars().count());
        let ask = format!("please read {long} and tell me");
        let row = json!({"id": "a", "title": "t", "ask": ask, "asker": "lead", "to": "lead", "source": "lead", "status": "open", "needs": long, "ts": "2026-12-16 00:00:00 UTC"});
        let Value::Object(facts) = json!({"decisions": {"entries": [], "requests": [], "closed": []}, "asks": [row]}) else { unreachable!() };
        let html = draw_on_you(&PageData::ready(Vec::new(), facts));
        // the path is broken, not left to the browser's break-word
        assert!(html.contains("srv/<wbr>node-a"), "a break after /: {html}");
        assert!(html.contains("_<wbr>checked") || html.contains("<wbr>_checked"), "a break at _: {html}");
        assert!(html.contains("<wbr>."), "a break before .: {html}");
        // plain words never get a break inside them
        assert!(html.contains("please read "), "{html}");
        assert!(!html.contains("pl<wbr>"), "{html}");
        // copied text holds no extra character: strip tags and entities, the words are all there
        let text = html.replace("<wbr>", "").replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&#39;", "'").replace("&amp;", "&");
        assert!(text.contains(&ask), "the ask reads back whole");
        assert!(text.contains(long), "the path reads back whole");
    }

    /// A card's context, a closed row's because, a card's option consequence and the ask's source are prose too, and
    /// each is a place a long path arrives (a seat's worktree, a lane name). Each one offers a break at its separators.
    #[test]
    fn every_free_text_field_on_the_page_breaks_a_long_path() {
        let long = "/srv/node-a/var/lib/project-p/builds/release-2026-12-16/crates/console/src/decisions.rs";
        let open = json!({"id": "d1", "title": "t", "asker": "seat-x", "status": "open", "ts": "2026-12-16 00:00:00 UTC",
            "context": format!("the build wrote {long}"), "options": [{"key": "k1", "label": "keep it", "consequence": format!("keeps {long}")}]});
        let closed = json!({"id": "d2", "title": "t2", "status": "done", "ts": "2026-12-16 00:00:00 UTC", "because": format!("it read {long}")});
        let ask = json!({"id": "a1", "ask": "read it", "source": format!("seat-x {long}"), "status": "open", "needs": "n", "ts": "2026-12-16 00:00:00 UTC"});
        let Value::Object(facts) = json!({"decisions": {"entries": [open], "requests": [], "closed": [closed]}, "asks": [ask]}) else { unreachable!() };
        let html = draw_on_you(&PageData::ready(Vec::new(), facts));
        // one break per field: context, consequence, because, source
        assert_eq!(html.matches("srv/<wbr>node-a").count(), 4, "{html}");
    }
}

#[cfg(test)]
mod owner_asks_tests {
    use super::*;
    use std::io::Write;

    /// A made-up owner name, so a name typed into the code again shows red: the section must read the owner's name from
    /// the store's own field, never hardcode it.
    const OWNER_NAME: &str = "quinn";
    /// The label these tests set of their own, so a label literal typed into the code again shows red: the code reads
    /// `console.owner_ask_label` from the settings, never a hardcoded label.
    const TEST_LABEL: &str = "test-ask";

    /// A fresh estate: `<root>/_global` as the fleet global dir, `<root>/chat`.
    fn store() -> DecisionStore {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();
        let root = std::env::temp_dir().join(format!("fleet-onyou-owner-asks-{}-{nanos}", std::process::id()));
        fs::create_dir_all(root.join("_global")).unwrap();
        fs::create_dir_all(root.join("chat")).unwrap();
        DecisionStore::new(root.join("_global"), root.join("chat"), root)
    }

    fn write_words(global: &Path, rows: &[Value]) {
        let path = global.join(".state").join("owner-words.jsonl");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut f = fs::File::create(&path).unwrap();
        for row in rows {
            writeln!(f, "{row}").unwrap();
        }
    }

    /// A task row in the real shape: `title`, `state`, `owner`, `due`, `labels`, and a `next` that may quote the owner's
    /// own words (the passage the section looks for in the owner's record). The record's rows carry message ids and a
    /// `text`, never a task id, so the words are found by the quoted passage, not by id.
    fn owner_task_with_next(id: &str, due: &str, label: &str, next: &str) -> Value {
        json!({"id": id, "kind": "task", "state": "open", "owner": "seat-x", "title": format!("the {id} ask"),
            "labels": [label], "due": due, "next": next})
    }

    /// A record row in the REAL shape: a chat message the owner typed (the `owner_words` timer appends these), carrying
    /// a message `id`, a `text`, and an `at` — never a task id, never a title.
    fn record_row(id: &str, text: &str, at: &str) -> Value {
        json!({"id": id, "session": "sess-1", "seat": "fleet-main-qwen-2", "speaker": "owner", "text": text, "at": at})
    }

    /// The settings carry the label the code reads: default, then the installation's own override.
    #[test]
    fn the_owner_ask_label_is_a_setting_not_a_literal() {
        let default = ConsoleSettings::default();
        assert_eq!(default.owner_ask_label, "owner-ask", "the default label");
        let mut map = Map::new();
        map.insert("console.owner_ask_label".to_owned(), Value::String("seat-ask".to_owned()));
        let mut overridden = ConsoleSettings::default();
        overridden.apply_overrides(&map);
        assert_eq!(overridden.owner_ask_label, "seat-ask", "the setting is read, the code holds no label literal");
    }

    #[test]
    fn a_row_with_a_numeric_due_draws_a_time_not_no_date() {
        let zone = Zone::load(Path::new("/usr/share/zoneinfo"), "America/Los_Angeles").unwrap();
        let now = UtcTimestamp::now().unwrap().as_unix_f64() as i64;
        // A due a day ahead, as a NUMBER: the task record's own form (1797480000, not "1797480000").
        let ahead = json!({"id": "task/23991", "due": now + 86_400});
        let when = by_when(&ahead, &zone, now);
        assert_ne!(when, "no date", "a numeric due reads a time, not \"no date\": {when}");
        assert!(when.contains("am") || when.contains("pm"), "the time reads as a friendly hour: {when}");
        // A due yesterday, as a number: late, and it says so.
        let late = json!({"id": "task/23992", "due": now - 2 * 86_400});
        let when = by_when(&late, &zone, now);
        assert!(when.starts_with("late, was "), "a past due says it was late: {when}");
        // An RFC 3339 stamp still reads, unchanged.
        let stamp = json!({"id": "task/23993", "due": "2026-12-20T00:00:00Z"});
        assert_ne!(by_when(&stamp, &zone, now), "no date", "an RFC 3339 due still reads a time");
        // A row with no due at all is the only one that says "no date".
        assert_eq!(by_when(&json!({"id": "task/23994"}), &zone, now), "no date");
    }

    /// His words are the headline, and the time beside them is his own clock ("Tue 5:39pm"), never the raw instant.
    #[test]
    fn his_words_are_the_headline_with_the_time_beside_them() {
        let zone = Zone::load(Path::new("/usr/share/zoneinfo"), "America/Los_Angeles").unwrap();
        let stamp = "2026-12-16T01:39:41.134Z";
        let now = UtcTimestamp::parse_rfc3339("2026-12-18T12:00:00Z").unwrap().as_unix_f64() as i64;
        let rendered = owner_when(stamp, &zone, now);
        assert_eq!(rendered, "Tue 5:39pm", "the words' stamp reads in the owner's clock: {rendered}");
        // The instant's own marks are gone: no zone designator, no fraction, no year, no 24-hour hour.
        assert!(!rendered.contains('Z') && !rendered.contains(".134") && !rendered.contains("2026") && !rendered.contains("01:39"),
            "no raw instant beside his words: {rendered}");
        // A stamp today reads "today", not a weekday: the owner does not do UTC math.
        let today = UtcTimestamp::parse_rfc3339("2026-12-18T20:00:00Z").unwrap().as_unix_f64() as i64;
        assert_eq!(owner_when("2026-12-18T20:00:00Z", &zone, today), "today 12:00pm");
    }

    /// The section reads the records, never a list typed by hand: the task ids come from the rows carrying the
    /// owner-ask label, the owner's words are the passage the row's own `next` quotes of him, found in the owner's
    /// record (`quote_check.record_file`) by containment — his proven words, shown with the record's own `at` — and each
    /// ask carries its own title, state, owner, by-when and link. A row without the label is not one of the owner's asks.
    #[test]
    fn the_section_reads_the_owner_asks_from_the_records() {
        let st = store();
        let global = st.global_dir().to_path_buf();
        // The record is the owner's own words as chat messages (message ids, a text, an at — never a task id).
        write_words(&global, &[record_row("msg-1", "ship it, quinn", "2026-12-16T00:00:00Z")]);
        // The task's `next` quotes the passage; the record row's text contains it, so it is his proven words.
        let rows = vec![
            owner_task_with_next("task/7", "2026-12-20T00:00:00Z", TEST_LABEL, r#"he said "ship it, quinn" and meant it"#),
            json!({"id": "task/8", "kind": "task", "state": "open", "labels": []}),
        ];
        let st = st.with_tasks(Arc::new(move || Ok(rows.clone())) as TaskRows);
        let settings = ConsoleSettings { owner_ask_label: TEST_LABEL.into(), ..Default::default() };
        let (asks, why) = st.read_owner_asks(&settings);
        assert!(why.is_none(), "the records read: {why:?}");
        let asks = asks.as_array().unwrap();
        assert_eq!(asks.len(), 1, "only the labelled row is an owner ask: {asks:?}");
        let a = &asks[0];
        assert_eq!(str_field(a, "id"), "task/7");
        let words = a.get("words").and_then(Value::as_object).unwrap();
        assert_eq!(words.get("text").and_then(Value::as_str).unwrap_or(""), "ship it, quinn", "the owner's words are the passage quoted in the row's own next");
        assert_eq!(words.get("found").and_then(Value::as_bool), Some(true), "the passage is found in the record: his proven words");
        assert_eq!(words.get("at").and_then(Value::as_str).unwrap_or(""), "2026-12-16T00:00:00Z", "the record's own at");
        assert_eq!(str_field(a, "title"), "the task/7 ask", "the title is the task's own, never empty");
        assert_eq!(str_field(a, "state"), "open", "state from the task row");
        assert_eq!(str_field(a, "owner"), "seat-x", "owner from the task row");
        assert_eq!(str_field(a, "due"), "2026-12-20T00:00:00Z", "by-when from the task row");
        assert_eq!(str_field(a, "link"), "/work#task/7", "the link to the task");
    }

    /// Whose move it is: a row whose own words say the owner must act reads "waiting on you since <when>" and "late
    /// since <when>" and stands above an agent-active row, which reads neither.
    #[test]
    fn an_ask_waiting_on_the_owner_says_so_and_stands_first() {
        let mut st = store();
        st.owner_name = OWNER_NAME.into();
        write_words(st.global_dir(), &[]);
        let st = st;
        let waiting = json!({"id": "task/5", "kind": "task", "state": "active", "owner": "seat-x", "title": "the film ask",
            "labels": [TEST_LABEL], "due": 1_795_000_000_i64, "created": 1_790_000_000_i64,
            "label_update": {"added": [TEST_LABEL], "at": 1_790_100_000_i64},
            "next": "an agent step from before", "clock_move": {"because": "waits on quinn watching the film and choosing"}});
        let working = json!({"id": "task/9", "kind": "task", "state": "active", "owner": "seat-y", "title": "the bench ask",
            "labels": [TEST_LABEL], "due": 4_102_444_800_i64, "created": 1_790_200_000_i64,
            "next": "seat-y runs the bench", "note": "waits on the build"});
        let rows = vec![working, waiting];
        let st = st.with_tasks(Arc::new(move || Ok(rows.clone())) as TaskRows);
        let settings = ConsoleSettings { owner_ask_label: TEST_LABEL.into(), ..Default::default() };
        let (asks, why) = st.read_owner_asks(&settings);
        assert!(why.is_none(), "{why:?}");
        let Value::Object(facts) = json!({"owner_asks": asks, "owner_name": OWNER_NAME}) else { unreachable!() };
        let html = draw_on_you(&PageData::ready(Vec::new(), facts));
        assert!(html.contains("waiting on you since"), "the owner's own move says so: {html}");
        assert!(html.contains("late since"), "and says since when it is late: {html}");
        assert_eq!(html.matches("waiting on you").count(), 1, "an agent-active row never reads it: {html}");
        let at = |t: &str| html.find(t).unwrap_or_else(|| panic!("{t}: {html}"));
        assert!(at("task/5") < at("task/9"), "the row waiting on him stands above the agent-active one: {html}");
    }

    /// A closed ask leaves within one refresh: the task record is read fresh on every read, so a row no longer open (a
    /// closed task record leaves it out) is absent from the next read, and the section draws none of it.
    #[test]
    fn a_closed_ask_leaves_within_one_refresh() {
        let st = store();
        let global = st.global_dir().to_path_buf();
        write_words(&global, &[record_row("msg-1", "ship it, quinn", "2026-12-16T00:00:00Z")]);
        let settings = ConsoleSettings { owner_ask_label: TEST_LABEL.into(), ..Default::default() };
        let open = vec![owner_task_with_next("task/7", "2026-12-20T00:00:00Z", TEST_LABEL, r#"he said "ship it, quinn""#)];
        let st = st.with_tasks(Arc::new(move || Ok(open.clone())) as TaskRows);
        let (asks, _) = st.read_owner_asks(&settings);
        assert_eq!(asks.as_array().unwrap().len(), 1, "the open ask is drawn");
        // One refresh later the ask is closed: the task record no longer carries it, so the fresh read drops it.
        let closed: Vec<Value> = Vec::new();
        let st = st.with_tasks(Arc::new(move || Ok(closed.clone())) as TaskRows);
        let (asks, why) = st.read_owner_asks(&settings);
        assert!(why.is_none());
        assert!(asks.as_array().unwrap().is_empty(), "a closed ask leaves within one refresh: {asks:?}");
    }

    /// The section draws each ask's own words, state, by-when and link, and a record that did not read says UNKNOWN.
    #[test]
    fn the_drawn_section_shows_the_ask_and_an_unread_record_says_unknown() {
        let ask = json!({"id": "task/7", "title": "the task/7 ask",
            "words": {"text": "ship it, quinn", "at": "2026-12-16T00:00:00Z", "found": true},
            "state": "open", "owner": "seat-x", "due": "2026-12-20T00:00:00Z", "link": "/work#task/7"});
        let Value::Object(facts) = json!({"owner_asks": [ask], "owner_name": OWNER_NAME}) else { unreachable!() };
        let html = draw_on_you(&PageData::ready(Vec::new(), facts));
        assert!(html.contains("What you asked for"), "{html}");
        assert!(html.contains("ship it, quinn"), "the owner's words are drawn: {html}");
        assert!(html.contains("the task/7 ask"), "the task's own title is drawn: {html}");
        assert!(html.contains("/work#task/7"), "the link is drawn: {html}");
        // A passage that says whether the record carries it: one that it does not is marked.
        for (found, marked) in [(true, false), (false, true)] {
            let ask = json!({"id": "task/7", "words": {"text": "an older \"word\"", "at": "", "found": found}});
            let Value::Object(facts) = json!({"owner_asks": [ask]}) else { unreachable!() };
            let html = draw_on_you(&PageData::ready(Vec::new(), facts));
            assert!(html.contains("an older &quot;word&quot;"), "{html}");
            assert_eq!(html.contains("older than what this page reads"), marked, "{html}");
        }
        // A passage the record does not carry: shown marked, never as proven words.
        let marked = json!({"id": "task/9", "title": "the task/9 ask",
            "words": {"text": "an older word", "at": "", "found": false},
            "state": "open", "owner": "seat-x", "due": "2026-12-20T00:00:00Z", "link": "/work#task/9"});
        let Value::Object(facts) = json!({"owner_asks": [marked], "owner_name": OWNER_NAME}) else { unreachable!() };
        let html = draw_on_you(&PageData::ready(Vec::new(), facts));
        assert!(html.contains("an older word"), "the marked passage is drawn: {html}");
        assert!(html.contains("older than what this page reads"), "a passage the record does not carry is marked, never shown as proven words: {html}");
        // A row that quotes no passage: no words line at all.
        let no_words = json!({"id": "task/10", "title": "the task/10 ask", "words": Value::Null,
            "state": "open", "owner": "seat-x", "due": "2026-12-20T00:00:00Z", "link": "/work#task/10"});
        let Value::Object(facts) = json!({"owner_asks": [no_words], "owner_name": OWNER_NAME}) else { unreachable!() };
        let html = draw_on_you(&PageData::ready(Vec::new(), facts));
        assert!(!html.contains("as noted in the task"), "a row with no quote draws no words line: {html}");
        // Many: ten with their words, the proven ones first and newest first, and one fold with the number of the rest.
        let many: Vec<Value> = (1..=126).map(|n| json!({"id": format!("task/{n}"), "title": format!("ask number {n}."), "link": format!("/work#task/{n}"),
            "state": "open", "owner": "seat-x", "due": "", "words": match n {
                3 | 50 => json!({"text": format!("proven {n}"), "at": format!("2026-12-{:02}T00:00:00Z", if n == 3 { 16 } else { 10 }), "found": true}),
                60 => json!({"text": "unproven", "at": "", "found": false}),
                _ => Value::Null,
            }})).collect();
        let Value::Object(facts) = json!({"owner_asks": many}) else { unreachable!() };
        let html = draw_on_you(&PageData::ready(Vec::new(), facts));
        let at = |t: &str| html.find(t).unwrap_or_else(|| panic!("{t}: {html}"));
        assert!(at("proven 3") < at("proven 50") && at("proven 50") < at("ask number 126."), "{html}");
        // The State cell carries its own class so it never breaks inside a word ("activ e"); the count is the ten
        // shown, each with its own nowrap cell.
        assert_eq!(html.matches(r#"<td class="nowrap">open</td>"#).count(), 10, "{html}");
        assert!(html.contains("What you asked for <small>126</small>") && html.contains("The rest of what you asked for <small>116</small>"), "{html}");
        assert!(at("The rest of what") < at("ask number 60.") && html.contains("ask number 1."), "{html}");
        let rest = &html[html.find("The rest of what you asked for").unwrap()..];
        assert!(rest.contains("open"), "a folded row carries its state: {rest}");
        assert!(rest.contains("no date") || rest.contains("am") || rest.contains("pm"), "a folded row carries its date: {rest}");
        assert!(!rest.starts_with(" open>") && !rest.starts_with("> open"), "the fold is closed by default: {rest:.60}");
        // A record that did not read: owner_asks is null, owner_asks_why carries the reason.
        let Value::Object(facts) = json!({"owner_asks": Value::Null, "owner_asks_why": "the record did not read"}) else { unreachable!() };
        let html = draw_on_you(&PageData::ready(Vec::new(), facts));
        assert!(html.contains("UNKNOWN"), "an unread record says UNKNOWN: {html}");
        assert!(html.contains("the record did not read"), "{html}");
    }

    /// A record larger than the read bound still draws the ask. The owner's record grows daily (the live one is past
    /// the 4 MiB bound), so a whole-record read blows the bound and the section shows UNKNOWN — the fault the owner hit.
    /// The cure reads the TAIL bounded by the LIVE `console.decisions_read_bytes`, so a record past the bound still
    /// draws the ask the page needs. This writes a record LARGER than the DEFAULT bound (4 MiB) with a SMALL live bound
    /// (64 KiB) and the wanted record row at the END (within the tail): it must draw, not error. The wanted row's text
    /// CONTAINS the passage the task's own `next` quotes, so it is his proven words. RED before the cure (the
    /// whole-record read uses the default bound and errors past 4 MiB); GREEN after (the tail read bounded by the live
    /// setting draws it, and the live setting — not the default — is what bounds it).
    #[test]
    fn a_record_larger_than_the_bound_still_draws_the_ask() {
        let st = store();
        let global = st.global_dir().to_path_buf();
        // A live bound far below the default, so a reader that uses the default (or the whole record) shows red.
        let settings = ConsoleSettings {
            owner_ask_label: TEST_LABEL.into(),
            decisions_read_bytes: 64 * 1024,
            ..Default::default()
        };
        // The wanted record row at the END — the tail the cure reads. Its text contains the passage the task quotes.
        let wanted = record_row("msg-7", "ship it, quinn", "2026-12-16T00:00:00Z");
        // Fill past the DEFAULT bound (4 MiB) so a whole-record read errors, then the wanted row last.
        let path = global.join(".state").join("owner-words.jsonl");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut f = fs::File::create(&path).unwrap();
        let filler = record_row("msg-filler", &"x".repeat(900), "2026-12-16T00:00:00Z");
        let filler_line = format!("{filler}\n");
        let mut written = 0usize;
        while written < 5 * 1024 * 1024 {
            writeln!(f, "{filler}").unwrap();
            written += filler_line.len();
        }
        writeln!(f, "{wanted}").unwrap();
        drop(f);
        let rows = vec![owner_task_with_next("task/7", "2026-12-20T00:00:00Z", TEST_LABEL, r#"he said "ship it, quinn""#)];
        let st = st.with_tasks(Arc::new(move || Ok(rows.clone())) as TaskRows);
        let (asks, why) = st.read_owner_asks(&settings);
        assert!(why.is_none(), "a record past the bound still draws the ask (tail read bounded by the live setting), it does not error: {why:?}");
        let asks = asks.as_array().unwrap();
        assert_eq!(asks.len(), 1, "the wanted ask is drawn, the filler is not: {asks:?}");
        assert_eq!(str_field(&asks[0], "id"), "task/7");
        let words = asks[0].get("words").and_then(Value::as_object).unwrap();
        assert_eq!(words.get("text").and_then(Value::as_str).unwrap_or(""), "ship it, quinn");
        assert_eq!(words.get("found").and_then(Value::as_bool), Some(true), "the passage is found in the tail: his proven words");
    }
}
