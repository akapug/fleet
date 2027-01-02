
use crate::host::{Effect, Fault, RuleAnswer, RuleVerdict};
use fleetd_chat::boundary::RoomStamps;
use fleetd_chat::render::{self, Index, Row, Verifier, ID_SHOWN};
use fleetd_chat::store::{dm_room, seat_key, ChatStore, DM_PREFIX};
use fleetd_chat::{cursor, delivery};
use fleetd_infra::wait::{Signal, Waiter};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

/// The hosted rule this seam answers for.
pub const RULE: &str = "chat-delivery";
/// The rule's deferral prefix.
const PREFIX: &str = "not_moved:chat-delivery.";
pub const NATIVE_REASONS: &[&str] = &["chat-dir", "discharge", "heads", "helper", "key", "owed", "ripe", "rest", "seat", "stale", "unpublished"];
/// `chat_delivery.SNAPSHOT_VERSION`.
pub const SNAPSHOT_VERSION: i64 = 1;
/// `chat_delivery.SEAT_TTL_S`.
pub const SEAT_TTL_S: f64 = 120.0;
/// `chat_delivery.QUIET_TTL_S`.
pub const QUIET_TTL_S: f64 = fleetd_chat::boundary::QUIET_TTL_S;
/// `chat_delivery.SETTLES_KEPT`: latest boundary passes retained in the entry's `settles` ring.
pub const SETTLES_KEPT: usize = 8;
pub const HELPER_COMMENT_MAX_CHARS: usize = 1500;
/// Effect op advancing a headless helper's delivered task-row comment cursor once its answer settles.
pub const HELPER_ROW_SEEN_OP: &str = "helper_row_comments_seen";
const HELPER_ROW_CACHE_MAX: usize = 256;

/// One boundary as the pass reads it.
pub struct BoundaryAsk<'a> {
    pub seat: &'a str,
    /// The conversation's chat session (`seat.chat_session`), or none.
    pub session: Option<&'a str>,
    /// The caller's working directory, whose project room is the seat's primary room.
    pub cwd: Option<&'a str>,
    /// A subagent's boundary.
    pub sidechain: bool,
    pub helper_to: Option<&'a str>,
    /// The seat's rest record stands.
    pub resting: bool,
    /// Pre-pass room-log stamps from [`heads_snapshot`] for quiet proof verification.
    pub stamps: Option<&'a RoomStamps>,
    pub owner_opened: bool,
}

/// What the pass did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BoundaryOutcome {
    Said(String),
    Quiet,
    Defer(&'static str),
}

/// One pass: its outcome, the seen file its beat touches, the moves owed once the answer is final, and any quiet deadline.
#[derive(Debug, Clone, PartialEq)]
pub struct BoundaryPass {
    pub outcome: BoundaryOutcome,
    pub seen: PathBuf,
    pub moves: Vec<Value>,
    pub quiet_until: Option<f64>,
}

/// The chat duty's tool-boundary delivery, as the hooks engine calls it.
pub trait ChatBoundary: Send + Sync {
    /// The chat store the pass reads, the `chat_dir` the entry and the `chatdelivery.entry` fact name.
    fn chat_dir(&self) -> &Path;
    /// The state/global root backing the chat store (keys, settings, rooms map); defaults to the hooks engine's `global_dir`.
    fn state_root(&self) -> Option<&Path> {
        None
    }
    /// The seat's seen file (the beat).
    fn seen(&self, seat: &str) -> PathBuf;
    /// `boundary.deliver` for one deferred boundary: reads and stages, writes no cursor.
    fn pass(&self, ask: &BoundaryAsk<'_>) -> BoundaryPass;
    /// Run the moves a pass staged, once the answer they belong to is final.
    fn spend(&self, moves: &[Value]) -> Result<(), String>;
    fn notify_idle(&self, _seat: &str) {}
}

/// The seam as the engine holds it.
#[derive(Clone)]
pub struct ChatSeam(pub Arc<dyn ChatBoundary>);

impl std::fmt::Debug for ChatSeam {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ChatSeam({})", self.0.chat_dir().display())
    }
}

/// The call as the seam needs it: the seat it resolved, the harness and chat sessions, and the rule's reads.
pub struct Boundary<'a> {
    pub seat: Option<&'a str>,
    pub harness: Option<&'a str>,
    pub session: Option<&'a str>,
    pub cwd: Option<&'a str>,
    pub sidechain: bool,
    pub key_file: Option<&'a str>,
    /// The rest record's stat sig (`chatdelivery.rest`); Err: it could not be read. Only the entry's change detector:
    /// a record on disk is not a rest (an ended one stays there).
    pub rest: Result<Option<String>, ()>,
    /// The call's `tool_use_id` (or None), stamped into the entry's `settles` ring.
    pub tool_use_id: Option<&'a str>,
    pub held: bool,
    pub global_dir: &'a Path,
    pub now: f64,
    /// The hook call's payload (`tool_name`, `tool_input`, `tool_response`) for `boundary.discharge`.
    pub payload: Option<&'a Map<String, Value>>,
    pub helper_agent: Option<&'a str>,
    pub helper_to: Option<&'a str>,
    pub tasks: Option<&'a Arc<fleetd_tasks::Tasks>>,
    pub owner_opened: bool,
}

/// `publish.entry_path`: `<global>/.state/rulehost/chat-delivery/<sha256(harness)[:32]>.json`.
pub fn entry_path(global_dir: &Path, harness: &str) -> PathBuf {
    let key = fleetd_infra::crypto::sha256_hex(harness.as_bytes());
    global_dir.join(".state").join("rulehost").join("chat-delivery").join(format!("{}.json", &key[..32]))
}

/// One rule's answer as it arrives: the chat-delivery rule's deferral answered with the pass, and the entry's publish
/// added only when a deferral was resolved (a quiet fast-path abstain keeps its existing fresh entry untouched).
pub fn answer(seam: &ChatSeam, call: &Boundary<'_>, answer: &mut RuleAnswer) {
    if answer.id != RULE { return; }
    let (mut resolved, mut quiet) = (false, None::<(String, f64)>);
    let mut helper_to_row_said = false;
    if let RuleVerdict::CannotDecide { why, fault: Fault::Rule } = &answer.verdict {
        if let (Some(_), Some(seat)) = (why.strip_prefix(PREFIX).filter(|r| NATIVE_REASONS.contains(r)), call.seat.filter(|s| !s.is_empty())) {
            let resting = call.held || call.rest.is_err();
            // Capture room-log heads BEFORE discharge and pass so any concurrent write invalidates the next boundary,
            // including under a whole rest so `chat_delivery.ts` `restingQuiet` can take the quiet fast path.
            let before = (!call.sidechain).then(|| heads_snapshot(seam.0.chat_dir())).flatten();
            let discharged = if !resting && !call.sidechain {
                match (call.session.filter(|s| !s.is_empty()), call.payload) {
                    (Some(session), Some(payload)) => discharge(seam, call.global_dir, payload, seat, session, call.cwd),
                    _ => false,
                }
            } else {
                false
            };
            let pass = seam.0.pass(&BoundaryAsk {
                seat,
                session: call.session,
                cwd: call.cwd,
                sidechain: call.sidechain,
                helper_to: call.helper_to,
                resting,
                stamps: before.as_ref().map(|(_, s)| s.as_ref()),
                owner_opened: call.owner_opened,
            });
            // A resting seat's boundary touches no seen file (`chat_delivery.ts` `restingQuiet`).
            let mut effects = Vec::new();
            if !resting {
                effects.push(Effect { op: "touch_seen".into(), args: json!({ "path": pass.seen.to_string_lossy() }) });
            }
            if !pass.moves.is_empty() {
                effects.push(Effect { op: "chat_delivery_spend".into(), args: json!({ "moves": pass.moves }) });
            }
            match pass.outcome {
                BoundaryOutcome::Said(text) => {
                    answer.verdict = RuleVerdict::Note { text };
                    answer.effects = effects;
                    resolved = true;
                    if call.sidechain {
                        helper_to_row_said = true;
                    }
                }
                BoundaryOutcome::Quiet => {
                    answer.verdict = RuleVerdict::Abstain;
                    answer.effects = effects;
                    resolved = true;
                    if !call.sidechain && !discharged && pass.moves.is_empty() {
                        if let (Some((h, _)), Some(u)) = (before, pass.quiet_until) {
                            quiet = Some((h, u));
                        }
                    }
                }
                BoundaryOutcome::Defer(cause) => {
                    answer.verdict = RuleVerdict::CannotDecide { why: format!("{why}.{cause}"), fault: Fault::Rule };
                }
            }
        }
    } else if matches!(answer.verdict, RuleVerdict::Abstain) {
        let resting = call.held || call.rest.is_err();
        if !resting && !call.sidechain {
            if let (Some(seat), Some(session), Some(payload)) = (
                call.seat.filter(|s| !s.is_empty()),
                call.session.filter(|s| !s.is_empty()),
                call.payload,
            ) {
                discharge(seam, call.global_dir, payload, seat, session, call.cwd);
            }
        }
    }
    if resolved && !matches!(answer.verdict, RuleVerdict::CannotDecide { .. }) {
        if let Some(effect) = publish(seam, call, quiet.as_ref().map(|(h, u)| (h.as_str(), *u))) {
            answer.effects.push(effect);
        }
    }
    if !matches!(answer.verdict, RuleVerdict::CannotDecide { .. } | RuleVerdict::Refuse { .. }) {
        if !helper_to_row_said {
            if let Some((note, effect)) = helper_dm_row(seam.0.state_root(), call) {
                match &mut answer.verdict {
                    RuleVerdict::Note { text: existing } => {
                        existing.push_str("\n\n");
                        existing.push_str(&note);
                    }
                    _ => answer.verdict = RuleVerdict::Note { text: note },
                }
                answer.effects.push(effect);
            }
        }
        if let Some((note, effect)) = helper_row_comments(call) {
            if let Some(text) = note {
                match &mut answer.verdict {
                    RuleVerdict::Note { text: existing } => {
                        existing.push_str("\n\n");
                        existing.push_str(&text);
                    }
                    _ => answer.verdict = RuleVerdict::Note { text },
                }
            }
            answer.effects.push(effect);
        }
    }
}

pub fn before_tool(seam: &ChatSeam, call: &Boundary<'_>) -> (Option<String>, Vec<Effect>) {
    let mut said = RuleAnswer {
        id: RULE.into(),
        verdict: RuleVerdict::CannotDecide { why: format!("{PREFIX}owed"), fault: Fault::Rule },
        effects: Vec::new(),
    };
    answer(seam, call, &mut said);
    match said.verdict {
        RuleVerdict::Note { text } => (Some(text), said.effects),
        _ => (None, said.effects),
    }
}


#[derive(Clone, Debug)]
struct HelperRowCursor {
    watermark: f64,
    seen: BTreeSet<String>,
}

#[derive(Default)]
struct HelperRowCache {
    entries: HashMap<PathBuf, HelperRowCursor>,
    order: VecDeque<PathBuf>,
}

impl HelperRowCache {
    fn get(&self, path: &Path) -> Option<HelperRowCursor> {
        self.entries.get(path).cloned()
    }

    fn put(&mut self, path: PathBuf, cursor: HelperRowCursor) {
        if !self.entries.contains_key(&path) {
            while self.order.len() >= HELPER_ROW_CACHE_MAX {
                if let Some(old) = self.order.pop_front() {
                    self.entries.remove(&old);
                }
            }
            self.order.push_back(path.clone());
        }
        self.entries.insert(path, cursor);
    }
}

fn helper_row_cache() -> &'static Mutex<HelperRowCache> {
    static CACHE: OnceLock<Mutex<HelperRowCache>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

/// Cursor file for one headless helper session's delivered task-row comments.
pub fn helper_row_seen_path(global_dir: &Path, session: &str, helper_agent: &str, row_id: &str) -> PathBuf {
    let key = fleetd_infra::crypto::sha256_hex(format!("{session}\0{helper_agent}\0{row_id}").as_bytes());
    global_dir
        .join(".state")
        .join("rulehost")
        .join("helper-row-comments")
        .join(format!("{}.json", &key[..32]))
}

fn load_helper_cursor(path: &Path) -> Option<HelperRowCursor> {
    if let Some(held) = helper_row_cache().lock().unwrap_or_else(|e| e.into_inner()).get(path) {
        return Some(held);
    }
    let raw = fleetd_infra::fs::read_regular(path).ok()?;
    let doc: Value = serde_json::from_slice(&raw).ok()?;
    let watermark = doc.get("watermark").and_then(Value::as_f64).filter(|t| t.is_finite())?;
    let seen: BTreeSet<String> = doc
        .get("seen")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())
        .unwrap_or_default();
    let cur = HelperRowCursor { watermark, seen };
    helper_row_cache().lock().unwrap_or_else(|e| e.into_inner()).put(path.to_path_buf(), cur.clone());
    Some(cur)
}

/// Identifies one headless helper session's task-row comment cursor under `<global>/.state/rulehost/helper-row-comments`.
pub(crate) struct HelperRowKey<'a> {
    pub(crate) session: &'a str,
    pub(crate) helper_agent: &'a str,
    pub(crate) row_id: &'a str,
}

fn helper_row_seen_effect(
    key: HelperRowKey<'_>,
    watermark: f64,
    seen: &BTreeSet<String>,
    only_if_absent: bool,
) -> Effect {
    Effect {
        op: HELPER_ROW_SEEN_OP.into(),
        args: json!({
            "session": key.session,
            "helper_agent": key.helper_agent,
            "row_id": key.row_id,
            "watermark": watermark,
            "seen": seen.iter().collect::<Vec<_>>(),
            "only_if_absent": only_if_absent,
        }),
    }
}

/// Persist and cache a headless helper's delivered task-row comment cursor once its answer settles.
pub(crate) fn commit_helper_row_seen(
    global_dir: &Path,
    key: HelperRowKey<'_>,
    watermark: f64,
    seen: Vec<String>,
    only_if_absent: bool,
    file_mode: u32,
) -> Result<(), String> {
    if !watermark.is_finite() {
        return Err("helper_row_comments_seen: non-finite watermark".into());
    }
    if key.session.is_empty() || key.helper_agent.is_empty() || key.row_id.is_empty() {
        return Err("helper_row_comments_seen: session, helper_agent, and row_id must be non-empty".into());
    }
    let path = helper_row_seen_path(global_dir, key.session, key.helper_agent, key.row_id);
    let next = {
        let mut cache = helper_row_cache().lock().unwrap_or_else(|e| e.into_inner());
        let existing = cache.get(&path).or_else(|| {
            let raw = fleetd_infra::fs::read_regular(&path).ok()?;
            let doc: Value = serde_json::from_slice(&raw).ok()?;
            let wm = doc.get("watermark").and_then(Value::as_f64).filter(|t| t.is_finite())?;
            let s: BTreeSet<String> = doc
                .get("seen")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())
                .unwrap_or_default();
            Some(HelperRowCursor { watermark: wm, seen: s })
        });
        if only_if_absent && existing.is_some() {
            if let Some(cur) = existing {
                cache.put(path, cur);
            }
            return Ok(());
        }
        let merged = match existing {
            Some(cur) if cur.watermark > watermark => cur,
            Some(mut cur) if cur.watermark == watermark => {
                cur.seen.extend(seen);
                cur
            }
            _ => HelperRowCursor { watermark, seen: seen.into_iter().collect() },
        };
        cache.put(path.clone(), merged.clone());
        merged
    };
    let doc = json!({
        "v": 1,
        "watermark": next.watermark,
        "seen": next.seen.iter().collect::<Vec<_>>(),
    });
    let bytes = serde_json::to_vec(&doc).map_err(|e| e.to_string())?;
    crate::settle::atomic_write_no_sync(&path, &bytes, file_mode).map_err(|e| e.to_string())
}

fn is_private_row(row: &Map<String, Value>) -> bool {
    row.get("private").is_some_and(|v| render::truthy(Some(v)))
        || row.get("visibility").and_then(Value::as_str).is_some_and(|s| s.eq_ignore_ascii_case("private"))
        || row.get("scope").and_then(Value::as_str).is_some_and(|s| s.eq_ignore_ascii_case("private"))
}

fn comment_at(c: &Map<String, Value>) -> Option<f64> {
    let parse = |v: &Value| {
        v.as_f64()
            .filter(|t| t.is_finite())
            .or_else(|| v.as_str().and_then(fleetd_tasks::clock::parse_stamp))
    };
    c.get("at").and_then(parse).or_else(|| c.get("ts").and_then(parse))
}

fn comment_by_self(c: &Map<String, Value>, helper_agent: &str) -> bool {
    let eq = |v: Option<&Value>| {
        v.and_then(Value::as_str)
            .map(str::trim)
            .is_some_and(|s| s.eq_ignore_ascii_case(helper_agent))
    };
    eq(c.get("helper")) || eq(c.get("by"))
}

fn comment_fingerprint(by: &str, text: &str) -> String {
    fleetd_infra::crypto::sha256_hex(format!("{by}\0{text}").as_bytes())[..16].to_owned()
}

fn comments_at_or_after(row: &Map<String, Value>, helper_agent: &str, at: f64) -> BTreeSet<String> {
    if is_private_row(row) {
        return BTreeSet::new();
    }
    row.get("comments")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .filter(|c| !is_private_row(c) && !comment_by_self(c, helper_agent))
        .filter_map(|c| {
            let ts = comment_at(c)?;
            if ts < at {
                return None;
            }
            let text = c.get("text").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())?;
            let by = c.get("by").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).unwrap_or("unknown");
            Some(comment_fingerprint(by, text))
        })
        .collect()
}

fn format_helper_comments(row_id: &str, body: &str) -> String {
    if body.chars().count() <= HELPER_COMMENT_MAX_CHARS {
        return body.to_owned();
    }
    let suffix = format!("... [truncated; full row: fab task show {row_id}]");
    let keep = HELPER_COMMENT_MAX_CHARS.saturating_sub(suffix.chars().count());
    let head: String = body.chars().take(keep).collect();
    format!("{head}{suffix}")
}

pub fn seed_helper_row_start(
    global_dir: &Path,
    session: &str,
    seat: &str,
    helper_agent: &str,
    tasks: Option<&Arc<fleetd_tasks::Tasks>>,
    now: f64,
) -> Option<Effect> {
    if session.is_empty() || seat.is_empty() || helper_agent.is_empty() || !now.is_finite() {
        return None;
    }
    let row_id = fleetd_seats::duty::helper_row(helper_agent, seat)?;
    let path = helper_row_seen_path(global_dir, session, helper_agent, &row_id);
    let seen = tasks
        .and_then(|t| t.row_nonblocking(&row_id).ok().flatten())
        .map(|row| comments_at_or_after(&row, helper_agent, now))
        .unwrap_or_default();
    let cur = HelperRowCursor { watermark: now, seen: seen.clone() };
    let mut cache = helper_row_cache().lock().unwrap_or_else(|e| e.into_inner());
    if cache.get(&path).is_none() {
        cache.put(path, cur);
    }
    drop(cache);
    Some(helper_row_seen_effect(HelperRowKey { session, helper_agent, row_id: &row_id }, now, &seen, true))
}

pub fn helper_dm_row(state_root: Option<&std::path::Path>, call: &Boundary<'_>) -> Option<(String, Effect)> {
    let helper_agent = call.helper_agent.map(str::trim).filter(|s| !s.is_empty())?;
    let helper_to = call.helper_to.map(str::trim).filter(|s| !s.is_empty())?;
    // The address is typed from the label a read printed: the full id or its short form (`render::helper_sender_label`).
    let short = render::helper_short_id(call.seat?, helper_agent);
    if !helper_to.eq_ignore_ascii_case(helper_agent) && !helper_to.eq_ignore_ascii_case(&short) {
        return None;
    }
    let seat = call.seat?;
    let session = call.harness.or(call.session)?;
    let row_id = format!("chat-dm/{}", seat_key(seat));
    let path = state_root?.join("chat").join("dm").join(format!("{}.jsonl", seat_key(seat)));
    let bytes = fleetd_infra::filecache::read_bounded(&path, 1 << 24).ok()?;
    let cursor_path = helper_row_seen_path(call.global_dir, session, helper_agent, &row_id);
    let seen: BTreeSet<String> = load_helper_cursor(&cursor_path).map(|c| c.seen).unwrap_or_default();
    // Each new row: (real id, sender label, words). The fingerprint is only for the seen set, never printed.
    let mut picked: Vec<(String, String, String)> = Vec::new();
    let mut picked_fps: BTreeSet<String> = BTreeSet::new();
    for line in bytes.split(|b| *b == b'\n') {
        if line.is_empty() { continue; }
        let Ok(row) = serde_json::from_slice::<Map<String, Value>>(line) else { continue };
        let Some(rid) = row.get("id").and_then(Value::as_str) else { continue };
        if !row.get("helper_to").and_then(Value::as_str).is_some_and(|h| h.eq_ignore_ascii_case(helper_agent) || h.eq_ignore_ascii_case(&short)) {
            continue;
        }
        let text = row.get("text").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).unwrap_or("");
        let sender = render::helper_sender_label(&row).unwrap_or_else(|| row.get("from").and_then(Value::as_str).unwrap_or("?").to_string());
        let key = rid.to_string();
        if seen.contains(&key) || picked_fps.contains(&key) {
            continue;
        }
        picked_fps.insert(key);
        picked.push((rid.to_string(), sender, text.to_string()));
    }
    if picked.is_empty() {
        return None;
    }
    let mut all = seen;
    all.extend(picked_fps.iter().cloned());
    const DM_WORDS_MAX_CHARS: usize = 500;
    let body: Vec<String> = picked.iter().map(|(rid, sender, text)| {
        if text.chars().count() <= DM_WORDS_MAX_CHARS {
            format!("a row from {sender} reaches you: {text} (id {rid})")
        } else {
            let head: String = text.chars().take(DM_WORDS_MAX_CHARS).collect();
            format!("a row from {sender} reaches you: {head}... fleet chat read --id {rid} --full")
        }
    }).collect();
    let text = body.join("\n");
    Some((text, helper_row_seen_effect(HelperRowKey { session, helper_agent, row_id: &row_id }, call.now, &all, false)))
}

pub fn helper_row_comments(call: &Boundary<'_>) -> Option<(Option<String>, Effect)> {
    let helper_agent = call.helper_agent.map(str::trim).filter(|s| !s.is_empty())?;
    if call
        .payload
        .and_then(|p| p.get("agent_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .is_some_and(|a| !a.eq_ignore_ascii_case(helper_agent))
    {
        return None;
    }
    let seat = call.seat.filter(|s| !s.is_empty())?;
    let session = call
        .harness
        .filter(|s| !s.is_empty())
        .or_else(|| call.session.filter(|s| !s.is_empty()))?;
    let row_id = fleetd_seats::duty::helper_row(helper_agent, seat)?;
    let tasks = call.tasks?;
    let row = tasks.row_nonblocking(&row_id).ok().flatten()?;
    if is_private_row(&row) {
        return None;
    }
    let path = helper_row_seen_path(call.global_dir, session, helper_agent, &row_id);
    let Some(cursor) = load_helper_cursor(&path) else {
        if !call.now.is_finite() {
            return None;
        }
        let seed_seen = comments_at_or_after(&row, helper_agent, call.now);
        return Some((None, helper_row_seen_effect(HelperRowKey { session, helper_agent, row_id: &row_id }, call.now, &seed_seen, true)));
    };
    let mut picked: Vec<(f64, String, String, String)> = Vec::new();
    for c in row
        .get("comments")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
    {
        if is_private_row(c) || comment_by_self(c, helper_agent) {
            continue;
        }
        let Some(text) = c.get("text").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        let Some(at) = comment_at(c) else { continue };
        let by = c
            .get("by")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("unknown");
        let fp = comment_fingerprint(by, text);
        if at > cursor.watermark || (at == cursor.watermark && !cursor.seen.contains(&fp)) {
            picked.push((at, by.to_owned(), text.to_owned(), fp));
        }
    }
    if picked.is_empty() {
        return None;
    }
    let mut new_watermark = cursor.watermark;
    let mut new_seen = cursor.seen;
    for (at, _, _, fp) in &picked {
        if *at > new_watermark {
            new_watermark = *at;
            new_seen.clear();
            new_seen.insert(fp.clone());
        } else if *at == new_watermark {
            new_seen.insert(fp.clone());
        }
    }
    let body = picked
        .iter()
        .map(|(_, by, text, _)| format!("[fleet row {row_id}] new comment by {by}: {text}"))
        .collect::<Vec<_>>()
        .join("\n");
    let rendered = format_helper_comments(&row_id, &body);
    Some((Some(rendered), helper_row_seen_effect(HelperRowKey { session, helper_agent, row_id: &row_id }, new_watermark, &new_seen, false)))
}

/// `chat_delivery.publish`: the conversation's entry, as an after effect. None where Python publishes nothing: no
/// harness id, no seat, a rest record that could not be read.
fn publish(seam: &ChatSeam, call: &Boundary<'_>, quiet: Option<(&str, f64)>) -> Option<Effect> {
    let harness = call.harness.filter(|s| !s.is_empty())?;
    let seat = call.seat.filter(|s| !s.is_empty())?;
    let rest = call.rest.clone().ok()?;
    let quiet_val = match quiet {
        Some((h, u)) if u > call.now => json!({ "heads": h, "valid_until": u.min(call.now + QUIET_TTL_S) }),
        _ => Value::Null,
    };
    let entry = json!({
        "v": SNAPSHOT_VERSION,
        "harness": harness,
        "seat": seat,
        "session": call.session.filter(|s| !s.is_empty()),
        "key_file": call.key_file,
        "native_joined": false,
        "chat_dir": seam.0.chat_dir().to_string_lossy(),
        "held": call.held,
        "rest": rest,
        "seen": seam.0.seen(seat).to_string_lossy(),
        "published_at": call.now,
        "seat_until": call.now + SEAT_TTL_S,
        "quiet": quiet_val,
        "settles": [[call.tool_use_id.unwrap_or(""), call.now]],
    });
    let path = entry_path(call.global_dir, harness);
    Some(Effect {
        op: "chat_delivery_publish".into(),
        args: json!({ "path": path.to_string_lossy(), "entry": entry }),
    })
}


fn room_name_ok_parts(is_dm: bool, stem: &[u8]) -> bool {
    let total = if is_dm { 3 + stem.len() } else { stem.len() };
    !stem.is_empty()
        // The lane kept with a person has his key past the cap (`text::slug`).
        && (total <= 60 || is_dm && std::str::from_utf8(stem).is_ok_and(|s| fleetd_chat::store::slug(&format!("dm-{s}")).len() == total))
        && (is_dm || stem.first() != Some(&b'-'))
        && stem.last() != Some(&b'-')
        && stem.iter().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
}

fn entry_key(is_dm: bool, name: &[u8]) -> Vec<u8> {
    let sub: &[u8] = if is_dm { b"dm/" } else { b"" };
    let mut key = Vec::with_capacity(2 + sub.len() + name.len());
    key.extend_from_slice(b"F ");
    key.extend_from_slice(sub);
    key.extend_from_slice(name);
    key
}

fn room_slug(is_dm: bool, stem: &[u8]) -> String {
    if is_dm {
        let mut s = String::with_capacity(3 + stem.len());
        s.push_str("dm-");
        s.push_str(&String::from_utf8_lossy(stem));
        s
    } else {
        String::from_utf8_lossy(stem).into_owned()
    }
}

fn format_head_line(key: &[u8], stamp: Option<(u64, u64, u64)>) -> Vec<u8> {
    use std::io::Write as _;
    let mut line = Vec::with_capacity(key.len() + 40);
    line.extend_from_slice(key);
    if let Some((dev, ino, size)) = stamp {
        let _ = writeln!(&mut line, " {dev} {ino} {size}");
    } else {
        line.extend_from_slice(b" -\n");
    }
    line
}

fn digest_entries(entries: &BTreeMap<Vec<u8>, Vec<u8>>, total_line_bytes: usize) -> String {
    let mut buf = Vec::with_capacity(total_line_bytes);
    for line in entries.values() {
        buf.extend_from_slice(line);
    }
    fleetd_infra::crypto::sha256_hex(&buf)
}

struct ScannedHeads {
    digest: String,
    entries: BTreeMap<Vec<u8>, Vec<u8>>,
    total_line_bytes: usize,
    stamps: RoomStamps,
    linked: bool,
}

fn scan_heads_entries(chat_dir: &Path) -> Option<ScannedHeads> {
    let (mut linked, mut entries, mut total_line_bytes, mut stamps) =
        (false, BTreeMap::<Vec<u8>, Vec<u8>>::new(), 0usize, BTreeMap::new());
    for is_dm in [false, true] {
        let dir = if is_dm { chat_dir.join("dm") } else { chat_dir.to_path_buf() };
        let listing = match fs::read_dir(&dir) {
            Ok(l) => l,
            Err(e) if is_dm && e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return None,
        };
        for item in listing {
            let item = item.ok()?;
            let os_name = item.file_name();
            let raw = os_name.as_bytes();
            let Some(stem) = raw.strip_suffix(b".jsonl") else { continue };
            if !room_name_ok_parts(is_dm, stem) { continue; }
            let key = entry_key(is_dm, raw);
            let room = room_slug(is_dm, stem);
            linked |= item.file_type().map_or(true, |t| t.is_symlink());
            let stamp = fs::metadata(dir.join(&os_name)).ok().map(|st| (st.dev(), st.ino(), st.size()));
            let line = format_head_line(&key, stamp);
            total_line_bytes += line.len();
            stamps.insert(room, stamp);
            entries.insert(key, line);
        }
    }
    let digest = digest_entries(&entries, total_line_bytes);
    Some(ScannedHeads { digest, entries, total_line_bytes, stamps, linked })
}

fn scan_heads(chat_dir: &Path) -> Option<(String, RoomStamps, bool)> {
    scan_heads_entries(chat_dir).map(|s| (s.digest, s.stamps, s.linked))
}

/// Above this many queued single-file signals in one drain, fall back to a full directory scan so `dirty_files` stays bounded.
const MAX_INCREMENTAL_FILES: usize = 64;

struct ChatWatch {
    waiter: Waiter,
    real: PathBuf,
    dir_id: (u64, u64),
    dm: PathBuf,
    dm_id: Option<(u64, u64)>,
    entries: BTreeMap<Vec<u8>, Vec<u8>>,
    total_line_bytes: usize,
    cached: Option<(String, Arc<RoomStamps>)>,
    dirty_full: bool,
    dirty_files: BTreeSet<(bool, Vec<u8>)>,
    broken: bool,
    #[cfg(test)]
    full_scans: usize,
    #[cfg(test)]
    incremental_updates: usize,
}

impl ChatWatch {
    fn open(chat_dir: &Path) -> Option<ChatWatch> {
        let (real, mut waiter) = (fs::canonicalize(chat_dir).ok()?, Waiter::new(8192).ok()?);
        let st = fs::metadata(&real).ok()?;
        waiter.watch_dir(&real).ok()?;
        let dm = real.join("dm");
        let mut w = ChatWatch {
            waiter,
            real,
            dir_id: (st.dev(), st.ino()),
            dm,
            dm_id: None,
            entries: BTreeMap::new(),
            total_line_bytes: 0,
            cached: None,
            dirty_full: true,
            dirty_files: BTreeSet::new(),
            broken: false,
            #[cfg(test)]
            full_scans: 0,
            #[cfg(test)]
            incremental_updates: 0,
        };
        w.watch_dm();
        Some(w)
    }

    fn watch_dm(&mut self) {
        self.waiter.unwatch_dir(&self.dm);
        self.dm_id = fs::metadata(&self.dm)
            .ok()
            .filter(|s| s.is_dir() && self.waiter.watch_dir(&self.dm).is_ok())
            .map(|s| (s.dev(), s.ino()));
    }

    fn mark_full_dirty(&mut self) {
        self.dirty_full = true;
        self.dirty_files.clear();
    }

    fn drain(&mut self, chat_dir: &Path) {
        if fs::metadata(chat_dir).ok().map(|s| (s.dev(), s.ino())) != Some(self.dir_id) {
            self.broken = true;
            return;
        }
        let Ok(signals) = self.waiter.wait(Some(Duration::ZERO)) else {
            self.broken = true;
            return;
        };
        let mut dm_moved = false;
        for sig in &signals {
            match sig {
                Signal::Overflow => {
                    dm_moved = true;
                    self.mark_full_dirty();
                }
                Signal::Dir { dir, name, .. }
                    if (dir == &self.real && name.as_deref() == Some(std::ffi::OsStr::new("dm")))
                        || (dir == &self.dm && !self.waiter.watching(&self.dm)) =>
                {
                    dm_moved = true;
                    self.mark_full_dirty();
                }
                Signal::Dir { dir, name: Some(name_os), .. } => {
                    let raw = name_os.as_bytes();
                    let Some(stem) = raw.strip_suffix(b".jsonl") else { continue };
                    let is_dm = if dir == &self.real {
                        false
                    } else if dir == &self.dm {
                        true
                    } else {
                        self.mark_full_dirty();
                        continue;
                    };
                    if !room_name_ok_parts(is_dm, stem) { continue; }
                    if !self.dirty_full {
                        self.dirty_files.insert((is_dm, raw.to_vec()));
                        if self.dirty_files.len() > MAX_INCREMENTAL_FILES {
                            self.mark_full_dirty();
                        }
                    }
                }
                Signal::Dir { name: None, .. } => {
                    self.mark_full_dirty();
                }
                _ => {}
            }
        }
        if !self.waiter.watching(&self.real) {
            self.broken = true;
            return;
        }
        if dm_moved || fs::metadata(&self.dm).ok().filter(|m| m.is_dir()).map(|m| (m.dev(), m.ino())) != self.dm_id {
            self.mark_full_dirty();
            self.watch_dm();
        }
    }

    fn apply_incremental(&mut self, chat_dir: &Path) -> Option<(String, Arc<RoomStamps>)> {
        let pending = std::mem::take(&mut self.dirty_files);
        let Some((_, mut stamps_arc)) = self.cached.take() else {
            self.mark_full_dirty();
            return self.refresh(chat_dir);
        };
        let stamps = Arc::make_mut(&mut stamps_arc);
        for (is_dm, raw) in pending {
            let Some(stem) = raw.strip_suffix(b".jsonl") else { continue };
            let dir = if is_dm { &self.dm } else { &self.real };
            let key = entry_key(is_dm, &raw);
            let room = room_slug(is_dm, stem);
            let path = dir.join(std::ffi::OsStr::from_bytes(&raw));
            match fs::symlink_metadata(&path) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    if let Some(old) = self.entries.remove(&key) {
                        self.total_line_bytes = self.total_line_bytes.saturating_sub(old.len());
                    }
                    stamps.remove(&room);
                }
                Ok(lmeta) if lmeta.file_type().is_symlink() => {
                    self.entries.clear();
                    self.total_line_bytes = 0;
                    self.mark_full_dirty();
                    return self.refresh(chat_dir);
                }
                Ok(lmeta) => {
                    let stamp = Some((lmeta.dev(), lmeta.ino(), lmeta.size()));
                    let line = format_head_line(&key, stamp);
                    let new_len = line.len();
                    if let Some(old) = self.entries.insert(key, line) {
                        self.total_line_bytes = self.total_line_bytes.saturating_sub(old.len());
                    }
                    self.total_line_bytes += new_len;
                    stamps.insert(room, stamp);
                }
                Err(_) => {
                    let line = format_head_line(&key, None);
                    let new_len = line.len();
                    if let Some(old) = self.entries.insert(key, line) {
                        self.total_line_bytes = self.total_line_bytes.saturating_sub(old.len());
                    }
                    self.total_line_bytes += new_len;
                    stamps.insert(room, None);
                }
            }
        }
        let digest = digest_entries(&self.entries, self.total_line_bytes);
        let snap = (digest, stamps_arc);
        self.cached = Some(snap.clone());
        #[cfg(test)]
        {
            self.incremental_updates += 1;
        }
        Some(snap)
    }

    fn refresh(&mut self, chat_dir: &Path) -> Option<(String, Arc<RoomStamps>)> {
        let scanned = scan_heads_entries(chat_dir)?;
        let snap = (scanned.digest, Arc::new(scanned.stamps));
        self.dirty_files.clear();
        if scanned.linked {
            self.dirty_full = true;
            self.entries.clear();
            self.total_line_bytes = 0;
            self.cached = None;
        } else {
            self.dirty_full = false;
            self.entries = scanned.entries;
            self.total_line_bytes = scanned.total_line_bytes;
            self.cached = Some(snap.clone());
        }
        #[cfg(test)]
        {
            self.full_scans += 1;
        }
        Some(snap)
    }
}

type WatchSlot = Arc<Mutex<ChatWatch>>;
fn watches() -> &'static Mutex<Vec<(PathBuf, WatchSlot)>> {
    static WATCHES: OnceLock<Mutex<Vec<(PathBuf, WatchSlot)>>> = OnceLock::new();
    WATCHES.get_or_init(Default::default)
}

fn forget_watch(chat_dir: &Path) {
    watches().lock().unwrap_or_else(|e| e.into_inner()).retain(|(p, _)| p != chat_dir);
}

fn heads_snapshot(chat_dir: &Path) -> Option<(String, Arc<RoomStamps>)> {
    let slot = {
        let mut all = watches().lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, s)) = all.iter().find(|(p, _)| p == chat_dir) {
            Some(Arc::clone(s))
        } else if let Some(w) = ChatWatch::open(chat_dir) {
            let s = Arc::new(Mutex::new(w));
            if all.len() >= 16 {
                all.remove(0);
            }
            all.push((chat_dir.to_path_buf(), Arc::clone(&s)));
            Some(s)
        } else {
            None
        }
    };
    let Some(slot) = slot else {
        return scan_heads(chat_dir).map(|(h, s, _)| (h, Arc::new(s)));
    };
    let mut w = slot.lock().unwrap_or_else(|e| e.into_inner());
    w.drain(chat_dir);
    if w.broken {
        drop(w);
        forget_watch(chat_dir);
        return scan_heads(chat_dir).map(|(h, s, _)| (h, Arc::new(s)));
    }
    if !w.dirty_full && w.dirty_files.is_empty() {
        if let Some(held) = w.cached.as_ref() {
            return Some(held.clone());
        }
    }
    if !w.dirty_full && !w.dirty_files.is_empty() && w.cached.is_some() {
        return w.apply_incremental(chat_dir);
    }
    w.refresh(chat_dir)
}

pub fn heads(chat_dir: &Path) -> Option<String> {
    heads_snapshot(chat_dir).map(|(h, _)| h)
}


const PUNCT: &str = ";&|<>()";
const SPACE: &str = " \t\r\n";
const HIDDEN: &[&str] = &[
    "<persisted-output>", "</persisted-output>", "<truncated-output>", "</truncated-output>",
    "Output too large (", "Full output saved to: ", "(output truncated", "exceeds maximum allowed tokens",
];

fn shlex_words(s: &str) -> Option<Vec<String>> {
    let cs: Vec<char> = s.chars().collect();
    let (mut out, mut i) = (Vec::new(), 0);
    while i < cs.len() {
        if SPACE.contains(cs[i]) { i += 1; continue; }
        if PUNCT.contains(cs[i]) {
            let j = (i..cs.len()).find(|&j| !PUNCT.contains(cs[j])).unwrap_or(cs.len());
            out.push(cs[i..j].iter().collect());
            i = j;
            continue;
        }
        let mut word = String::new();
        while i < cs.len() && !SPACE.contains(cs[i]) && !PUNCT.contains(cs[i]) {
            match cs[i] {
                '\'' => {
                    let end = (i + 1..cs.len()).find(|&j| cs[j] == '\'')?;
                    word.extend(&cs[i + 1..end]);
                    i = end + 1;
                }
                '"' => {
                    i += 1;
                    let mut closed = false;
                    while i < cs.len() {
                        if cs[i] == '"' { closed = true; i += 1; break; }
                        if cs[i] == '\\' && i + 1 < cs.len() && matches!(cs[i + 1], '"' | '\\') {
                            word.push(cs[i + 1]); i += 2; continue;
                        }
                        word.push(cs[i]); i += 1;
                    }
                    if !closed { return None; }
                }
                '\\' => { word.push(*cs.get(i + 1)?); i += 2; }
                ch => { word.push(ch); i += 1; }
            }
        }
        out.push(word);
    }
    Some(out)
}

fn filter_ok(name: &str, args: &str) -> bool {
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let signed = |s: &str| digits(s.strip_prefix(['+', '-']).unwrap_or(s));
    match name {
        // It drops whole lines or parts of them; the row's whole body in the result is the proof either way.
        "grep" => true,
        "head" | "tail" => args.strip_prefix('-').is_some_and(digits)
            || args.strip_prefix("-n").or_else(|| args.strip_prefix("-c"))
                .is_some_and(|r| signed(r.strip_prefix(' ').unwrap_or(r)))
            || args.strip_prefix("--lines").or_else(|| args.strip_prefix("--bytes"))
                .is_some_and(|r| signed(r.strip_prefix('=').unwrap_or(r))),
        "cut" => ["-c", "-b", "-f"].iter().any(|f| {
            args.strip_prefix(f).map(|r| r.strip_prefix(' ').unwrap_or(r))
                .is_some_and(|r| !r.is_empty() && r.bytes().all(|b| b.is_ascii_digit() || matches!(b, b',' | b'-')))
        }),
        _ => false,
    }
}

fn base(p: &str) -> &str { p.rsplit('/').next().unwrap_or(p) }

/// The command the seat asked for: PostToolUse carries the line the hook changed it to, the hub-cost trap wrapper
/// (rules/hub_cost.ts, `bash <folder>/.state/hub-cost/scripts/<id>.sh '<cmd>'`) and the chat proof.
fn as_asked(raw: &str) -> String {
    let inner = raw.strip_prefix("bash ").and_then(|_| shlex_words(raw)).and_then(|w| match w.as_slice() {
        [_, script, inner] if script.contains(&format!("/{}/", crate::hubcost::TRAP_SCRIPTS)) => Some(inner.clone()),
        _ => None,
    });
    delivery::without_own_call(inner.as_deref().unwrap_or(raw)).to_owned()
}

/// The words of the one `fleet chat read` a command runs, alone or joined to others by `;`, `&&`, `||` or a new line; None
/// where there are more, or none, or a piece no word settles.
fn read_argv(raw: &str) -> Option<Vec<String>> {
    if !raw.contains("chat") || !raw.contains("read") { return None; }
    let command = as_asked(raw).replace("\\\n", "").replace(" 2>&1", "").replace(" 2>/dev/null", "");
    if command.contains(['$', '`']) { return None; }
    let words = shlex_words(&command.replace('\n', " ; "))?;
    let mut reads = words.split(|w| matches!(w.as_str(), ";" | "&&" | "||")).filter(|s| {
        s.len() > 2 && matches!(base(&s[0]), "fleet" | "fab") && s[1] == "chat" && s[2] == "read"
    });
    let one = reads.next()?;
    reads.next().is_none().then(|| pipeline_argv(one)).flatten()
}

fn pipeline_argv(words: &[String]) -> Option<Vec<String>> {
    if words.iter().any(|w| !w.is_empty() && w != "|" && w.chars().all(|c| PUNCT.contains(c))) { return None; }
    let mut stages: Vec<Vec<String>> = vec![Vec::new()];
    for w in words {
        if w == "|" { stages.push(Vec::new()); } else { stages.last_mut()?.push(w.clone()); }
    }
    if stages.iter().any(Vec::is_empty) { return None; }
    for st in &stages[1..] {
        let name = base(&st[0]);
        if !(name == "cat" && st.len() == 1) && !filter_ok(name, &st[1..].join(" ")) { return None; }
    }
    if !matches!(base(&stages[0][0]), "fleet" | "fab") { return None; }
    let rest: Vec<String> = stages[0][1..].to_vec();
    (rest.first().map(String::as_str) == Some("chat")
        && rest.get(1).map(String::as_str) == Some("read")
        && !rest.iter().any(|w| matches!(w.as_str(), "--help" | "-h" | "--follow")))
    .then_some(rest)
}

/// The programs the delegate mark reads as fleet: the sidechain beacon rung's list (`rules/sidechain_beacon.ts`).
const FLEET_PROGRAMS: &[&str] = &["fleet", "fab", "arc", "helm"];
/// The chat verbs whose run by a delegate reads as its seat's own evidence that it saw a row.
const SEAT_EVIDENCE_VERBS: &[&str] = &["read", "ack", "search", "wait"];
/// Programs whose inside the shell reader cannot see: a shell or an interpreter.
const OPAQUE_PROGRAMS: &[&str] = &[
    "bash", "sh", "zsh", "dash", "ksh", "source", ".", "python", "python3", "perl", "ruby", "node",
];
/// Shells whose `-c` text the shell reader reads and nests into `shell-c` commands. Interpreters (python, perl, ruby,
/// node) do not get their `-c` text read: it is never seen, so it is always hidden.
const READS_C_TEXT: &[&str] = &["bash", "sh", "zsh", "dash", "ksh"];

pub(crate) fn runs_a_seat_read(command: &str, cwd: Option<&str>) -> bool {
    runs_chat(command, cwd, |verb| SEAT_EVIDENCE_VERBS.contains(&verb))
}

/// Does `command` run `fleet chat` with a verb `evidence` names (or `fleet dm` when `include_dm_alias` is set)?
/// Where the text does not settle it, the answer is yes.
fn runs_chat(command: &str, cwd: Option<&str>, evidence: impl Fn(&str) -> bool) -> bool {
    runs_chat_inner(command, cwd, false, evidence)
}

fn runs_chat_inner(command: &str, cwd: Option<&str>, include_dm_alias: bool, evidence: impl Fn(&str) -> bool) -> bool {
    if !command.contains("chat") && !(include_dm_alias && command.contains("dm")) {
        return false;
    }
    let text = command.replace("\\\n", "");
    let Ok(read) = crate::shellread::read_with_config(&text, cwd, &BTreeMap::new(), crate::shellread::ShellReadConfig::default())
    else {
        return true;
    };
    if read.unread.is_some() {
        return true;
    }
    read.commands.iter().filter(|c| c.origin != "remote").any(|c| {
        let args = c.args();
        if c.words.first().is_none_or(|w| w.dynamic) {
            return args.iter().any(|w| w.text == "chat" || (include_dm_alias && w.text == "dm"));
        }
        if !FLEET_PROGRAMS.contains(&c.program()) || args.iter().any(|w| matches!(w.text.as_str(), "-h" | "--help")) {
            return false;
        }
        match args.first() {
            None => false,
            Some(w) if w.dynamic => true,
            Some(w) if include_dm_alias && w.text == "dm" => evidence("dm"),
            Some(w) if w.text != "chat" => false,
            Some(_) => {
                let mut rest: Vec<&crate::shellread::Word> = args[1..].iter().collect();
                if let Some(i) = rest.iter().position(|w| w.text == "--room") {
                    rest.drain(i..(i + 2).min(rest.len()));
                }
                rest.first().is_none_or(|w| w.dynamic || evidence(&w.text))
            }
        }
    })
}

fn payload_command(payload: &Map<String, Value>) -> Option<&str> {
    if !matches!(payload.get("tool_name").and_then(Value::as_str), Some("Bash" | "Monitor")) {
        return None;
    }
    payload.get("tool_input").and_then(|i| i.get("command")).and_then(Value::as_str)
}

fn by_a_delegate(payload: &Map<String, Value>) -> bool {
    payload.get("agent_id").is_some_and(|a| a.as_str().map_or_else(|| render::truthy(Some(a)), |a| !a.trim().is_empty()))
}

pub fn own_call(chat_dir: &Path, global_dir: &Path, payload: &Map<String, Value>, approved: bool) -> Option<String> {
    if !(approved || payload.get("permission_mode").and_then(Value::as_str) == Some("bypassPermissions")) || by_a_delegate(payload) {
        return None;
    }
    let command = payload_command(payload)?;
    let session = payload.get("session_id").and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.')))?;
    if !delivery::ever_delegated(&ChatStore::new(chat_dir, global_dir), session)
        || !runs_chat(command, payload.get("cwd").and_then(Value::as_str), |_| true)
    {
        return None;
    }
    Some(delivery::own_call_prefix(session))
}

fn hands_in(command: &str, cwd: Option<&str>) -> bool {
    command.contains("land")
        && crate::shellread::read_with_config(&command.replace("\\\n", ""), cwd, &BTreeMap::new(), crate::shellread::ShellReadConfig::default()).is_ok_and(|read| {
            read.commands.iter().any(|c| FLEET_PROGRAMS.contains(&c.program()) && c.args().iter().take(2).map(|w| w.text.as_str()).eq(["land", "enter"]))
        })
}

fn runs_fleet(command: &str, cwd: Option<&str>) -> bool {
    crate::shellread::read_with_config(&command.replace("\\\n", ""), cwd, &BTreeMap::new(), crate::shellread::ShellReadConfig::default())
        .is_ok_and(|read| {
            read.commands.iter().any(|c| {
                FLEET_PROGRAMS.contains(&c.program())
                    && c.args().first().is_none_or(|w| w.text != "chat")
                    && !crate::outside_turn::listed(c.program(), &c.args().iter().map(|w| w.text.clone()).collect::<Vec<_>>())
            })
        })
}

pub fn helper_call(payload: &Map<String, Value>, approved: bool) -> Option<String> {
    if !(approved || payload.get("permission_mode").and_then(Value::as_str) == Some("bypassPermissions")) {
        return None;
    }
    let agent = payload
        .get("agent_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| delivery::valid_helper_id(s))?;
    let command = payload_command(payload)?;
    let cwd = payload.get("cwd").and_then(Value::as_str);
    if !(runs_chat_inner(command, cwd, true, |v| matches!(v, "dm" | "post" | "reply"))
        || hands_in(command, cwd)
        || runs_fleet(command, cwd)
        || runs_opaque(command, cwd))
    {
        return None;
    }
    Some(delivery::helper_call_prefix(agent))
}

fn runs_opaque(command: &str, cwd: Option<&str>) -> bool {
    let Ok(read) = crate::shellread::read_with_config(&command.replace("\\\n", ""), cwd, &BTreeMap::new(), crate::shellread::ShellReadConfig::default())
    else {
        return false;
    };
    read.commands.iter().filter(|c| c.origin != "remote").any(hidden_inside)
}

/// Whether a command's inside is text the shell reader never read: a program whose body sits in a FILE, or a shell whose
/// stdin is code (a heredoc, a pipe, a substitution, a descriptor). The reader nests the text it DID read — a `-c` string
/// into `shell-c` commands, a here-document body into `heredoc` ones — but the shell itself is still opaque: what it runs
/// inherits the mark. The outer `bash` of `bash -c 'ls'` keeps `top`, so its own `-c` text is checked apart. Interpreters
/// (python, perl, ruby, node) never get their `-c` text read, so they are always hidden.
fn hidden_inside(command: &crate::shellread::Command) -> bool {
    let prog = base(&command.program());
    if !OPAQUE_PROGRAMS.contains(&prog) {
        return false;
    }
    match command.origin {
        "shell-c" | "heredoc" => false,
        _ => {
            if READS_C_TEXT.contains(&prog) {
                // shells: -c text is read by the reader, so not hidden if -c is present
                !runs_command_text(command)
            } else {
                // interpreters: -c text is never read, always hidden
                true
            }
        }
    }
}

/// Whether a shell/interpreter command's script is a `-c` string the reader read: a short option word holding `c`
/// (`bash -c`, `bash -ec`) followed by a literal operand. A dynamic operand (`bash -c "$TEXT"`) the reader marks unread,
/// so it does not count. A bare word (`bash FILE`) is a script FILE, whose text the reader never read.
fn runs_command_text(command: &crate::shellread::Command) -> bool {
    command
        .args()
        .windows(2)
        .any(|w| w[0].text.starts_with('-') && !w[0].text.starts_with("--") && w[0].text.contains('c') && !w[1].dynamic)
}

/// A delegate's chat call that writes [`delivery::OWN_CALL`] itself would settle its seat's rows unseen: why it is refused.
pub fn claims_the_seats_run(payload: &Map<String, Value>) -> Option<String> {
    let command = payload_command(payload).filter(|c| by_a_delegate(payload) && c.contains(delivery::OWN_CALL))?;
    runs_chat(command, payload.get("cwd").and_then(Value::as_str), |_| true).then(|| {
        format!(
            "[fleet chat] BLOCKED: {} says a chat call is the seat's own run, and a helper made this one, so its rows would be settled unseen by the seat. Run the same `fleet chat` command without it.",
            delivery::OWN_CALL
        )
    })
}

pub fn claims_a_helpers_run(payload: &Map<String, Value>) -> Option<String> {
    let command = payload_command(payload).filter(|c| {
        c.contains(delivery::HELPER_CALL) || c.contains(delivery::HELPER_AGENT_ENV)
    })?;
    let cwd = payload.get("cwd").and_then(Value::as_str);
    let fleet = runs_fleet(command, cwd);
    if by_a_delegate(payload) {
        return fleet.then(|| {
            format!(
                "[fleet] BLOCKED: {}/{} marks a helper's call, and the hook puts this call's own on; one written here would name another helper's. Run the same command without it.",
                delivery::HELPER_CALL,
                delivery::HELPER_AGENT_ENV
            )
        });
    }
    (runs_chat_inner(command, cwd, true, |_| true) || fleet).then(|| {
        format!(
            "[fleet chat] BLOCKED: {}/{} marks a helper's call, and this is the seat's own run. Run the same command without it.",
            delivery::HELPER_CALL,
            delivery::HELPER_AGENT_ENV
        )
    })
}

pub fn mark_delegate(chat_dir: &Path, global_dir: &Path, payload: &Map<String, Value>, environ: &BTreeMap<String, String>) {
    if !by_a_delegate(payload) {
        return;
    }
    let Some(command) = payload_command(payload) else { return };
    let cwd = payload.get("cwd").and_then(Value::as_str);
    if !runs_a_seat_read(command, cwd) && !runs_opaque(command, cwd) {
        return;
    }
    let store = ChatStore::new(chat_dir, global_dir);
    let harness = payload.get("session_id").and_then(Value::as_str).filter(|s| !s.is_empty());
    let chat = environ.get("FLEET_CHAT_SESSION").map(String::as_str).filter(|s| !s.is_empty() && Some(*s) != harness);
    for session in harness.into_iter().chain(chat) {
        let _ = delivery::mark_delegate(&store, session);
    }
}

fn tool_result(payload: &Map<String, Value>) -> Option<(&str, &str, Vec<String>)> {
    if !matches!(payload.get("tool_name").and_then(Value::as_str), Some("Bash" | "Monitor")) { return None; }
    let cmd = payload.get("tool_input").and_then(|i| i.get("command")).and_then(Value::as_str).unwrap_or("");
    let words = read_argv(cmd)?;
    let (text, stderr) = match payload.get("tool_response")? {
        Value::Object(resp) => {
            if ["persistedOutputPath", "interrupted", "truncated"].iter().any(|k| render::truthy(resp.get(*k))) {
                return None;
            }
            let stdout = resp.get("stdout").and_then(Value::as_str)?;
            let stderr = match resp.get("stderr") { None => "", Some(v) => v.as_str()? };
            (stdout, stderr)
        }
        Value::String(s) => (s.as_str(), ""),
        _ => return None,
    };
    if [text, stderr].iter().any(|p| HIDDEN.iter().any(|m| p.contains(m))) { return None; }
    Some((text, stderr, words))
}

fn wait_read<'a>(global_dir: &Path, payload: &'a Map<String, Value>) -> Option<&'a str> {
    let session = payload.get("session_id").and_then(Value::as_str).filter(|s| !s.is_empty())?;
    let input = payload.get("tool_input")?;
    let response = payload.get("tool_response")?;
    let said = |v: &'a Value, key: &str| v.get(key).and_then(Value::as_str);
    let of_file = |path: &str| {
        let path = Path::new(path);
        let tasks = path.parent().filter(|p| p.file_name().is_some_and(|n| n == "tasks"))?;
        tasks.parent()?.file_name().filter(|n| *n == session)?;
        path.file_name()?.to_str()?.strip_suffix(".output").map(str::to_owned)
    };
    let (task, text) = match payload.get("tool_name")?.as_str()? {
        "Read" => {
            if ["offset", "limit", "pages"].iter().any(|k| input.get(k).is_some_and(|v| !v.is_null())) {
                return None;
            }
            let file = response.get("file")?;
            let lines = |key: &str| file.get(key).and_then(Value::as_u64);
            if lines("startLine") != Some(1) || lines("numLines").is_none() || lines("numLines") != lines("totalLines") {
                return None;
            }
            (of_file(input.get("file_path")?.as_str()?)?, said(file, "content")?)
        }
        "Bash" => {
            let command = as_asked(input.get("command")?.as_str()?).replace(" 2>&1", "").replace(" 2>/dev/null", "");
            if command.contains(['$', '`', '\n']) {
                return None;
            }
            let words = shlex_words(&command)?;
            let [cat, path] = words.as_slice() else { return None };
            if cat != "cat" || ["persistedOutputPath", "interrupted", "truncated"].iter().any(|k| render::truthy(response.get(k))) {
                return None;
            }
            (of_file(path)?, said(response, "stdout")?)
        }
        "TaskOutput" => {
            let task = response.get("task")?;
            (input.get("task_id")?.as_str()?.to_owned(), said(task, "output")?)
        }
        "BashOutput" => (input.get("bash_id")?.as_str()?.to_owned(), said(response, "stdout")?),
        _ => return None,
    };
    (waited_as(global_dir, session, &task) && !HIDDEN.iter().any(|m| text.contains(m))).then_some(text)
}

/// Did this session start background task `task` as its chat wait and nothing else?
fn waited_as(global_dir: &Path, session: &str, task: &str) -> bool {
    let ran = crate::settle::started_in_background(global_dir, session, task);
    !ran.is_empty() && ran.iter().all(|c| c.starts_with("fleet chat wait"))
}

/// What a line calls `dm`: the seat's lane with the owner, and those it keeps with people.
fn own_lanes(store: &ChatStore, seat: &str) -> Vec<String> {
    std::iter::once(dm_room(seat)).chain(fleetd_chat::viewer::people_lanes(store, seat)).collect()
}

/// The rooms the lines of a wait's ring name.
fn ring_rooms(store: &ChatStore, lines: &[String], seat: &str) -> Vec<String> {
    let named: BTreeSet<String> = lines.iter().filter_map(|l| fleetd_chat::wake::ring_room(l))
        .flat_map(|room| if room == "dm" { own_lanes(store, seat) } else { vec![room.to_string()] })
        .collect();
    named.into_iter().map(|n| fleetd_chat::roomname::key_at(store.settings_root(), &n)).filter(|n| !n.is_empty() && store.room_path(n).exists()).collect()
}

fn named_rooms(store: &ChatStore, words: &[String], text: &str, own: &str, seat: &str) -> Vec<String> {
    let mut found: BTreeSet<String> = BTreeSet::new();
    let mut saw_seat = false;
    for (i, w) in words.iter().enumerate() {
        if w == "--seat" {
            let Some(target) = words.get(i + 1).filter(|s| !s.is_empty()) else {
                return Vec::new();
            };
            if target.to_lowercase() != seat.to_lowercase() {
                return Vec::new();
            }
            saw_seat = true;
        } else if let Some(target) = w.strip_prefix("--seat=") {
            if target.is_empty() || target.to_lowercase() != seat.to_lowercase() {
                return Vec::new();
            }
            saw_seat = true;
        }
        if w == "--room" {
            if let Some(r) = words.get(i + 1) { found.insert(r.clone()); }
        } else if let Some(r) = w.strip_prefix("--room=") {
            found.insert(r.to_string());
        }
    }
    if (saw_seat || words.iter().any(|w| w == "--dm")) && !seat.is_empty() { found.insert(dm_room(seat)); }
    if words.iter().any(|w| w == "--id" || w.starts_with("--id=")) {
        for line in text.lines() {
            if let Some((label, _)) = line.strip_prefix("fleet chat [").and_then(|r| r.split_once("] ")) {
                if !label.is_empty() && !label.contains(']') {
                    if label == "dm" { found.extend(own_lanes(store, seat)); } else { found.insert(label.to_string()); }
                }
            }
        }
    }
    if found.is_empty() { found.insert(own.to_string()); }
    found.into_iter().map(|n| fleetd_chat::roomname::key_at(store.settings_root(), &n)).filter(|n| !n.is_empty() && store.room_path(n).exists()).collect()
}

fn shown_ids(text: &str) -> BTreeSet<String> {
    let b = text.as_bytes();
    let mut out = BTreeSet::new();
    for (at, _) in text.match_indices('[') {
        let digits = b[at + 1..].iter().take_while(|c| c.is_ascii_digit()).count();
        let mut i = at + 1 + digits;
        if digits == 0 || b.get(i) != Some(&b']') { continue; }
        i += 1;
        let spaces = b[i..].iter().take_while(|c| **c == b' ').count();
        i += spaces;
        if spaces > 0 && b.len() >= i + ID_SHOWN
            && b[i..i + ID_SHOWN].iter().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(c))
        {
            out.insert(text[i..i + ID_SHOWN].to_string());
        }
    }
    out
}

fn spaced_match(hay: &[u8], pat: &[u8]) -> Option<usize> {
    (hay.len() >= pat.len() && pat.iter().zip(hay).all(|(&w, &g)| w == g || (w == b' ' && g == b'\n'))).then_some(pat.len())
}

fn match_lead(hay: &[u8], id8: &[u8]) -> Option<usize> {
    let mut i = hay.iter().take_while(|c| matches!(c, b' ' | b'\t')).count();
    if hay.get(i) != Some(&b'[') { return None; }
    let digits = hay[i + 1..].iter().take_while(|c| c.is_ascii_digit()).count();
    i += 1 + digits;
    if digits == 0 || hay.get(i) != Some(&b']') { return None; }
    i += 1;
    let gap = hay[i..].iter().take_while(|c| matches!(c, b' ' | b'\n')).count();
    if gap == 0 { return None; }
    i += gap;
    if hay.get(i..i + id8.len()) != Some(id8) || !matches!(hay.get(i + id8.len()), Some(b' ' | b'\n')) { return None; }
    Some(i + id8.len() + 1)
}

fn showed(row: &Row, text: &str, room: &str, idx: &Index<'_>, verifier: &Verifier<'_>) -> bool {
    if row.get("text").and_then(Value::as_str).is_none_or(str::is_empty)
        || render::truthy(row.get("react")) || render::truthy(row.get("ack"))
    {
        return false;
    }
    let Some(rid) = row.get("id").and_then(Value::as_str).filter(|id| render::is_row_id(id)) else { return false };
    let id8 = &rid.as_bytes()[..ID_SHOWN];
    let label = if room.starts_with(DM_PREFIX) { "dm" } else { room };
    let b = text.as_bytes();
    let check_after = |at: usize| -> bool {
        render::printed(&b[at..], row, verifier, Some(idx)).is_some_and(|n| matches!(b.get(at + n), None | Some(b'\n')))
    };
    let mut line = 0usize;
    loop {
        if let Some(n) = match_lead(&b[line..], id8) {
            if check_after(line + n) { return true; }
        }
        if !label.is_empty() && b[line..].starts_with(b"fleet chat") {
            let p = line + b"fleet chat".len();
            if matches!(b.get(p), Some(b' ' | b'\n')) && b.get(p + 1) == Some(&b'[') {
                if let Some(ln) = spaced_match(&b[p + 2..], label.as_bytes()) {
                    let q = p + 2 + ln;
                    if b.get(q) == Some(&b']') && matches!(b.get(q + 1), Some(b' ' | b'\n')) {
                        if let Some(n) = match_lead(&b[q + 2..], id8) {
                            if check_after(q + 2 + n) { return true; }
                        }
                    }
                }
            }
        }
        match b[line..].iter().position(|&c| c == b'\n') {
            Some(nl) => line += nl + 1,
            None => return false,
        }
    }
}

fn at_of(cur: &Value) -> (Option<u64>, Option<u64>, Option<u64>) {
    let int = |k: &str| cur.get(k).and_then(Value::as_u64);
    (int("dev"), int("ino"), int("off"))
}

/// `boundary.discharge`: cross the rows this tool result proves reached the seat before `deliver`. Never creates a cursor.
/// Returns true if any cursor moved.
fn discharge(seam: &ChatSeam, global_dir: &Path, payload: &Map<String, Value>, seat: &str, session: &str, cwd: Option<&str>) -> bool {
    if render::truthy(payload.get("agent_id"))
        || payload.get("session_id").and_then(Value::as_str).is_none_or(str::is_empty)
        || session.is_empty()
    {
        return false;
    }
    let waited = wait_read(global_dir, payload);
    let Some((text, stderr, words)) = waited.map(|t| (t, "", Vec::new())).or_else(|| tool_result(payload)) else { return false };
    let root = seam.0.state_root().unwrap_or(global_dir);
    let store = ChatStore::new(seam.0.chat_dir(), root).with_settings_root(global_dir);
    if (text.len() + stderr.len()) as i64 > 10_240 {
        return false;
    }
    let ids = shown_ids(text);
    let rings = waited.map(fleetd_chat::wake::ring_rows).unwrap_or_default();
    if ids.is_empty() && rings.is_empty() { return false; }
    let own = cwd
        .and_then(|cwd| fleetd_chat::readop::room_of(&store.global_dir, cwd))
        .unwrap_or_else(|| "main".to_string());
    let scan = store.scan_cap_bytes;
    let passes = fleetd_chat::delivery::DELIVERY_PASSES;
    let start = json!({"off": 0});
    let mut crossed_any = false;
    let rooms = if waited.is_some() {
        ring_rooms(&store, &rings, seat)
    } else {
        named_rooms(&store, &words, text, &own, seat)
    };
    for room in rooms {
        let Some(delivery_cur) = cursor::checked(&store, &room, seat, Some(session), false).0 else {
            continue;
        };
        if cursor::checked(&store, &room, seat, Some(session), true).0.is_none() {
            continue;
        }
        // Skip rooms already caught up at EOF (nothing to discharge), and on rooms larger than
        // `scan` read from `delivery_cur` instead of offset 0, so discharge sees the
        // rows near `delivery_cur`.
        let window_cur = match fs::symlink_metadata(store.room_path(&room)) {
            Ok(st) if st.file_type().is_file() => {
                if at_of(&delivery_cur) == (Some(st.dev()), Some(st.ino()), Some(st.size())) {
                    continue;
                }
                if st.size() > scan as u64 {
                    &delivery_cur
                } else {
                    &start
                }
            }
            _ => &start,
        };
        let Ok(Some(got)) = delivery::window(&store, &room, window_cur, Some(scan)) else { continue };
        let (dev, ino) = (got.dev.unwrap_or(0), got.ino.unwrap_or(0));
        let rows: Vec<&Row> = got.entries.iter().filter_map(|(r, _, _)| r.as_ref()).collect();
        let idx = Index::of(&rows);
        let verifier = Verifier::new(&store);
        let mut whole: Vec<String> = Vec::new();
        let shown: BTreeSet<String> = got
            .entries
            .iter()
            .filter_map(|(r, off, _)| r.as_ref().map(|row| (row, *off)))
            .filter(|(row, _)| {
                if waited.is_some() {
                    return rings.iter().any(|line| fleetd_chat::wake::ring_shows(line, row));
                }
                row.get("id").and_then(Value::as_str).and_then(|id| id.get(..ID_SHOWN)).is_some_and(|h| ids.contains(h))
                    && showed(row, text, &room, &idx, &verifier)
            })
            .map(|(row, off)| {
                whole.extend(row.get("id").and_then(Value::as_str).map(str::to_owned));
                cursor::occurrence(dev, ino, off)
            })
            .collect();
        if shown.is_empty() { continue; }
        // The receipt the client files for a read it printed whole: a named reply of this seat then settles these asks. One
        // that cannot be written leaves them owed.
        let _ = delivery::record_whole(&store, &room, seat, &whole);
        if waited.is_some() {
            let read: Vec<(String, String)> = whole.iter().map(|id| (room.clone(), id.clone())).collect();
            if delivery::record_handed(&store, seat, &read).is_ok() {
                crossed_any = true;
            }
        }
        let mut at = None;
        for _ in 0..passes {
            let now = cursor::checked(&store, &room, seat, Some(session), false).0.map(|c| at_of(&c));
            if now == at { break; }
            at = now;
            if matches!(delivery::cross_shown_via(&store, &room, seat, Some(session), &shown, "hook_read"), Ok(true)) {
                crossed_any = true;
            } else {
                break;
            }
        }
    }
    crossed_any
}

#[cfg(test)]
#[path = "../tests/unit/chatdelivery/tests.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/unit/chatdelivery/hardening_w4_tests.rs"]
mod hardening_w4_tests;

#[cfg(test)]
#[path = "../tests/unit/chatdelivery/d6_chat_delivery_quiet.rs"]
mod d6_chat_delivery_quiet;
