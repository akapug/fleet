//! The chat-delivery seam: what this engine does past `chat_delivery.ts`'s deferrals, as gen3's does with no Python front
//! (gen3 `rungs/mod.rs` `native_past_deferral` and `stopguard.rs` `build_chat_delivery_after_effect`, task/13218).
//!
//! The rule says nothing itself: it abstains where the published entry proves the boundary quiet and defers every other
//! boundary (`not_moved:chat-delivery.<why>`). In gen3 such a deferral went to a Python front; with none attached, gen3's
//! engine runs the tool boundary's delivery itself, and gen5 has no Python front at all. So a deferral in
//! [`NATIVE_REASONS`] is answered by the chat duty's pass ([`ChatBoundary`], wired in by the front, which owns both
//! crates): its line as the rung's note, or silence. The beat (`touch_seen`), the entry and the cursor moves the pass staged
//! (`chat_delivery_spend`, run by [`ChatBoundary::spend`]) are the answer's After effects: they settle with it, and a call
//! left unanswered commits none of them, so the rows it would have said stay owed.
//! A cause the pass defers keeps the call's deferral, its reason carrying the cause (`chat-delivery.owed.discharge`).
//!
//! Every deferred PostToolUse / PostToolUseFailure the seam answers publishes the conversation's entry (`publish.entry_path`,
//! gen3 `fleetd-chat/src/entry.rs`) as an after effect, carrying the pass's `quiet` proof (`{heads, valid_until}`) when every
//! watched room owed nothing with no moves or discharge, so subsequent quiet boundaries abstain in `chat_delivery.ts` without
//! deferring into `boundary::pass` or rewriting the entry file.

use crate::host::{Effect, Fault, RuleAnswer, RuleVerdict};
use fleetd_chat::boundary::RoomStamps;
use fleetd_chat::render::{self, Index, Row, Verifier, ID_SHOWN};
use fleetd_chat::store::{dm_room, ChatStore, DM_PREFIX};
use fleetd_chat::{cursor, delivery};
use fleetd_infra::wait::{Signal, Waiter};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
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
/// The deferrals the pass answers (gen3 `NATIVE_CHAT_DELIVERY_REASONS`, no front). A closed set: an unknown deferral
/// never falls through to the pass's quiet.
pub const NATIVE_REASONS: &[&str] = &["chat-dir", "discharge", "heads", "key", "owed", "ripe", "rest", "seat", "stale", "unpublished"];
/// `chat_delivery.SNAPSHOT_VERSION`.
pub const SNAPSHOT_VERSION: i64 = 1;
/// `chat_delivery.SEAT_TTL_S`.
pub const SEAT_TTL_S: f64 = 120.0;
/// `chat_delivery.QUIET_TTL_S`.
pub const QUIET_TTL_S: f64 = fleetd_chat::boundary::QUIET_TTL_S;
/// `chat_delivery.SETTLES_KEPT`: latest boundary passes retained in the entry's `settles` ring.
pub const SETTLES_KEPT: usize = 8;

/// One boundary as the pass reads it.
pub struct BoundaryAsk<'a> {
    pub seat: &'a str,
    /// The conversation's chat session (`seat.chat_session`), or none.
    pub session: Option<&'a str>,
    /// The caller's working directory, whose project room is the seat's primary room.
    pub cwd: Option<&'a str>,
    /// A subagent's boundary.
    pub sidechain: bool,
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
    /// The seat's rest stands (gen3 `hold.held`, [`crate::facts::seat::rest_held`]): the hold that keeps the pass off.
    pub held: bool,
    pub global_dir: &'a Path,
    pub now: f64,
    /// The hook call's payload (`tool_name`, `tool_input`, `tool_response`) for `boundary.discharge`.
    pub payload: Option<&'a Map<String, Value>>,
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
            // Capture room-log heads BEFORE discharge and pass so any concurrent write invalidates the next boundary.
            let before = (!resting && !call.sidechain).then(|| heads_snapshot(seam.0.chat_dir())).flatten();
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
                resting,
                stamps: before.as_ref().map(|(_, s)| s.as_ref()),
            });
            let mut effects = vec![Effect { op: "touch_seen".into(), args: json!({ "path": pass.seen.to_string_lossy() }) }];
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
                    if !resting && !call.sidechain && !discharged && pass.moves.is_empty() {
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
    }
    if resolved && !matches!(answer.verdict, RuleVerdict::CannotDecide { .. }) {
        if let Some(effect) = publish(seam, call, quiet.as_ref().map(|(h, u)| (h.as_str(), *u))) {
            answer.effects.push(effect);
        }
    }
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

// ---------------------------------------------------------------------------
// Room-log heads digest + inotify watch (gen3 fleetd-rulehost chat_delivery_facts.rs)
// ---------------------------------------------------------------------------

fn room_name_ok(room: &[u8]) -> bool {
    !room.is_empty() && room.len() <= 60 && room.first() != Some(&b'-') && room.last() != Some(&b'-')
        && room.iter().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
}

fn scan_heads(chat_dir: &Path) -> Option<(String, RoomStamps, bool)> {
    let (mut linked, mut lines, mut stamps) = (false, Vec::<Vec<u8>>::new(), BTreeMap::new());
    for (sub, prefix) in [("", &b""[..]), ("dm/", &b"dm-"[..])] {
        let dir = if sub.is_empty() { chat_dir.to_path_buf() } else { chat_dir.join("dm") };
        let listing = match fs::read_dir(&dir) {
            Ok(l) => l,
            Err(e) if !sub.is_empty() && e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return None,
        };
        for item in listing {
            let item = item.ok()?;
            let name = item.file_name().as_bytes().to_vec();
            let Some(stem) = name.strip_suffix(b".jsonl") else { continue };
            let full = [prefix, stem].concat();
            if !room_name_ok(&full) { continue; }
            let room = String::from_utf8_lossy(&full).into_owned();
            let mut line = [format!("F {sub}").as_bytes(), &name].concat();
            linked |= item.file_type().map_or(true, |t| t.is_symlink());
            match fs::metadata(dir.join(std::ffi::OsStr::from_bytes(&name))) {
                Ok(st) => {
                    line.extend_from_slice(format!(" {} {} {}\n", st.dev(), st.ino(), st.size()).as_bytes());
                    stamps.insert(room, Some((st.dev(), st.ino(), st.size())));
                }
                Err(_) => {
                    line.extend_from_slice(b" -\n");
                    stamps.insert(room, None);
                }
            }
            lines.push(line);
        }
    }
    lines.sort();
    Some((fleetd_infra::crypto::sha256_hex(&lines.concat()), stamps, linked))
}

struct ChatWatch {
    waiter: Waiter,
    real: PathBuf,
    dir_id: (u64, u64),
    dm: PathBuf,
    dm_id: Option<(u64, u64)>,
    cached: Option<(String, Arc<RoomStamps>)>,
    dirty: bool,
    broken: bool,
}

impl ChatWatch {
    fn open(chat_dir: &Path) -> Option<ChatWatch> {
        let (real, mut waiter) = (fs::canonicalize(chat_dir).ok()?, Waiter::new(8192).ok()?);
        let st = fs::metadata(&real).ok()?;
        waiter.watch_dir(&real).ok()?;
        let dm = real.join("dm");
        let mut w = ChatWatch { waiter, real, dir_id: (st.dev(), st.ino()), dm, dm_id: None, cached: None, dirty: true, broken: false };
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
        if !signals.is_empty() {
            self.dirty = true;
            for sig in &signals {
                match sig {
                    Signal::Overflow => dm_moved = true,
                    Signal::Dir { dir, name, .. }
                        if (dir == &self.real && name.as_deref() == Some(std::ffi::OsStr::new("dm")))
                            || (dir == &self.dm && !self.waiter.watching(&self.dm)) =>
                    {
                        dm_moved = true;
                    }
                    _ => {}
                }
            }
        }
        if !self.waiter.watching(&self.real) {
            self.broken = true;
            return;
        }
        if dm_moved || fs::metadata(&self.dm).ok().filter(|m| m.is_dir()).map(|m| (m.dev(), m.ino())) != self.dm_id {
            self.dirty = true;
            self.watch_dm();
        }
    }

    fn refresh(&mut self, chat_dir: &Path) -> Option<(String, Arc<RoomStamps>)> {
        let (digest, stamps, linked) = scan_heads(chat_dir)?;
        let snap = (digest, Arc::new(stamps));
        self.dirty = false;
        self.cached = (!linked).then(|| snap.clone());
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
    if let Some(held) = w.cached.as_ref().filter(|_| !w.dirty) {
        return Some(held.clone());
    }
    w.refresh(chat_dir)
}

/// Digest of every room log under `chat_dir` (`*.jsonl` and `dm/*.jsonl`), matching gen3 `chat_delivery_facts::heads`.
/// Kept in memory while the kernel inotify watch reports no changes under `chat_dir` or `chat_dir/dm`.
pub fn heads(chat_dir: &Path) -> Option<String> {
    heads_snapshot(chat_dir).map(|(h, _)| h)
}

// ---------------------------------------------------------------------------
// `boundary.discharge` (gen3 fleetd/chatread/boundary.py:663-818, a739d22433 / 384e48a005)
// ---------------------------------------------------------------------------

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

fn read_argv(raw: &str) -> Option<Vec<String>> {
    fn base(p: &str) -> &str { p.rsplit('/').next().unwrap_or(p) }
    let command = raw.replace("\\\n", "");
    if command.contains(['\n', '$', '`']) { return None; }
    let words = shlex_words(&command)?;
    if words.iter().any(|w| !w.is_empty() && w != "|" && w.chars().all(|c| PUNCT.contains(c))) { return None; }
    let mut stages: Vec<Vec<String>> = vec![Vec::new()];
    for w in words {
        if w == "|" { stages.push(Vec::new()); } else { stages.last_mut()?.push(w); }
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
    found.into_iter().filter(|n| !n.is_empty() && store.room_path(n).exists()).collect()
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
    let rendered = render::fmt(row, verifier, Some(idx), None);
    let rbytes = rendered.as_bytes();
    let label = if room.starts_with(DM_PREFIX) { "dm" } else { room };
    let b = text.as_bytes();
    let check_after = |at: usize| -> bool {
        spaced_match(&b[at..], rbytes).is_some_and(|n| matches!(b.get(at + n), None | Some(b'\n')))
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
    let Some((text, stderr, words)) = tool_result(payload) else { return false };
    let root = seam.0.state_root().unwrap_or(global_dir);
    // Bind the fleet global dir so `seats.key_dir` resolves there as the front's own store does (a fresh install keeps
    // its seat keys under <fleet global>/keys, with no gen3 deploy link from the state root).
    let store = ChatStore::new(seam.0.chat_dir(), root).with_settings_root(global_dir);
    let settings = store.settings();
    if !settings.flag("pull_delivery.hook_shown")
        || (text.len() + stderr.len()) as i64 > settings.int("pull_delivery.hook_shown_bytes")
    {
        return false;
    }
    let ids = shown_ids(text);
    if ids.is_empty() { return false; }
    let own = cwd
        .and_then(|cwd| fleetd_chat::readop::room_of(&store.global_dir, cwd))
        .unwrap_or_else(|| "main".to_string());
    let scan = settings.usize("chat.scan_cap_bytes");
    let passes = settings.int("chat.delivery_passes").max(0) as usize;
    let start = json!({"off": 0});
    let mut crossed_any = false;
    for room in named_rooms(&store, &words, text, &own, seat) {
        if cursor::checked(&store, &room, seat, Some(session), false).0.is_none()
            || cursor::checked(&store, &room, seat, Some(session), true).0.is_none()
        {
            continue;
        }
        let Ok(Some(got)) = delivery::window(&store, &room, &start, Some(scan)) else { continue };
        let (dev, ino) = (got.dev.unwrap_or(0), got.ino.unwrap_or(0));
        let rows: Vec<&Row> = got.entries.iter().filter_map(|(r, _, _)| r.as_ref()).collect();
        let idx = Index::of(&rows);
        let verifier = Verifier::new(&store);
        let shown: BTreeSet<String> = got
            .entries
            .iter()
            .filter_map(|(r, off, _)| r.as_ref().map(|row| (row, *off)))
            .filter(|(row, _)| {
                row.get("id").and_then(Value::as_str).and_then(|id| id.get(..ID_SHOWN)).is_some_and(|h| ids.contains(h))
                    && showed(row, text, &room, &idx, &verifier)
            })
            .map(|(_, off)| cursor::occurrence(dev, ino, off))
            .collect();
        if shown.is_empty() { continue; }
        let mut at = None;
        for _ in 0..passes {
            let now = cursor::checked(&store, &room, seat, Some(session), false).0.map(|c| at_of(&c));
            if now == at { break; }
            at = now;
            if matches!(delivery::cross_shown(&store, &room, seat, Some(session), &shown), Ok(true)) {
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
    use crate::chains::ChainConfig;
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
        let mut chain = ChainConfig::for_global(&e.root);
        chain.rules_dir = Some(rules_dir);
        chain.rungs = vec!["chat-delivery".into()];
        chain.environ.insert("HOME".into(), e.root.to_string_lossy().into_owned());
        chain.environ.insert("FLEET_CHAT_NAME".into(), SEAT.into());
        chain.environ.insert("FLEET_CHAT_DIR".into(), e.store.chat_dir.to_string_lossy().into_owned());
        chain.chat = Some(ChatSeam(Arc::new(CountingChatSeam {
            store: ChatStore::new(&e.store.chat_dir, &e.root),
            pass_calls: Arc::clone(&pass_calls),
        })));
        (HooksDuty::with_config(chain, HooksDutyConfig::default()).unwrap(), pass_calls)
    }

    fn hook_post(duty: &HooksDuty, e: &Estate, event: &str, tool_use_id: &str) -> Result<Value, Refusal> {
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
        let e = estate(
            "partial-rotation",
            json!({"chat.wake_coalesce_s": 0, "chat.boundary_rotate_rooms": 2}),
        );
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
        let e = estate("coalesce-ripe", json!({"chat.wake_coalesce_s": 2}));
        init_empty_room_at_eof(&e.store, "main");
        init_empty_room_at_eof(&e.store, "ops");
        append_row(&e.store, "ops", "bob", "[FYI] deploy finished smoothly", "cc0000000001", None);
        set_cursors_at(&e.store, "ops", 0);

        let (duty, _pass_calls) = open_duty(&e);

        let ans1 = hook_post(&duty, &e, "PostToolUse", "toolu_coal_1").unwrap();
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
            valid_until > pub_at && valid_until <= pub_at + 2.5,
            "coalesce-held quiet valid_until must be bounded by ripen time (~2s), not 30s: {entry}"
        );

        // Backdate the FYI row's `ts` in ops.jsonl and expire `quiet.valid_until` by 5 s
        // so the next hook call exercises the exact `defer("ripe")` -> ripe FYI delivery path without sleeping.
        let now_s = fleetd_infra::time::UtcTimestamp::now().unwrap().unix_parts().0;
        let ripe_ts = fleetd_infra::time::UtcTimestamp::from_unix_parts(now_s - 5, 0)
            .unwrap()
            .format_utc_seconds();
        let ops_path = e.store.room_path("ops");
        let mut row: Value = serde_json::from_str(fs::read_to_string(&ops_path).unwrap().trim()).unwrap();
        row["ts"] = json!(ripe_ts);
        let mut line = serde_json::to_vec(&row).unwrap();
        line.push(b'\n');
        fs::write(&ops_path, &line).unwrap();
        let mut aged_entry = entry.clone();
        aged_entry["quiet"]["valid_until"] = json!(valid_until - 5.0);
        fs::write(entry_path(&e.root, SESSION), serde_json::to_vec(&aged_entry).unwrap()).unwrap();

        let ans2 = hook_post(&duty, &e, "PostToolUse", "toolu_coal_2").unwrap();
        let ctx = additional_context(&ans2).expect("FYI row must deliver once coalesce window ripens");
        assert!(ctx.contains("deploy finished smoothly"), "{ctx}");
        settle(&duty, &ans2);
    }

    #[test]
    fn heads_watches_rooms_and_dm_logs_and_matches_gen3_digest() {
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
}
