//! Decisions queue, owner posture, `/on-you` page, and live `ConsoleDoorBackend`.
//!
//! The decision cards are gen3 `fleetd/ownerqueue.py`'s `Queue`, whose one copy is fleetd-chat `owner_cards` (the seats'
//! `fleet decide` runs the same arms): this door mints the owner's capability (`By::Owner("web")`, gen3
//! `owner_door("web")`) and answers each `/api/decisions/*` press as gen3 `fleetd/ownerweb.py`'s routes do. Posture mirrors
//! `fleetd/ownerposture.py`, and the page `fleetd/console_pages.py` (`onyou_read` / `onyou_draw`). Every non-test file
//! read and write goes through `fleetd_infra::fs::{open_no_follow, replace_atomic}` or the cards' chain-sealed ledger.

use crate::backing::{PageData, SourceReport};
use crate::door::{BackendOutcome, OwnerDoorBackend};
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
use fleetd_infra::time::UtcTimestamp;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const ASKS_LEDGER: &str = "owner-asks.jsonl";
const NOTICE_FILE: &str = "owner-notice";
const DEFAULT_NOTICE_MAX: usize = 240;
const OWNER: &str = "owner";
/// The door the owner's presses here come through (gen3 `owner_door("web")`).
const WEB: By<'static> = By::Owner("web");

/// File-backed Decisions + Posture service.
#[derive(Clone, Debug)]
pub struct DecisionStore {
    global_dir: PathBuf,
    chat_dir: PathBuf,
    state_root: PathBuf,
    owner_name: String,
    /// The owner's decision cards (fleetd-chat owner_cards), folded on read under one lock across this door's threads.
    cards: Arc<Mutex<Cards>>,
    notice_max: usize,
    max_bytes: usize,
    rest_door: Option<Door<fleetd_seats::atrest::Press>>,
    /// The owner's resume, relaunch and launch presses run through it (gen3 ownerweb.py `seat_verb`).
    seat_verb: Option<Door<crate::live::OwnerVerb>>,
    ops: crate::live::Bound,
}

/// The seat domain's rest door a Rest press runs after its record is written (gen3 ownerweb.py `seat_domain` ->
/// atrest.py `quiet`), bound by the front; None when this door has no seat domain bound.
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
            cards: Arc::new(Mutex::new(cards)), global_dir, chat_dir, state_root, owner_name,
            notice_max: DEFAULT_NOTICE_MAX, max_bytes: ConsoleSettings::default().decisions_read_bytes,
            rest_door: None, seat_verb: None, ops: crate::live::Bound::default(),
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
    pub(crate) fn global_dir(&self) -> &Path { &self.global_dir }
    pub(crate) fn chat_dir(&self) -> &Path { &self.chat_dir }
    pub(crate) fn state_root(&self) -> &Path { &self.state_root }
    pub(crate) fn max_bytes(&self) -> usize { self.max_bytes }
    pub fn owner_name(&self) -> &str { &self.owner_name }
    fn cards_path(&self) -> PathBuf { self.global_dir.join(DECISIONS_LEDGER) }
    fn asks_path(&self) -> PathBuf { self.global_dir.join(ASKS_LEDGER) }

    /// The last row per id of the asks ledger, streamed line-by-line within `console.decisions_read_bytes`.
    fn read_jsonl_latest(&self, path: &Path) -> Result<BTreeMap<String, Value>, String> {
        use std::io::BufRead;
        let (p, ledger_max, line_max) = (path.display(), self.max_bytes, self.max_bytes.min(256 * 1024));
        let file = match open_no_follow(path, OpenOptions::new().read(true), true) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
            Err(e) => return Err(format!("cannot open {p}: {e}")),
        };
        if !file.metadata().map_err(|e| format!("cannot stat {p}: {e}"))?.is_file() {
            return Err(format!("{p} is not a regular file"));
        }
        let (mut rdr, mut latest, mut line, mut total, mut idx) =
            (io::BufReader::new(file.take(ledger_max as u64 + 1)), BTreeMap::new(), Vec::new(), 0usize, 0usize);
        loop {
            line.clear();
            let n = (&mut rdr).take(line_max as u64 + 1).read_until(b'\n', &mut line)
                .map_err(|e| format!("cannot read {p}: {e}"))?;
            if n == 0 { break; }
            total = total.saturating_add(n);
            if total > ledger_max { return Err(format!("{p} exceeds {ledger_max} byte limit")); }
            idx += 1;
            if line.len() > line_max { return Err(format!("{p} line {idx} exceeds {line_max} byte limit")); }
            if line.iter().all(|b| b.is_ascii_whitespace()) { continue; }
            let row: Value = serde_json::from_slice(&line).map_err(|e| format!("{p} line {idx} invalid JSON: {e}"))?;
            let Some(obj) = row.as_object() else { continue };
            if let Some(id) = obj.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                latest.insert(id.to_owned(), row);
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

    /// `GET /api/decisions` — gen3 `Queue.web_queue()`, within `console.decisions_read_bytes`.
    pub fn web_queue(&self) -> Value {
        self.cards().web_queue(&self.chat())
    }

    /// Dispatch any of the 7 `/api/decisions/*` routes or `/api/owner/posture` (gen3 ownerweb `WRITES`).
    pub fn handle_post(&self, path: &str, payload: &Map<String, Value>) -> Option<(u16, Value)> {
        match path {
            "/api/decisions/verdict" => Some(self.verdict_route(payload)),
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

    /// gen3 ownerweb `verdict_route`: his ruling, then its delivery in the same press.
    fn verdict_route(&self, payload: &Row) -> (u16, Value) {
        let (rid, choice) = (field(payload, "id"), field(payload, "choice"));
        if rid.is_empty() || choice.is_empty() { return err_json(400, "id and choice are required"); }
        let rev = match parse_rev(payload.get("rev")) { Ok(r) => r, Err(why) => return err_json(400, why) };
        let chat = self.chat();
        let mut cards = self.cards();
        let row = match cards.decide(&rid, &choice, &sk(payload, "comment"), WEB, rev) {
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

    /// gen3 ownerweb `deliver_route`: send his ruling again (re-entrant; a standing DM is not re-sent).
    fn deliver_route(&self, payload: &Row) -> (u16, Value) {
        let rid = match req_id(payload) { Ok(id) => id, Err(resp) => return resp };
        match self.cards().deliver(&self.chat(), &rid) {
            Err(why) => card_refusal(why),
            Ok((row, _)) => (200, json!({"ok": true, "id": rid, "status": row.get("status"), "delivered_ref": sk(&row, "delivered_ref")})),
        }
    }

    /// gen3 ownerweb `comment_route`: his "not yet", which closes nothing.
    fn comment_route(&self, payload: &Row) -> (u16, Value) {
        let (rid, text) = (field(payload, "id"), field(payload, "text"));
        if rid.is_empty() || text.is_empty() { return err_json(400, "id and text are required"); }
        match self.cards().comment(&self.chat(), &rid, &text, WEB) {
            Err(Refused::Withdrawn(why)) => err_code(409, why, "withdrawn"),
            Err(why) => card_refusal(why),
            Ok((row, problem)) => status_ok(&rid, &row, problem),
        }
    }

    /// gen3 ownerweb `file_route`: his own request card to a seat; its options are the request's own (yes/no).
    fn file_route(&self, payload: &Row) -> (u16, Value) {
        match self.cards().file_request(&self.chat(), &sk(payload, "title"), &sk(payload, "context"), None, &sk(payload, "to"), WEB, Vec::new()) {
            Err(why) => err_json(400, why),
            Ok((row, problem)) => answered(json!({"ok": true, "id": row.get("id"), "title": row.get("title"), "to": sk(&row, "to"), "status": row.get("status")}), problem),
        }
    }

    /// gen3 ownerweb `revise_request_route`: his edit of a request he filed, the next rev with the card's own options.
    fn revise_request_route(&self, payload: &Row) -> (u16, Value) {
        let rid = match req_id(payload) { Ok(id) => id, Err(resp) => return resp };
        let rev = match parse_rev(payload.get("rev")) { Ok(r) => r, Err(why) => return err_json(400, why) };
        let mut cards = self.cards();
        if let Err(why) = cards.book.read() { return err_json(503, format!("decision ledger unavailable: {why}")); }
        let Some(existing) = cards.book.rows.get(&rid) else {
            return err_json(400, format!("no such decision card: {rid} (fleet decide list)"));
        };
        let options = existing.get("options").and_then(Value::as_array).cloned().unwrap_or_default();
        // The console holds no push door (gen5 seam: the push/claim seam is duty 8's, not the console's); the card is
        // recorded unclaimed and the retry pass owns the claim for a card whose push did not leave.
        match cards.revise(&self.chat(), &rid, &sk(payload, "context"), options, &sk(payload, "title"), rev, WEB, None) {
            Err(Refused::Same(line)) => same_ok(&rid, line),
            Err(why) => card_refusal(why),
            Ok((row, problem)) => answered(json!({"ok": true, "id": rid, "rev": row.get("rev"), "status": row.get("status")}), problem),
        }
    }

    /// gen3 ownerweb `withdraw_route`: his withdrawal of a request he filed, recorded, and the seat it asked is told.
    fn withdraw_route(&self, payload: &Row) -> (u16, Value) {
        let rid = match req_id(payload) { Ok(id) => id, Err(resp) => return resp };
        match self.cards().withdraw(&self.chat(), &rid, &sk(payload, "because"), WEB) {
            Err(Refused::Same(line)) => same_ok(&rid, line),
            Err(why) => card_refusal(why),
            Ok((row, problem)) => status_ok(&rid, &row, problem),
        }
    }

    /// gen3 ownerweb `dismiss_route`: his dismissal of a seat's open card, recorded, and the asking seat is told.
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

    /// `GET /api/owner/posture` — exact gen3 `ownerposture.web_model()` shape.
    pub fn read_posture(&self) -> Value {
        json!({ "away": self.read_away(), "notice": self.read_notice(), "notice_max": self.notice_max })
    }

    /// gen3 ownernotice.read_away over the one reader (fleetd_chat::owneraway): the flag's presence, who declared it,
    /// through which door, since when.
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

    /// `away.prompt_door_prefix`, the door a typed `/away` is recorded under (gen3 key; its catalog is the posture's).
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

    /// `POST /api/owner/posture` — exact gen3 `ownerposture.press()` semantics.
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

    /// gen3 ownerposture.declare(door=web), through the one writer: published by link into a private chat dir.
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
        // gen3 ownerposture's notice write: through _private_parent, the away flag's bar (this uid's directory, 0700).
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

    /// Build `PageData` for `/on-you` (matching gen3 `onyou_read`).
    pub fn read_on_you(&self, settings: &ConsoleSettings) -> PageData {
        let queue = self.web_queue();
        let mut reports = Vec::new();
        let (decisions, decisions_why) = if queue.get("unavailable").and_then(Value::as_bool) == Some(true) {
            let why = queue.get("why").and_then(Value::as_str).unwrap_or("unknown").to_owned();
            reports.push(SourceReport::unknown("owner decision ledger", &self.cards_path(), true, &why));
            (Value::Null, Value::String(why))
        } else {
            reports.push(SourceReport::ready("owner decision ledger", &self.cards_path(), true, 0));
            (queue, Value::Null)
        };
        let (asks, asks_why) = match self.read_jsonl_latest(&self.asks_path()) {
            Ok(asks) => {
                reports.push(SourceReport::ready("owner ask ledger", &self.asks_path(), true, 0));
                let mut open: Vec<Value> = asks.into_values()
                    .filter(|r| str_field(r, "status") != "reported")
                    .map(|r| json!({
                        "id": str_field(&r, "id"), "ts": str_field(&r, "ts"), "ask": str_field(&r, "ask"),
                        "source": str_field(&r, "source"), "needs": r.get("needs").cloned().unwrap_or(Value::Null),
                        "status": str_field(&r, "status"), "done_ref": r.get("done_ref").cloned().unwrap_or(Value::Null),
                    })).collect();
                open.sort_by_key(ts_id_key);
                (Value::Array(open), Value::Null)
            }
            Err(why) => {
                reports.push(SourceReport::unknown("owner ask ledger", &self.asks_path(), true, &why));
                (Value::Null, Value::String(why))
            }
        };
        let mut answers: Vec<Value> = DECIDE_ROUTES.iter()
            .filter(|r| settings.write_routes.contains(**r))
            .filter_map(|r| r.rsplit('/').next())
            .map(|k| Value::String(k.to_owned())).collect();
        answers.sort_by(|a, b| a.as_str().cmp(&b.as_str()));
        let Value::Object(facts) = json!({
            "decisions": decisions, "decisions_why": decisions_why, "asks": asks, "asks_why": asks_why,
            "posture": self.read_posture(), "write": !answers.is_empty(), "answers": answers,
        }) else { unreachable!("json object") };
        PageData::ready(reports, facts)
    }
}

/// Free text for a page, escaped, with break opportunities inside long tokens only (gate 8, 12-16): after "/" and
/// "_" and before ".", so a long path or name wraps at its separators instead of between letters. It composes the two
/// helpers already doing this job (pages_b1::code_path for "/", pages_ops_supply::break_identities for "@"/"_"/"."),
/// and adds nothing to the text: a <wbr> is a zero-width tag, and every other character is escaped as esc does.
/// A token shorter than `LONG` is never broken, so plain words and short numbers stay untouched; `LONG` is 32 because
/// below it a token already fits any console column (the escaped form of a 25-character payload is 37 and would
/// otherwise be split).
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

/// Render `/on-you` HTML matching gen3 `console_pages.py:onyou_draw`.
pub fn draw_on_you(data: &PageData) -> String {
    let mut out = String::from(
        "<h1>On you <small>decisions and asks that wait on you, and the requests you filed</small></h1>",
    );
    let cards = data.facts.get("decisions").and_then(Value::as_object);
    let asks = data.facts.get("asks").and_then(Value::as_array);
    let write = data.facts.get("write").and_then(Value::as_bool).unwrap_or(false);
    let answers: Vec<&str> = if write {
        data.facts.get("answers").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect()
    } else { Vec::new() };
    if cards.is_none() { push_unknown_warn(&mut out, &data.facts, "decisions_why", "decision fold unread"); }
    if asks.is_none() { push_unknown_warn(&mut out, &data.facts, "asks_why", "ask fold unread"); }
    let count_of = |k: &str| cards.and_then(|c| c.get("counts")).and_then(|c| c[k].as_u64()).unwrap_or(0);
    let (open_n, undel_n, asked_n) = (count_of("open"), count_of("undelivered"), count_of("asked"));
    let list_of = |k: &str| cards.and_then(|c| c.get(k)).and_then(Value::as_array);
    let (entries, requests, closed) = (list_of("entries"), list_of("requests"), list_of("closed"));
    let pl = |n: u64| if n == 1 { "" } else { "s" };
    let summary = if cards.is_none() || asks.is_none() {
        "The queues could not be read.".to_owned()
    } else if entries.is_none_or(Vec::is_empty) && asks.is_none_or(Vec::is_empty) && asked_n == 0 {
        "Nothing is waiting on you.".to_owned()
    } else {
        let ask_n = asks.map_or(0, Vec::len) as u64;
        let mut s = format!("{open_n} decision{} waiting on you, {ask_n} ask{} for something only you can give", pl(open_n), pl(ask_n));
        if undel_n > 0 { let _ = write!(s, ", {undel_n} answered whose delivery is not confirmed"); }
        if asked_n > 0 { let _ = write!(s, ", {asked_n} request{} out with a seat", pl(asked_n)); }
        s.push('.');
        s
    };
    let _ = write!(out, "<p class=\"stats\"><b>{}</b></p>", free_text(&summary));
    if !answers.is_empty() {
        out.push_str("<p class=\"sub\">Answer a card here, and file, edit or withdraw a request to a seat.</p><p id=\"said\" class=\"said\" role=\"status\"></p>");
    }
    out.push_str("<h2>Decisions</h2>");
    push_cards(&mut out, entries, "No decision cards.", |c, o| draw_card(c, &answers, o));
    if let Some(list) = closed.filter(|v| !v.is_empty()) {
        out.push_str("<h3>Closed recently <small>a recorded state, never removed</small></h3><ul>");
        for c in list {
            let _ = write!(out, "<li>{} <span class=\"sub\">{}, {}: {}</span></li>",
                free_text(str_field(c, "title")), esc(str_field(c, "status")), esc(&when(c)), free_text(str_field(c, "because")));
        }
        out.push_str("</ul>");
    }
    if let Some(list) = asks.filter(|v| !v.is_empty()) {
        out.push_str("<h2>Asks</h2><table class=\"cols\"><tr><th>What they need</th><th>Only you can give</th><th>State</th></tr>");
        for r in list {
            let state = if str_field(r, "status") == "done" { "done, waiting to tell you" } else { "waiting on you" };
            let _ = write!(out, "<tr><td>{}<p class=\"sub\">from {}, {}</p></td><td>{}</td><td>{state}</td></tr>",
                free_text(str_field(r, "ask")), free_text(str_field(r, "source")), esc(&when(r)), free_text(str_field(r, "needs")));
        }
        out.push_str("</table><p class=\"sub\"><a href=\"/work\">Who has what, on Work</a></p>");
    }
    out.push_str("<h2>Requests you filed</h2>");
    if answers.contains(&"file") {
        out.push_str(
            "<div class=\"node card\" id=\"file-card\"><h3>File a request card</h3>\
             <label class=\"sub\">To seat <input id=\"file-to\" size=\"14\" autocomplete=\"off\" placeholder=\"seat name\"></label>\
             <label class=\"sub\">What you need <input id=\"file-title\" size=\"48\" autocomplete=\"off\" placeholder=\"the ask, in one line\"></label>\
             <label class=\"sub\">Why, and what it is for<textarea id=\"file-context\" rows=\"2\" placeholder=\"the context it answers in\"></textarea></label>\
             <button type=\"button\" data-decide=\"file\">File the request</button></div>",
        );
    }
    push_cards(&mut out, requests, "No request cards filed.", |r, o| draw_request(r, &answers, o));
    out
}

fn push_cards(out: &mut String, list: Option<&Vec<Value>>, empty: &str, draw: impl Fn(&Value, &mut String)) {
    if let Some(items) = list.filter(|v| !v.is_empty()) {
        out.push_str("<div class=\"cards\">");
        for item in items { draw(item, out); }
        out.push_str("</div>");
    } else {
        let _ = write!(out, "<p class=\"sub\">{empty}</p>");
    }
}

fn push_unknown_warn(out: &mut String, facts: &Map<String, Value>, key: &str, fallback: &str) {
    let why = facts.get(key).and_then(Value::as_str).unwrap_or(fallback);
    let _ = write!(out, "<p class=\"notice warn\">UNKNOWN: {}</p>", free_text(why));
}

/// When a row was written, as an age ("5m ago"), not the raw RFC 3339 UTC instant. A stamp that does not read stays as it is.
fn when(item: &Value) -> String {
    let ts = str_field(item, "ts");
    UtcTimestamp::parse_rfc3339(ts).map_or_else(|| ts.to_owned(), |t| {
        let now = UtcTimestamp::now().map_or(t.as_unix_f64(), UtcTimestamp::as_unix_f64);
        format!("{} ago", crate::render::ago_words((now - t.as_unix_f64()).max(0.0) as i64))
    })
}

fn push_card_head(out: &mut String, item: &Value, by_label: &str, by_key: &str) {
    let rev = item.get("rev").and_then(Value::as_u64).unwrap_or(1);
    let _ = write!(
        out,
        "<div class=\"node card\" data-id=\"{}\" data-rev=\"{rev}\"><h3>{}</h3><p class=\"sub\">{by_label} {}, {}</p><div class=\"ctx\">{}</div>",
        esc(str_field(item, "id")), free_text(str_field(item, "title")), free_text(str_field(item, by_key)),
        esc(&when(item)), free_text(str_field(item, "context"))
    );
}

fn draw_card(card: &Value, answers: &[&str], out: &mut String) {
    let id = str_field(card, "id");
    let status = str_field(card, "status");
    let live = status == "open" && answers.contains(&"verdict");
    push_card_head(out, card, "asked by", "asker");
    if let Some(opts) = card.get("options").and_then(Value::as_array).filter(|v| !v.is_empty()) {
        out.push_str("<ul>");
        for o in opts {
            let (label, cons) = (free_text(str_field(o, "label")), free_text(str_field(o, "consequence")));
            let rec = if o.get("recommended").and_then(Value::as_bool) == Some(true) {
                " <span class=\"pill ok\">recommended</span>"
            } else {
                ""
            };
            if live {
                let _ = write!(
                    out, "<li><button type=\"button\" data-decide=\"verdict\" data-choice=\"{}\" title=\"{cons}\">{label}</button>{rec}<p class=\"sub\">{cons}</p></li>",
                    esc(str_field(o, "key"))
                );
            } else {
                let _ = write!(out, "<li><b>{label}</b>{rec}<p class=\"sub\">{cons}</p></li>");
            }
        }
        out.push_str("</ul>");
    }
    if status == "open" && answers.contains(&"comment") {
        let _ = write!(
            out,
            "<label class=\"sub\">Comment<textarea data-draft name=\"comment-{}\" rows=\"2\" autocomplete=\"off\" placeholder=\"Not yet, tell me more\"></textarea></label><button type=\"button\" data-decide=\"comment\">Comment only</button>",
            esc(id)
        );
    } else if (status == "decided" || card.get("dm_lost") == Some(&Value::Bool(true))) && answers.contains(&"deliver") {
        out.push_str("<button type=\"button\" data-decide=\"deliver\">Send it again</button>");
    }
    if status == "open" && answers.contains(&"dismiss") {
        out.push_str("<button type=\"button\" data-decide=\"dismiss\">Dismiss it</button>");
    }
    out.push_str("</div>");
}

fn draw_request(req: &Value, answers: &[&str], out: &mut String) {
    let live = str_field(req, "status") == "open";
    push_card_head(out, req, "you asked", "to");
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

/// gen3 ownerposture.press's refusal: "Not saved. " and the writer's reason, its first letter raised, closed by a period.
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

    fn handle_post(&self, path: &str, fields: &Map<String, Value>) -> Option<(u16, Value)> {
        match path {
            "/api/owner/chat" => Some(self.chat.post(fields)),
            "/api/owner/chat/read" => Some(self.chat.mark_read(fields)),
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

/// A press that wrote: its answer, with the advisory problem (a DM that did not reach) as gen3's `warning`.
fn answered(mut out: Value, problem: Option<String>) -> (u16, Value) {
    if let Some(problem) = problem {
        out["warning"] = Value::String(problem);
    }
    (200, out)
}

/// gen3 ownerweb `parse_rev`: absent is a page from before revisions, which could only have drawn rev 1; anything else is
/// its decimal digits (`str(raw).strip().isdecimal()`), a boolean never.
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

    /// Every row of the page says how long ago it was written; none prints the raw UTC instant.
    #[test]
    fn each_row_on_the_page_says_how_long_ago_it_was_written() {
        let ts = UtcTimestamp::from_unix_parts(UtcTimestamp::now().unwrap().unix_parts().0 - 3 * 86_400 - 60, 0).unwrap().format_utc_seconds();
        let row = json!({"id": "a", "title": "t", "asker": "lead", "to": "lead", "source": "lead", "status": "open", "ts": ts});
        let Value::Object(facts) = json!({"decisions": {"entries": [row], "requests": [row], "closed": [row]}, "asks": [row]}) else { unreachable!() };
        let html = draw_on_you(&PageData::ready(Vec::new(), facts));
        assert_eq!(html.matches("3d ago").count(), 4, "{html}");
        assert!(!html.contains(&ts), "{html}");
    }
}

#[cfg(test)]
mod free_text_tests {
    use super::*;

    /// 120 characters of path in an ask at 1024 px (gate 8, task row 12-16): a long token in free text must offer
    /// breaks after "/" and "_" and before ".", inside long tokens only, and copied text must read back with no extra
    /// character. Plain words are untouched.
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

    /// Gate 8, 12-16, second walk: the ask row was not the only free text on /on-you. A card's context, a closed
    /// row's because, a card's option consequence and the ask's source are prose too, and each is a place a long path
    /// arrives (a seat's worktree, a lane name). Each one offers a break at its separators.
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
