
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
    let mut picked = Vec::new();
    for line in bytes.split(|b| *b == b'\n') {
        if line.is_empty() { continue; }
        let Ok(row) = serde_json::from_slice::<Map<String, Value>>(line) else { continue };
        let Some(rid) = row.get("id").and_then(Value::as_str) else { continue };
        if !row.get("helper_to").and_then(Value::as_str).is_some_and(|h| h.eq_ignore_ascii_case(helper_agent) || h.eq_ignore_ascii_case(&short)) {
            continue;
        }
        let fp = comment_fingerprint(helper_agent, rid);
        if !seen.contains(&fp) && !picked.contains(&fp) {
            picked.push(fp);
        }
    }
    if picked.is_empty() {
        return None;
    }
    let mut all = seen;
    all.extend(picked.iter().cloned());
    let text = format!("a row from {seat}/helper/{helper_agent} reaches you: {}", picked.join(", "));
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
        && total <= 60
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
    if !runs_chat_inner(command, cwd, true, |v| matches!(v, "dm" | "post" | "reply")) && !hands_in(command, cwd) {
        return None;
    }
    Some(delivery::helper_call_prefix(agent))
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
    if by_a_delegate(payload) {
        return None;
    }
    let command = payload_command(payload).filter(|c| {
        c.contains(delivery::HELPER_CALL) || c.contains(delivery::HELPER_AGENT_ENV)
    })?;
    runs_chat_inner(command, payload.get("cwd").and_then(Value::as_str), true, |_| true).then(|| {
        format!(
            "[fleet chat] BLOCKED: {}/{} marks a helper's call, and this is the seat's own run. Run the same `fleet chat` command without it.",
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
    if !runs_a_seat_read(command, payload.get("cwd").and_then(Value::as_str)) {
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

/// The rooms the lines of a wait's ring name.
fn ring_rooms(store: &ChatStore, lines: &[String], seat: &str) -> Vec<String> {
    let named: BTreeSet<String> = lines.iter().filter_map(|l| fleetd_chat::wake::ring_room(l))
        .map(|room| if room == "dm" { dm_room(seat) } else { room.to_string() })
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
                    found.insert(if label == "dm" { dm_room(seat) } else { label.to_string() });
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
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(1);

    struct QuietStub(PathBuf);
    impl ChatBoundary for QuietStub {
        fn chat_dir(&self) -> &Path { &self.0 }
        fn seen(&self, seat: &str) -> PathBuf { self.0.join(format!("{seat}.seen")) }
        fn pass(&self, ask: &BoundaryAsk<'_>) -> BoundaryPass {
            BoundaryPass { outcome: BoundaryOutcome::Quiet, seen: self.seen(ask.seat), moves: Vec::new(), quiet_until: None }
        }
        fn spend(&self, _: &[Value]) -> Result<(), String> { Ok(()) }
    }

    #[test]
    fn a_helpers_hand_in_carries_its_id() {
        let call = |command: &str| {
            let payload = json!({"agent_id": "h1", "tool_name": "Bash", "tool_input": {"command": command}});
            helper_call(payload.as_object().unwrap(), true)
        };
        assert_eq!(call("cd /l && timeout 590 fleet land enter 2>&1 | tail -3").as_deref(), Some("export FLEET_CHAT_HELPER=h1; "));
        assert_eq!((call("fleet land heads fleet"), call("echo 'fleet land enter'")), (None, None));
    }

    #[test]
    fn non_chat_read_post_tool_use_skips_registry_room_lookup() {
        let dir = std::env::temp_dir().join(format!(
            "g5-chatdeliv-noroom-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let chat_dir = dir.join("chat");
        let repo_dir = dir.join("repo");
        std::fs::create_dir_all(&chat_dir).unwrap();
        std::fs::create_dir_all(repo_dir.join(".git")).unwrap();
        let mut projects = Map::new();
        for i in 0..80usize {
            projects.insert(
                format!("proj-{i:03}"),
                json!({"path": format!("/tmp/proj-{i:03}"), "pad": "r".repeat(1200)}),
            );
        }
        std::fs::write(dir.join("registry.json"), serde_json::to_vec(&json!({"projects": projects})).unwrap()).unwrap();

        let seam = ChatSeam(Arc::new(QuietStub(chat_dir)));
        let repo_str = repo_dir.to_string_lossy().into_owned();
        let mut payload = Map::new();
        payload.insert("tool_name".into(), json!("Read"));
        payload.insert("session_id".into(), json!("sess-1"));
        let boundary = Boundary {
            seat: Some("seat-a"),
            harness: Some("sess-1"),
            session: Some("sess-1"),
            cwd: Some(&repo_str),
            sidechain: false,
            key_file: None,
            rest: Ok(None),
            held: false,
            global_dir: &dir,
            now: 1000.0,
            payload: Some(&payload),
            tool_use_id: None,
            helper_agent: None,
            helper_to: None,
            tasks: None,
        };

        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for _ in 0..10 {
            let mut ans = RuleAnswer {
                id: RULE.into(),
                verdict: RuleVerdict::CannotDecide {
                    why: "not_moved:chat-delivery.owed".into(),
                    fault: Fault::Rule,
                },
                effects: Vec::new(),
            };
            answer(&seam, &boundary, &mut ans);
            assert_eq!(ans.verdict, RuleVerdict::Abstain);
        }
        let delta = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert!(
            delta < 4096,
            "10 non-chat-read PostToolUse calls read {delta}B (expected < 4 KiB; eager room_of before tool_result)"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod hardening_w4_tests {
    use super::*;

    #[test]
    fn named_rooms_refuses_equals_form_foreign_seat_and_recognizes_own_seat() {
        let dir = std::env::temp_dir().join(format!("g5-chatdeliv-w4-seat-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let chat_dir = dir.join("chat");
        std::fs::create_dir_all(&chat_dir).unwrap();
        let store = ChatStore::new(&chat_dir, &dir);
        let main_path = store.room_path("main");
        let own_dm = dm_room("my-seat");
        let dm_path = store.room_path(&own_dm);
        if let Some(p) = main_path.parent() {
            std::fs::create_dir_all(p).unwrap();
        }
        if let Some(p) = dm_path.parent() {
            std::fs::create_dir_all(p).unwrap();
        }
        std::fs::write(&main_path, b"").unwrap();
        std::fs::write(&dm_path, b"").unwrap();

        let foreign = named_rooms(
            &store,
            &["chat".into(), "read".into(), "--seat=other-seat".into()],
            "",
            "main",
            "my-seat",
        );
        assert!(
            foreign.is_empty(),
            "--seat=other-seat must not discharge my-seat's rooms: {foreign:?}"
        );

        let dangling = named_rooms(
            &store,
            &["chat".into(), "read".into(), "--seat".into()],
            "",
            "main",
            "my-seat",
        );
        assert!(
            dangling.is_empty(),
            "bare --seat without a value must fail closed: {dangling:?}"
        );

        let own = named_rooms(
            &store,
            &["chat".into(), "read".into(), "--seat=my-seat".into()],
            "",
            "main",
            "my-seat",
        );
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(own, vec![own_dm]);
    }
}

#[cfg(test)]
mod d6_chat_delivery_quiet {
    //! Red-first behavioral tests for `chat-delivery` quiet proof and fast path:
    //! - On a quiet seat, `chat_delivery.ts` takes the fast path without deferring into `boundary::pass`
    //!   or rewriting `<global>/.state/rulehost/chat-delivery/<hash>.json` on every `PostToolUse` / `PostToolUseFailure`.
    //! - Any new row in ANY watched room (DM, primary, home, main, standing, or rotated room) immediately
    //!   breaks `quiet` and delivers the row.
    //! - Partial room rotation NEVER false-quiets while an unread rotated room has not yet been swept.
    //! - Coalesce-held FYI rows bound `quiet.valid_until` to the ripen instant so delivery is never delayed by QUIET_TTL_S.

    use super::*;
    use crate::duty::{HooksDuty, HooksDutyConfig};
    use fleetd_chat::boundary::{self, Ask, Outcome};
    use fleetd_chat::cursor::{self, Anchor};
    use fleetd_infra::duty::{Call as DutyCall, Duty, Refusal, Roster, SETTLE};
    use std::fs;
    use std::io::Write;
    use std::os::unix::fs::MetadataExt;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    static SEQ: AtomicU64 = AtomicU64::new(1);

    const SEAT: &str = "alice";
    const SESSION: &str = "sess-d6-quiet-1";

    struct NoRoster;
    impl Roster for NoRoster {
        fn known(&self, _name: &str) -> Option<bool> {
            None
        }
    }

    struct Estate {
        root: PathBuf,
        store: ChatStore,
    }

    impl Drop for Estate {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    struct CountingChatSeam {
        store: ChatStore,
        pass_calls: Arc<AtomicUsize>,
    }

    impl ChatBoundary for CountingChatSeam {
        fn chat_dir(&self) -> &Path {
            &self.store.chat_dir
        }

        fn state_root(&self) -> Option<&Path> {
            Some(&self.store.global_dir)
        }

        fn seen(&self, seat: &str) -> PathBuf {
            boundary::seen_path(&self.store, seat)
        }

        fn pass(&self, ask: &BoundaryAsk<'_>) -> BoundaryPass {
            self.pass_calls.fetch_add(1, Ordering::SeqCst);
            let primary = ask
                .cwd
                .and_then(|cwd| fleetd_chat::readop::room_of(&self.store.global_dir, cwd))
                .unwrap_or_else(|| "main".to_string());
            let pass = boundary::pass_on(
                &self.store,
                None,
                None,
                &Ask {
                    seat: ask.seat,
                    session: ask.session,
                    primary: &primary,
                    sidechain: ask.sidechain,
                    helper_to: ask.helper_to,
                },
                ask.resting,
                ask.stamps,
            );
            BoundaryPass {
                outcome: match pass.outcome {
                    Outcome::Said(line) => BoundaryOutcome::Said(line),
                    Outcome::Quiet => BoundaryOutcome::Quiet,
                    Outcome::Defer(cause) => BoundaryOutcome::Defer(cause),
                },
                seen: pass.seen,
                moves: pass.moves,
                quiet_until: pass.quiet_until,
            }
        }

        fn spend(&self, moves: &[Value]) -> Result<(), String> {
            boundary::spend(&self.store, moves)
        }
    }

    fn shipped_rules_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../..")
            .join("rules")
            .canonicalize()
            .expect("shipped rules/ directory")
    }

    fn estate(label: &str, settings: Value) -> Estate {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("g5-d6-quiet-{label}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let chat_dir = root.join("chat");
        let store = ChatStore::new(&chat_dir, &root);
        store.ensure_dirs().unwrap();
        fs::create_dir_all(chat_dir.join("dm")).unwrap();
        fs::write(
            chat_dir.join(".roster.json"),
            json!({
                SEAT: { "session": SESSION, "home_room": "ops" },
                "bob": {},
            })
            .to_string(),
        )
        .unwrap();
        fs::write(root.join("settings.json"), settings.to_string()).unwrap();
        Estate { root, store }
    }

    fn open_duty(e: &Estate) -> (HooksDuty, Arc<AtomicUsize>) {
        let rules_dir = e.root.join("_rules");
        fs::create_dir_all(&rules_dir).unwrap();
        fs::copy(shipped_rules_dir().join("chat_delivery.ts"), rules_dir.join("chat_delivery.ts")).unwrap();
        let pass_calls = Arc::new(AtomicUsize::new(0));
        let mut chain = crate::rulewall::chain(&e.root);
        chain.rules_dir = Some(rules_dir);
        chain.rungs = vec!["chat-delivery".into()];
        // Antigravity's census: the conversation "helper" was spawned by one, every other was opened in a pane.
        chain.external_facts.push((
            crate::helper::PARENT_FACT.into(),
            Arc::new(|_, call| Ok(json!({"parent": (call["session_id"] == "helper").then_some("main")}))),
        ));
        chain.environ.insert("HOME".into(), e.root.to_string_lossy().into_owned());
        chain.environ.insert("FLEET_CHAT_NAME".into(), SEAT.into());
        chain.environ.insert("FLEET_CHAT_DIR".into(), e.store.chat_dir.to_string_lossy().into_owned());
        chain.chat = Some(ChatSeam(Arc::new(CountingChatSeam {
            store: e.store.clone(),
            pass_calls: Arc::clone(&pass_calls),
        })));
        (HooksDuty::with_config(chain, HooksDutyConfig::default()).unwrap(), pass_calls)
    }

    fn hook_post(duty: &HooksDuty, e: &Estate, event: &str, tool_use_id: &str) -> Result<Value, Refusal> {
        hook_post_of(duty, e, event, tool_use_id, "")
    }

    /// [`hook_post`] from a CLI whose environment names it as `harness`.
    fn hook_post_of(duty: &HooksDuty, e: &Estate, event: &str, tool_use_id: &str, harness: &str) -> Result<Value, Refusal> {
        let mut req = Map::new();
        req.insert("event".into(), json!(event));
        req.insert(
            "payload".into(),
            json!({
                "hook_event_name": event,
                "session_id": SESSION,
                "cwd": e.root.to_string_lossy(),
                "tool_name": "Bash",
                "tool_use_id": tool_use_id,
                "tool_input": { "command": "true" },
                "tool_response": { "stdout": "", "stderr": "" },
            }),
        );
        if tool_use_id.is_empty() {
            req["payload"].as_object_mut().unwrap().remove("tool_use_id");
        }
        req.insert(
            "env".into(),
            json!({
                "HOME": e.root.to_string_lossy(),
                "FLEET_CHAT_NAME": SEAT,
                "FLEET_CHAT_DIR": e.store.chat_dir.to_string_lossy(),
                "FLEET_AGENT_HARNESS": harness,
            }),
        );
        duty.call(&DutyCall {
            op: "hook.policy",
            request: &req,
            caller: None,
            roster: &NoRoster,
            deadline: Instant::now() + Duration::from_secs(10),
        })
    }

    fn settle(duty: &HooksDuty, ans: &Value) {
        if let Some(tok) = ans.get(SETTLE).and_then(Value::as_str) {
            duty.settled(tok, true);
        }
    }

    fn additional_context(ans: &Value) -> Option<String> {
        let action = ans.get("action").and_then(Value::as_str)?;
        if action.is_empty() {
            return None;
        }
        let doc: Value = serde_json::from_str(action).ok()?;
        doc.get("hookSpecificOutput")?
            .get("additionalContext")?
            .as_str()
            .map(str::to_string)
    }

    fn append_row(store: &ChatStore, room: &str, from: &str, text: &str, id: &str, dm: Option<&str>) {
        let path = store.room_path(room);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let ts = fleetd_infra::time::UtcTimestamp::now().unwrap().format_utc_seconds();
        let mut row = Map::new();
        row.insert("ts".into(), json!(ts));
        row.insert("from".into(), json!(from));
        row.insert("text".into(), json!(text));
        row.insert("id".into(), json!(id));
        if let Some(target) = dm {
            row.insert("dm".into(), json!(target));
        }
        let mut line = serde_json::to_vec(&Value::Object(row)).unwrap();
        line.push(b'\n');
        fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(&line)
            .unwrap();
    }

    fn init_empty_room_at_eof(store: &ChatStore, room: &str) {
        let path = store.room_path(room);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        if !path.exists() {
            fs::write(&path, b"").unwrap();
        }
        let st = fs::metadata(&path).unwrap();
        let at = cursor::state(st.dev(), st.ino(), st.size(), None, None, true, 0, Anchor::Start);
        let _held = cursor::moving(store, room, SEAT, Some(SESSION)).unwrap();
        cursor::commit(store, room, SEAT, Some(SESSION), Some(at.clone()), Some(at)).unwrap();
    }

    fn set_cursors_at(store: &ChatStore, room: &str, off: u64) {
        let st = fs::metadata(store.room_path(room)).unwrap();
        let at = cursor::state(st.dev(), st.ino(), off, None, None, true, 0, Anchor::Start);
        let _held = cursor::moving(store, room, SEAT, Some(SESSION)).unwrap();
        cursor::commit(store, room, SEAT, Some(SESSION), Some(at.clone()), Some(at)).unwrap();
    }

    fn read_entry(root: &Path) -> Value {
        let path = entry_path(root, SESSION);
        serde_json::from_str(&fs::read_to_string(path).expect("chat-delivery entry must exist")).unwrap()
    }

    /// The seat's Devin record and session store: `call-main` on the main chain, `call-sub` a subagent's, `call-first` another's first.
    fn devin_store(e: &Estate) {
        let mut record = json!({"seat": SEAT, "harness": "vendor-cli", "cli": "devin", "agent_cmd": format!("env XDG_DATA_HOME={} devin", e.root.display())})
            .as_object().cloned().unwrap();
        let seats = crate::hubcost::trap_root(&e.root).join("seats"); // the front's register, where the hooks read a record
        fs::create_dir_all(&seats).unwrap();
        fleetd_seats::record::put_map(&fleetd_seats::record::Register::new(seats, e.root.join("seats")), SEAT, &mut record).unwrap();
        fs::create_dir_all(e.root.join("devin/cli")).unwrap();
        let con = rusqlite::Connection::open(e.root.join(fleetd_seats::devinstore::STORE)).unwrap();
        con.execute_batch(&format!(r#"create table sessions (id text, main_chain_id integer);
            create table message_nodes (session_id text, node_id integer, parent_node_id integer, chat_message text, unique (session_id, node_id));
            create table subagent_heads (session_id text, agent_id text, chain_node_id integer, updated_at integer);
            insert into sessions values ('{SESSION}', 1);
            insert into message_nodes values ('{SESSION}', 1, null, '{{}}'), ('{SESSION}', 2, null, '{{}}'),
              ('{SESSION}', 3, 2, '{{"tool_calls":[{{"id":"call-sub"}}]}}'), ('{SESSION}', 4, 1, '{{"tool_calls":[{{"id":"call-main"}}]}}'),
              ('{SESSION}', 5, null, '{{}}'), ('{SESSION}', 6, 5, '{{"tool_calls":[{{"id":"call-first"}}]}}');
            insert into subagent_heads values ('{SESSION}', 'ag1', 2, 100);"#)).unwrap();
    }

    /// Its rows were said at the subagent's tool calls ("that's for my parent seat") and spent there.
    // danger: reached-people: a message to a Devin seat is spent at a helper, and the seat never hears it
    #[test]
    fn a_devin_subagents_call_leaves_the_seats_rows_for_the_main_agent() {
        for (tag, event) in [("devin-subagent", "devin:PostToolUse"), ("devin-subagent-copy", "PostToolUse")] {
            let e = estate(tag, json!({"chat.wake_coalesce_s": 0}));
            for r in ["main", "ops", &dm_room(SEAT)] {
                init_empty_room_at_eof(&e.store, r);
            }
            devin_store(&e);
            append_row(&e.store, &dm_room(SEAT), "bob", "are you there", "aaaabbbbcccc", Some(SEAT));
            let (duty, _) = open_duty(&e);
            let call = |id: &str| {
                let answer = hook_post_of(&duty, &e, event, id, "devin").unwrap();
                settle(&duty, &answer);
                additional_context(&answer).unwrap_or_default()
            };
            // A subagent's first call, before its head is written, then a later one's.
            assert_eq!(call("call-first"), "", "{event}: a subagent's first call is told none of the seat's rows");
            assert_eq!(call("call-sub"), "", "{event}: the subagent is told none of the seat's rows");
            let said = call("call-main");
            assert!(said.contains("are you there"), "{event}: the main agent's next call says the row: {said:?}");
        }
    }

    // danger: reached-people: a message to an Antigravity seat is spent at a helper, and the seat never hears it
    #[test]
    fn an_agy_subagents_later_call_leaves_the_seats_rows_for_the_seat() {
        let e = estate("agy-subagent", json!({"chat.wake_coalesce_s": 0}));
        for r in ["main", "ops", &dm_room(SEAT)] {
            init_empty_room_at_eof(&e.store, r);
        }
        append_row(&e.store, &dm_room(SEAT), "bob", "are you there", "aaaabbbbcccc", Some(SEAT));
        let (duty, _) = open_duty(&e);
        let env = json!({"HOME": e.root.to_string_lossy(), "FLEET_CHAT_NAME": SEAT, "FLEET_CHAT_SESSION": SESSION,
                         "FLEET_CHAT_DIR": e.store.chat_dir.to_string_lossy()});
        // agy takes no context at PostToolUse: what a call says is held for that conversation's next model call.
        let call = |conversation: &str| {
            let tool = json!({"toolCall": {"name": "run_command", "args": {"CommandLine": "true"}}});
            [("agy:PostToolUse", tool), ("agy:PreInvocation", json!({"invocationNum": 1}))]
                .map(|(event, mut payload)| {
                    payload["conversationId"] = json!(conversation);
                    payload["workspacePaths"] = json!([e.root.to_string_lossy()]);
                    let req = json!({"event": event, "payload": payload, "env": env});
                    let call = DutyCall { op: "hook.policy", request: req.as_object().unwrap(), caller: None,
                                          roster: &NoRoster, deadline: Instant::now() + Duration::from_secs(10) };
                    let answer = duty.call(&call).unwrap();
                    settle(&duty, &answer);
                    answer["action"].to_string()
                })
                .concat()
        };
        let said = call("helper");
        assert!(!said.contains("are you there"), "the subagent is told none of the seat's rows: {said}");
        let said = call(SESSION);
        assert!(said.contains("are you there"), "the seat's own next call says the row: {said}");
    }

    /// Were every call of a Devin seat unplaced (its store or its ids changed shape), its main agent would never be told a
    /// row at a call. Past `hooks.devin_unplaced_max_s` an unplaced call is the seat's own again, and it is said once.
    #[test]
    fn a_devin_seat_whose_calls_are_never_placed_hears_its_rows_past_the_bound() {
        let e = estate("devin-unplaced", json!({"chat.wake_coalesce_s": 0}));
        for r in ["main", "ops", &dm_room(SEAT)] {
            init_empty_room_at_eof(&e.store, r);
        }
        devin_store(&e);
        let (duty, _) = open_duty(&e);
        let bound = |s: u64| duty.set_devin_unplaced_max_s(s);
        let row = |text: &str, id: &str| append_row(&e.store, &dm_room(SEAT), "bob", text, id, Some(SEAT));
        let call = |id: &str| {
            let answer = hook_post(&duty, &e, "devin:PostToolUse", id).unwrap();
            settle(&duty, &answer);
            additional_context(&answer).unwrap_or_default()
        };
        row("are you there", "aaaabbbbcccc");
        bound(3600);
        assert_eq!(call("other-shape-1"), "", "inside the bound the row stays owed");
        bound(0);
        let late = call("other-shape-2");
        assert!(late.contains("are you there"), "past the bound the next call says the row: {late:?}");
        // A named subagent's call is held whatever the bound, and ends no spell: it proves nothing of the main agent.
        row("a second row", "ddddeeeeffff");
        assert_eq!(call("call-sub"), "");
        assert!(call("other-shape-3").contains("a second row"));
        let said = || duty.call(&DutyCall {
            op: "hook.stats",
            request: &Map::new(),
            caller: None,
            roster: &NoRoster,
            deadline: Instant::now() + Duration::from_secs(10),
        }).unwrap()["devin_unplaced"].clone();
        assert_eq!(said(), json!(1), "said once a spell");
        // The main agent's own call, placed, ends it: the next unplaced call begins another.
        call("call-main");
        bound(3600);
        row("a third row", "111122223333");
        assert_eq!(call("other-shape-4"), "", "a new spell starts its own clock");
        bound(0);
        assert!(call("other-shape-5").contains("a third row"));
        assert_eq!(said(), json!(2));
    }

    /// A Devin call that names no id cannot be placed, so it is an unplaced one: its rows stay owed inside
    /// `hooks.devin_unplaced_max_s` and are said past it.
    #[test]
    fn a_devin_call_that_names_no_id_is_an_unplaced_one() {
        let e = estate("devin-no-id", json!({"chat.wake_coalesce_s": 0}));
        for r in ["main", "ops", &dm_room(SEAT)] {
            init_empty_room_at_eof(&e.store, r);
        }
        devin_store(&e);
        append_row(&e.store, &dm_room(SEAT), "bob", "are you there", "aaaabbbbcccc", Some(SEAT));
        let (duty, _) = open_duty(&e);
        for (bound, says) in [(3600, false), (0, true)] {
            duty.set_devin_unplaced_max_s(bound);
            let answer = hook_post(&duty, &e, "devin:PostToolUse", "").unwrap();
            settle(&duty, &answer);
            let said = additional_context(&answer).unwrap_or_default();
            assert_eq!(said.contains("are you there"), says, "bound {bound}: {said:?}");
        }
    }

    #[test]
    fn quiet_seat_takes_fast_path_without_deferral_or_state_rewrite() {
        let e = estate("fast-path", json!({"chat.wake_coalesce_s": 0}));
        for r in ["main", "ops", "extra", "meld-0-standing-alice-bob", &dm_room(SEAT)] {
            init_empty_room_at_eof(&e.store, r);
        }
        let (duty, pass_calls) = open_duty(&e);

        // First PostToolUse defers (unpublished), runs boundary::pass once, and publishes a quiet proof.
        let ans1 = hook_post(&duty, &e, "PostToolUse", "toolu_q1").expect("first call must succeed");
        assert_eq!(additional_context(&ans1), None);
        settle(&duty, &ans1);
        assert_eq!(pass_calls.load(Ordering::SeqCst), 1, "first unpublished boundary runs pass once");

        let entry_path = entry_path(&e.root, SESSION);
        let entry = read_entry(&e.root);
        let quiet = entry.get("quiet").and_then(Value::as_object).expect(
            "quiet seat must publish non-null quiet proof {heads, valid_until}, not quiet: null",
        );
        assert!(
            quiet.get("heads").and_then(Value::as_str).is_some_and(|h| h.len() == 64),
            "quiet.heads must be a 64-hex sha256 digest: {quiet:?}"
        );
        let pub_at = entry["published_at"].as_f64().unwrap();
        let valid_until = quiet["valid_until"].as_f64().unwrap();
        assert!(valid_until > pub_at, "quiet.valid_until must be in the future: {quiet:?}");

        let ino_before = fs::metadata(&entry_path).unwrap().ino();

        // Subsequent PostToolUse and PostToolUseFailure calls must take the quiet fast path:
        // zero boundary::pass deferrals AND zero atomic state-file rewrites.
        for (ev, id) in [
            ("PostToolUse", "toolu_q2"),
            ("PostToolUse", "toolu_q3"),
            ("PostToolUseFailure", "toolu_q4"),
        ] {
            let ans = hook_post(&duty, &e, ev, id).expect("quiet fast-path call must succeed");
            assert_eq!(additional_context(&ans), None);
            settle(&duty, &ans);
        }
        assert_eq!(
            pass_calls.load(Ordering::SeqCst),
            1,
            "quiet seat must NOT defer into boundary::pass on subsequent PostToolUse / PostToolUseFailure calls"
        );
        assert_eq!(
            fs::metadata(&entry_path).unwrap().ino(),
            ino_before,
            "quiet fast path must NOT atomically rewrite the chat-delivery entry file"
        );
    }

    #[test]
    fn new_message_in_any_watched_room_breaks_quiet_and_delivers() {
        let e = estate("break-all-rooms", json!({"chat.wake_coalesce_s": 0}));
        let dm = dm_room(SEAT);
        let standing = "meld-0-standing-alice-bob";
        let all_rooms = [dm.as_str(), "main", "ops", standing, "extra"];
        for r in all_rooms {
            init_empty_room_at_eof(&e.store, r);
        }
        let (duty, pass_calls) = open_duty(&e);

        // Establish quiet proof.
        let warm = hook_post(&duty, &e, "PostToolUse", "toolu_w0").unwrap();
        settle(&duty, &warm);
        assert!(read_entry(&e.root)["quiet"].is_object(), "must start quiet");

        let cases: [(&str, &str, &str, Option<&str>); 5] = [
            (dm.as_str(), "dm wakeup payload", "aa0000000001", Some(SEAT)),
            ("main", "@alice [ACT] main room wakeup", "aa0000000002", None),
            ("ops", "@alice [ACT] home room wakeup", "aa0000000003", None),
            (standing, "@alice [ACT] standing room wakeup", "aa0000000004", None),
            ("extra", "@alice [ACT] rotated room wakeup", "aa0000000005", None),
        ];

        for (idx, (room, text, rid, dm_target)) in cases.iter().enumerate() {
            let calls_before = pass_calls.load(Ordering::SeqCst);
            let fast = hook_post(&duty, &e, "PostToolUse", &format!("toolu_fast_{idx}")).unwrap();
            assert_eq!(additional_context(&fast), None);
            settle(&duty, &fast);
            assert_eq!(
                pass_calls.load(Ordering::SeqCst),
                calls_before,
                "must be on quiet fast path before message arrives in {room}"
            );

            append_row(&e.store, room, "bob", text, rid, *dm_target);
            let wake = hook_post(&duty, &e, "PostToolUse", &format!("toolu_wake_{idx}")).unwrap();
            let ctx = additional_context(&wake)
                .unwrap_or_else(|| panic!("message in {room} must break quiet and deliver immediately"));
            assert!(ctx.contains(text), "delivered context for {room} must contain {text:?}: {ctx}");
            settle(&duty, &wake);

            let reprove = hook_post(&duty, &e, "PostToolUse", &format!("toolu_reprove_{idx}")).unwrap();
            assert_eq!(additional_context(&reprove), None);
            settle(&duty, &reprove);
            assert!(
                read_entry(&e.root)["quiet"].is_object(),
                "seat must return to quiet proof after {room} delivery settled"
            );
        }
    }

    #[test]
    fn partial_rotation_never_false_quiets_while_unread_room_unscanned() {
        let mut e = estate(
            "partial-rotation",
            json!({"chat.wake_coalesce_s": 0}),
        );
        e.store.boundary_rotate_rooms = 2;
        init_empty_room_at_eof(&e.store, "main");
        init_empty_room_at_eof(&e.store, "ops");
        for name in ["rot-01", "rot-02", "rot-03", "rot-04"] {
            init_empty_room_at_eof(&e.store, name);
        }
        append_row(&e.store, "rot-05", "bob", "@alice [ACT] late rotation message", "bb0000000001", None);
        set_cursors_at(&e.store, "rot-05", 0);

        let (duty, pass_calls) = open_duty(&e);

        let mut delivered = false;
        for i in 0..6 {
            let ans = hook_post(&duty, &e, "PostToolUse", &format!("toolu_rot_{i}")).unwrap();
            if let Some(ctx) = additional_context(&ans) {
                if ctx.contains("late rotation message") {
                    delivered = true;
                }
            }
            settle(&duty, &ans);
            if !delivered {
                assert!(
                    read_entry(&e.root)["quiet"].is_null(),
                    "must NEVER publish quiet proof before unscanned unread room rot-05 is reached (step {i})"
                );
            }
        }
        assert!(delivered, "unread message in rot-05 must be delivered across rotation");

        for i in 0..6 {
            let ans = hook_post(&duty, &e, "PostToolUse", &format!("toolu_sweep_{i}")).unwrap();
            settle(&duty, &ans);
            if read_entry(&e.root)["quiet"].is_object() {
                break;
            }
        }
        assert!(read_entry(&e.root)["quiet"].is_object(), "seat must become quiet once all rooms are swept");

        let calls_at_quiet = pass_calls.load(Ordering::SeqCst);
        let fast = hook_post(&duty, &e, "PostToolUse", "toolu_rot_fast").unwrap();
        settle(&duty, &fast);
        assert_eq!(pass_calls.load(Ordering::SeqCst), calls_at_quiet, "quiet fast path must avoid deferral");

        append_row(&e.store, "rot-05", "bob", "@alice [ACT] post-quiet rotated msg", "bb0000000002", None);
        let wake = hook_post(&duty, &e, "PostToolUse", "toolu_rot_wake").unwrap();
        let ctx = additional_context(&wake).expect("new message in rotated room rot-05 must deliver immediately");
        assert!(ctx.contains("post-quiet rotated msg"), "{ctx}");
        settle(&duty, &wake);
    }

    #[test]
    fn coalesce_held_fyi_bounds_quiet_valid_until_and_delivers_when_ripe() {
        // append_row dates the row by the real clock and the pass judges its age by it, so a look a busy box holds back past
        // the window asks about a row that is ripe by then, and delivers it (land-gate reds job_b9edfc73a97334c231475dda,
        // job_e96b49dafbfa9b4fd04fca51). The look below counts only when it ended while the row was still young. The tight
        // window bound is pinned against the test's OWN clock through boundary::hold_until; the e2e window stays well under
        // QUIET_TTL_S (30 s), so valid_until still names the ripen instant and never the TTL.
        const WINDOW_S: i64 = 10;
        let young_look = || {
            let e = estate("coalesce-ripe", json!({"chat.wake_coalesce_s": WINDOW_S}));
            init_empty_room_at_eof(&e.store, "main");
            init_empty_room_at_eof(&e.store, "ops");
            // Whole seconds, truncated, as the row's ts is: read before the append, so the row is never older than this.
            let dated = fleetd_infra::time::UtcTimestamp::now().unwrap().unix_parts().0;
            append_row(&e.store, "ops", "bob", "@alice [FYI] deploy finished smoothly", "cc0000000001", None);
            set_cursors_at(&e.store, "ops", 0);
            let (duty, _pass_calls) = open_duty(&e);
            let ans = hook_post(&duty, &e, "PostToolUse", "toolu_coal_1").unwrap();
            let young = fleetd_infra::time::UtcTimestamp::now().unwrap().unix_parts().0 < dated + WINDOW_S;
            young.then_some((e, duty, ans))
        };
        let (e, duty, ans1) = (0..10).find_map(|_| young_look()).expect("one look in ten ends while its row is young");

        // The window itself, no real-clock race: a row 1 s old is held until it leaves the window; a row past the window
        // is not held. `hold_until` is the predicate the pass judges with (fleetd-chat boundary.rs).
        let settings = e.store.settings();
        let names = fleetd_chat::deliverable::seat_names(SEAT, &fleetd_chat::delivery::seat_scope(&e.store, SEAT));
        let now_i = fleetd_infra::time::UtcTimestamp::now().unwrap().unix_parts().0;
        let now = fleetd_infra::time::UtcTimestamp::from_unix_parts(now_i, 0).unwrap().as_unix_f64();
        let ts_of = |unix_s: i64| fleetd_infra::time::UtcTimestamp::from_unix_parts(unix_s, 0).unwrap().format_utc_seconds();
        let row_at = |unix_s: i64| -> fleetd_chat::render::Row {
            json!({"ts": ts_of(unix_s), "from": "bob", "text": "@alice [FYI] deploy finished smoothly", "id": "cc0000000001"})
                .as_object()
                .unwrap()
                .clone()
        };
        assert_eq!(
            fleetd_chat::boundary::hold_until(&settings, &[row_at(now_i - 1)], &names, now),
            Some(now + WINDOW_S as f64 - 1.0),
            "a 1 s old FYI row is held until it leaves the window"
        );
        assert_eq!(
            fleetd_chat::boundary::hold_until(&settings, &[row_at(now_i - WINDOW_S - 1)], &names, now),
            None,
            "a row past chat.wake_coalesce_s is not held"
        );

        assert_eq!(additional_context(&ans1), None, "young FYI row should be coalesce-held");
        settle(&duty, &ans1);

        let entry = read_entry(&e.root);
        let quiet = entry
            .get("quiet")
            .and_then(Value::as_object)
            .expect("coalesce-held FYI boundary must publish bounded quiet proof");
        let pub_at = entry["published_at"].as_f64().unwrap();
        let valid_until = quiet["valid_until"].as_f64().unwrap();
        assert!(
            valid_until > pub_at && valid_until <= pub_at + WINDOW_S as f64 + 0.5,
            "coalesce-held quiet valid_until must be bounded by ripen time (~{WINDOW_S}s), not QUIET_TTL_S 30s: {entry}"
        );

        // Backdate the FYI row's `ts` in ops.jsonl past the window and expire `quiet.valid_until` with it, so the next
        // hook call exercises the exact `defer("ripe")` -> ripe FYI delivery path without sleeping.
        let now_s = fleetd_infra::time::UtcTimestamp::now().unwrap().unix_parts().0;
        let ripe_ts = ts_of(now_s - WINDOW_S - 1);
        let ops_path = e.store.room_path("ops");
        let mut row: Value = serde_json::from_str(fs::read_to_string(&ops_path).unwrap().trim()).unwrap();
        row["ts"] = json!(ripe_ts);
        let mut line = serde_json::to_vec(&row).unwrap();
        line.push(b'\n');
        fs::write(&ops_path, &line).unwrap();
        let mut aged_entry = entry.clone();
        aged_entry["quiet"]["valid_until"] = json!(valid_until - (WINDOW_S as f64 + 1.0));
        fs::write(entry_path(&e.root, SESSION), serde_json::to_vec(&aged_entry).unwrap()).unwrap();

        let ans2 = hook_post(&duty, &e, "PostToolUse", "toolu_coal_2").unwrap();
        let ctx = additional_context(&ans2).expect("FYI row must deliver once coalesce window ripens");
        assert!(ctx.contains("deploy finished smoothly"), "{ctx}");
        settle(&duty, &ans2);
    }

    #[test]
    fn heads_watches_rooms_and_dm_logs_and_matches_expected_digest() {
        let chat = std::env::temp_dir().join(format!("fleetd-hooks-heads-{}", std::process::id()));
        let _ = fs::remove_dir_all(&chat);
        fs::create_dir_all(chat.join("dm")).unwrap();
        fs::write(chat.join("main.jsonl"), b"{}\n").unwrap();
        fs::write(chat.join("notes.txt"), b"ignored").unwrap();
        fs::write(chat.join("Odd.Name.jsonl"), b"").unwrap();
        let st = |name: &str| {
            let m = fs::metadata(chat.join(name)).unwrap();
            format!("{} {} {}", m.dev(), m.ino(), m.size())
        };
        let want_main = format!("F main.jsonl {}\n", st("main.jsonl"));
        assert_eq!(heads(&chat), Some(fleetd_infra::crypto::sha256_hex(want_main.as_bytes())));
        let before = heads(&chat);
        fs::write(chat.join("dm").join("k1.jsonl"), b"x\n").unwrap();
        let after_dm = heads(&chat);
        assert_ne!(after_dm, before, "new dm log must move heads");
        let want_both = format!("F dm/k1.jsonl {}\nF main.jsonl {}\n", st("dm/k1.jsonl"), st("main.jsonl"));
        assert_eq!(after_dm, Some(fleetd_infra::crypto::sha256_hex(want_both.as_bytes())));
        fs::OpenOptions::new().append(true).open(chat.join("dm").join("k1.jsonl")).unwrap().write_all(b"y\n").unwrap();
        assert_ne!(heads(&chat), after_dm, "appending to an existing dm log must move heads");
        forget_watch(&chat);
        let _ = fs::remove_dir_all(&chat);
    }

    fn thread_rchar_bytes() -> u64 {
        let text = fs::read_to_string("/proc/thread-self/io").unwrap_or_default();
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("rchar:") {
                if let Ok(v) = rest.trim().parse::<u64>() {
                    return v;
                }
            }
        }
        0
    }

    fn hook_subagent_post(
        duty: &HooksDuty,
        e: &Estate,
        tool_use_id: &str,
        agent_id: &str,
        transcript: &Path,
    ) -> Result<Value, Refusal> {
        let mut req = Map::new();
        req.insert("event".into(), json!("PostToolUse"));
        req.insert(
            "payload".into(),
            json!({
                "hook_event_name": "PostToolUse",
                "session_id": SESSION,
                "agent_id": agent_id,
                "agent_transcript_path": transcript.to_string_lossy(),
                "cwd": e.root.to_string_lossy(),
                "tool_name": "Bash",
                "tool_use_id": tool_use_id,
                "tool_input": { "command": "true" },
                "tool_response": { "stdout": "", "stderr": "" },
            }),
        );
        req.insert(
            "env".into(),
            json!({
                "HOME": e.root.to_string_lossy(),
                "FLEET_CHAT_NAME": SEAT,
                "FLEET_CHAT_DIR": e.store.chat_dir.to_string_lossy(),
            }),
        );
        duty.call(&DutyCall {
            op: "hook.policy",
            request: &req,
            caller: None,
            roster: &NoRoster,
            deadline: Instant::now() + Duration::from_secs(10),
        })
    }

    #[test]
    fn saecho_post_tool_use_advances_cursor_and_second_call_reads_under_4kb() {
        let e = estate("saecho-cursor", json!({}));
        let (duty, _) = open_duty(&e);

        // Seed chat-delivery publication for the seat so chat_delivery.ts enters the sidechain saecho arm.
        let seed = hook_post(&duty, &e, "PostToolUse", "toolu_seed").unwrap();
        settle(&duty, &seed);

        // Build a ~1 MiB subagent transcript containing a direct human owner message.
        let transcript = e.root.join("agent-ag1.jsonl");
        let typed_ts = fleetd_infra::time::UtcTimestamp::now().unwrap().format_utc_seconds();
        let mut raw = format!(
            "{}\n",
            json!({
                "type": "user",
                "timestamp": typed_ts,
                "origin": { "kind": "human" },
                "message": {
                    "role": "user",
                    "content": "The user sent a new message while you were working:\nplease check gate 2",
                },
            })
        );
        let pad_line = format!("{}\n", json!({ "type": "assistant", "text": "x".repeat(4000) }));
        while raw.len() < 1_048_576 {
            raw.push_str(&pad_line);
        }
        fs::write(&transcript, &raw).unwrap();
        let meta = fs::metadata(&transcript).unwrap();
        let tlen = meta.len();
        let tino = meta.ino();

        // Call 1: echoes the fresh owner message to the parent seat's DM lane and advances cursor.
        let ans1 = hook_subagent_post(&duty, &e, "toolu_sa_1", "ag1", &transcript).unwrap();
        settle(&duty, &ans1);

        // Call 2 with nothing new appended: must NOT re-scan the 1 MiB transcript (< 4 KiB rchar).
        let r0 = thread_rchar_bytes();
        let ans2 = hook_subagent_post(&duty, &e, "toolu_sa_2", "ag1", &transcript).unwrap();
        settle(&duty, &ans2);
        let delta = thread_rchar_bytes().saturating_sub(r0);
        eprintln!("MEASURE saecho_second_post_tool_use_rchar={delta} B (transcript_len={tlen} B)");

        assert!(
            delta < 4_096,
            "second PostToolUse with nothing new must read < 4 KiB, got {delta} B (transcript_len={tlen} B)"
        );
        assert_eq!(
            crate::settle::lifecycle::echo_cursor(&e.store.chat_dir, "ag1", SESSION),
            (tlen, tino),
            "saecho cursor must advance to EOF after echoing owner text"
        );
        let dm_room = fleetd_chat::store::dm_room(SEAT);
        let dm_path = e.store.room_path(&dm_room);
        let dm_body = fs::read_to_string(&dm_path).expect("DM lane must receive sa-echo row");
        let rows: Vec<Value> = dm_body
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(rows.len(), 1, "owner text must be echoed once, not duplicated: {rows:?}");
        assert_eq!(rows[0]["from"], json!("sa-echo"));
        let dm_text = rows[0]["text"].as_str().unwrap_or("");
        assert!(
            dm_text.contains(&format!("typed {typed_ts}")) && dm_text.contains("please check gate 2"),
            "DM body must carry typed timestamp and owner text: {}",
            rows[0]
        );
    }

    #[test]
    fn heads_ignores_non_jsonl_churn_and_updates_single_room_incrementally() {
        let chat = std::env::temp_dir().join(format!("fleetd-hooks-heads-incr-{}", std::process::id()));
        let _ = fs::remove_dir_all(&chat);
        fs::create_dir_all(chat.join("dm")).unwrap();
        for i in 0..20 {
            fs::write(chat.join(format!("r{i:02}.jsonl")), format!("{}\n", serde_json::json!({"n": i}))).unwrap();
        }
        fs::write(chat.join("dm.jsonl"), b"{\"root\":true}\n").unwrap();
        fs::write(chat.join("dm").join("seat-a.jsonl"), b"{\"dm\":1}\n").unwrap();

        let counts = |dir: &Path| -> (usize, usize) {
            let slot = watches()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .find(|(p, _)| p == dir)
                .map(|(_, s)| Arc::clone(s))
                .expect("watch registered");
            let w = slot.lock().unwrap_or_else(|e| e.into_inner());
            (w.full_scans, w.incremental_updates)
        };
        let assert_matches_full = |dir: &Path, label: &str| {
            let (got_h, got_stamps) = heads_snapshot(dir).expect("heads_snapshot");
            let (want_h, want_stamps, _) = scan_heads(dir).expect("scan_heads");
            assert_eq!(got_h, want_h, "digest mismatch at {label}");
            assert_eq!(*got_stamps, want_stamps, "stamps mismatch at {label}");
        };

        // 1. Cold scan registers watch and matches full scan_heads.
        assert_matches_full(&chat, "cold");
        #[cfg(target_os = "linux")]
        assert_eq!(counts(&chat), (1, 0), "cold scan must run exactly 1 full scan");

        // 2. Non-.jsonl churn (stopbeacons, locks, roster, invalid room names) must NOT trigger any rescan.
        let before_churn = heads(&chat);
        fs::write(chat.join("demo-proj.stopbeacon.seat-a.1234"), b"arm\n").unwrap();
        fs::write(chat.join("demo-proj.stopbeacon.seat-a.1234.arm"), b"1\n").unwrap();
        fs::write(chat.join(".roster.json"), b"{}\n").unwrap();
        fs::write(chat.join("r00.jsonl.lock"), b"").unwrap();
        fs::write(chat.join("Odd.Room.jsonl"), b"ignored\n").unwrap();
        fs::remove_file(chat.join("r00.jsonl.lock")).unwrap();
        let after_churn = heads(&chat);
        assert_eq!(after_churn, before_churn, "non-room churn must keep heads identical");
        #[cfg(target_os = "linux")]
        assert_eq!(counts(&chat), (1, 0), "non-room churn must trigger 0 full scans and 0 incremental updates");

        // 3. Single-room append updates incrementally without a full directory rescan.
        fs::OpenOptions::new()
            .append(true)
            .open(chat.join("r07.jsonl"))
            .unwrap()
            .write_all(b"{\"n\":700}\n")
            .unwrap();
        assert_matches_full(&chat, "single-room-append");
        #[cfg(target_os = "linux")]
        assert_eq!(counts(&chat), (1, 1), "single room append must take incremental path");

        // 4. Create, dm append, rename, and delete in one batch stay exact via incremental path.
        fs::write(chat.join("z_new.jsonl"), b"{\"fresh\":1}\n").unwrap();
        fs::OpenOptions::new()
            .append(true)
            .open(chat.join("dm").join("seat-a.jsonl"))
            .unwrap()
            .write_all(b"{\"dm\":2}\n")
            .unwrap();
        fs::rename(chat.join("r01.jsonl"), chat.join("r99.jsonl")).unwrap();
        fs::remove_file(chat.join("r02.jsonl")).unwrap();
        assert_matches_full(&chat, "create-dm-rename-delete");
        #[cfg(target_os = "linux")]
        assert_eq!(counts(&chat), (1, 2), "room create/dm/rename/delete must stay incremental");

        // 5. Introducing a symlink falls back to full uncached scan so target-file changes remain visible.
        fs::remove_file(chat.join("r03.jsonl")).unwrap();
        std::os::unix::fs::symlink(chat.join("r04.jsonl"), chat.join("r03.jsonl")).unwrap();
        assert_matches_full(&chat, "symlink-fallback");
        #[cfg(target_os = "linux")]
        assert_eq!(counts(&chat), (2, 2), "symlink must fall back to full uncached scan");

        forget_watch(&chat);
        let _ = fs::remove_dir_all(&chat);
    }

    // danger: reached-people: rows sent to a pace-rested seat while it works are lost and every tool call logs cant-tell
    #[test]
    fn a_pace_rested_seat_receives_rows_and_emits_no_cant_tell_friction() {
        let e = estate("pace-rest", json!({"chat.wake_coalesce_s": 0}));
        for r in ["main", "ops", &dm_room(SEAT)] { init_empty_room_at_eof(&e.store, r); }
        let (duty, pass_calls) = open_duty(&e);

        let warm = hook_post(&duty, &e, "PostToolUse", "toolu_pace_0").unwrap();
        settle(&duty, &warm);
        let mut stale = read_entry(&e.root);
        stale["seat_until"] = json!(1.0);
        fs::write(entry_path(&e.root, SESSION), serde_json::to_vec(&stale).unwrap()).unwrap();

        let now = fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64();
        let rest_file = fleetd_seats::lifecycle::rest_path(&e.root, SEAT);
        fs::create_dir_all(rest_file.parent().unwrap()).unwrap();
        fs::write(&rest_file, json!({"v": 1, "seat": SEAT, "by": "fleet-autoswitch", "role": "derived", "because": "codex pace", "answers_only": true, "at": now - 60.0, "until": now + 3600.0, "ended": null}).to_string()).unwrap();

        let ans1 = hook_post(&duty, &e, "PostToolUse", "toolu_pace_1").unwrap();
        assert_eq!(additional_context(&ans1), None, "pace-rested quiet call must emit no deferral note: {ans1}");
        settle(&duty, &ans1);
        let entry = read_entry(&e.root);
        assert_eq!(entry["held"], json!(false), "answers_only pace rest is not a whole delivery hold: {entry}");
        assert!(entry["quiet"].is_object(), "pace-rested quiet call must publish a quiet proof: {entry}");

        let calls = pass_calls.load(Ordering::SeqCst);
        let ans2 = hook_post(&duty, &e, "PostToolUse", "toolu_pace_2").unwrap();
        assert_eq!(additional_context(&ans2), None);
        settle(&duty, &ans2);
        assert_eq!(pass_calls.load(Ordering::SeqCst), calls, "quiet pace-rested call must take fast path");

        append_row(&e.store, &dm_room(SEAT), "bob", "check commit deadbeef1 before landing", "ee1478700001", Some(SEAT));
        let ans3 = hook_post(&duty, &e, "PostToolUse", "toolu_pace_3").unwrap();
        let ctx = additional_context(&ans3).expect("row sent while pace-rested seat works must deliver");
        assert!(ctx.contains("check commit deadbeef1 before landing"), "{ctx}");
        settle(&duty, &ans3);

        let friction = fs::read_to_string(e.root.join(".state/friction.jsonl")).unwrap_or_default();
        assert!(!friction.contains("cant-tell.chat-delivery"), "must record zero cant-tell friction: {friction}");
    }

    // danger: reached-people: a lead's STOP never reaches a resting seat and every tool call logs cant-tell friction
    #[test]
    fn a_whole_rested_seat_holds_peer_rows_delivers_lead_control_and_emits_no_cant_tell() {
        let e = estate("whole-rest", json!({"chat.wake_coalesce_s": 0, "seats.integrator_seat": "lead"}));
        for r in ["main", "ops", &dm_room(SEAT)] { init_empty_room_at_eof(&e.store, r); }
        let (duty, pass_calls) = open_duty(&e);

        let now = fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64();
        let rest_file = fleetd_seats::lifecycle::rest_path(&e.root, SEAT);
        fs::create_dir_all(rest_file.parent().unwrap()).unwrap();
        let write_rest = |ended: Value| {
            fs::write(&rest_file, json!({"v": 1, "seat": SEAT, "by": "lead", "role": "integrator", "because": "whole rest", "at": now - 60.0, "until": now + 3600.0, "ended": ended}).to_string()).unwrap();
        };
        write_rest(Value::Null);

        append_row(&e.store, "ops", "bob", "@alice [ACT] ordinary work held by rest", "ee1478700010", None);
        let ans1 = hook_post(&duty, &e, "PostToolUse", "toolu_rest_1").unwrap();
        assert_eq!(additional_context(&ans1), None, "whole rest must hold peer row with no deferral note: {ans1}");
        settle(&duty, &ans1);
        let entry = read_entry(&e.root);
        assert_eq!(entry["held"], json!(true), "whole rest publishes held=true: {entry}");
        assert!(entry["quiet"].is_object(), "whole rest must publish resting quiet proof: {entry}");

        let calls = pass_calls.load(Ordering::SeqCst);
        let ans2 = hook_post(&duty, &e, "PostToolUse", "toolu_rest_2").unwrap();
        assert_eq!(additional_context(&ans2), None);
        settle(&duty, &ans2);
        assert_eq!(pass_calls.load(Ordering::SeqCst), calls, "whole-rested quiet call must take restingQuiet fast path");

        append_row(&e.store, "ops", "lead", "@alice STOP hold your push", "ee1478700011", None);
        let ans3 = hook_post(&duty, &e, "PostToolUse", "toolu_rest_3").unwrap();
        let ctx3 = additional_context(&ans3).expect("lead STOP must deliver through a whole rest");
        assert!(ctx3.contains("STOP hold your push") && !ctx3.contains("ordinary work held by rest"), "{ctx3}");
        settle(&duty, &ans3);

        let ans4 = hook_post(&duty, &e, "PostToolUse", "toolu_rest_4").unwrap();
        assert_eq!(additional_context(&ans4), None, "STOP must not repeat and held peer row must stay held: {ans4}");
        settle(&duty, &ans4);

        write_rest(json!({"at": now, "by": "lead", "role": "integrator", "because": "resumed"}));
        let ans5 = hook_post(&duty, &e, "PostToolUse", "toolu_rest_5").unwrap();
        let ctx5 = additional_context(&ans5).expect("held peer row must deliver once rest ends");
        assert!(ctx5.contains("ordinary work held by rest") && !ctx5.contains("STOP hold your push"), "{ctx5}");
        settle(&duty, &ans5);

        let friction = fs::read_to_string(e.root.join(".state/friction.jsonl")).unwrap_or_default();
        assert!(!friction.contains("cant-tell.chat-delivery"), "must record zero cant-tell friction: {friction}");
    }

    #[test]
    fn a_row_addressed_to_a_native_helper_by_its_short_form_reaches_it_at_its_own_call() {
        let e = estate("helper-native-short", json!({"chat.wake_coalesce_s": 0}));
        let (duty, _passes) = open_duty(&e);
        let seed = hook_post(&duty, &e, "PostToolUse", "toolu_seed").unwrap();
        settle(&duty, &seed);

        let to = "agent-runner-of-the-long-night";
        let short = fleetd_chat::render::helper_short_id(SEAT, to);
        assert_eq!(short, "agent-runner", "the label a read prints is the first 12 characters: {short}");
        let ts = fleetd_infra::time::UtcTimestamp::now().unwrap().format_utc_seconds();
        let lane = e.store.room_path(&fleetd_chat::store::dm_room(SEAT));
        let row = json!({"ts": ts, "from": "bob/helper/caller", "helper": "caller", "helper_to": short, "text": "come look", "id": "ff5500000001"});
        let mut line = serde_json::to_vec(&row).unwrap();
        line.push(b'\n');
        std::io::Write::write_all(&mut fs::OpenOptions::new().create(true).append(true).open(&lane).unwrap(), &line).unwrap();

        // The helper's own call: a native subagent, so the payload carries `agent_id` and no `FLEET_HELPER_AGENT`.
        let transcript = e.root.join("agent-agent-runner-of-the-long-night.jsonl");
        let ans = hook_subagent_post(&duty, &e, "toolu_helper_1", to, &transcript).unwrap();
        let ctx = additional_context(&ans).unwrap_or_default();
        assert!(ctx.contains("ff5500000001"), "a row addressed to this helper by its short form reaches it: {ans}");
        settle(&duty, &ans);

        // Its next call has no row waiting, so it is said nothing again.
        let again = hook_subagent_post(&duty, &e, "toolu_helper_2", to, &transcript).unwrap();
        let ctx2 = additional_context(&again).unwrap_or_default();
        assert!(!ctx2.contains("ff5500000001"), "a row is said once: {again}");
        settle(&duty, &again);
    }

}
