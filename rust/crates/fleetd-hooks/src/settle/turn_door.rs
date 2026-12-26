//! `away._turn_door`: the post-allow settlement of a recorded owner slash command (`/away`,
//! `/afk`, `/back`) at an allowed guarded `PreToolUse` or a final `Stop`.
//!
//! WHY IT IS A DISTINCT ENUM AND NOT A BOOL. The Python `_turn_door` returns None on several paths
//! that mean different things, and the latch's `door` cursor advances ONLY when the posture write
//! actually succeeded. Collapsing them into None would let a TRANSIENT read (no seat yet, no
//! latch) look like a settled no-op. The arms are modelled explicitly ([`Door`]) so a caller can
//! branch.
//!
//! WHAT IS BYTE-EXACT, AND WHY THE GATE IS WHAT IT IS. The latch is
//! [`super::posture::presence_state`]/`write_presence` over the same
//! `<chat_dir>/<room>.presencecount.<seat_key>.<s8>` file the presence stop writes; the flag and
//! notice are [`super::posture`]'s. The provenance classifier is
//! [`super::owner_provenance::Ledgers::human_user_record`] — `owner_prompt_identity` (OWNER) then
//! `owner_typed_command` (COMMAND) — over the SAME bounded tail read, including its cursor
//! identity. The pointer's record carries NO `hook_event_name` filter (the hook's own event is
//! gated, the record is not); a candidate line that fails to parse aborts the whole read; a
//! needle line whose `sessionId` disagrees is UNKNOWN.

use std::collections::{BTreeMap, HashMap};
use std::fs::OpenOptions;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use fleetd_infra::heap::Reading;
use serde_json::{Map, Value};

use super::owner_provenance::{Ledgers, OWNER_PROMPT_SOURCES};
use super::posture;
use crate::effects::ValidatedEffect;

/// `punt.prompt_tail_bytes`: the bounded tail window the door scans for its prompt record.
const K_TAIL_BYTES: &str = "punt.prompt_tail_bytes";
const DEFAULT_TAIL_BYTES: u64 = 8 * 1024 * 1024;

const K_TAIL_HOLD_BYTES: &str = crate::transcript_tail::K_TAIL_HOLD_BYTES;

/// The settled op's name.
pub(crate) const OP: &str = "turn_door";

/// `away._turn_door`'s outcome — the None paths kept distinct so a caller can tell a settled no-op
/// from a transient read that must be retried.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Door {
    /// The event is not PreToolUse/Stop, provenance is not owner/command, the record is not this
    /// hook's, it carries no configured verb, no seat, or the prior cursor already covers it.
    /// Nothing to do; the caller may proceed.
    NotApplicable,
    /// No seat yet (`seatwho.posture_seat` empty), or the latch could not be read/held. NOTHING
    /// was settled and the `door` cursor MUST NOT advance — a later event retries.
    Transient,
    /// The posture write returned an outcome the door does not advance over (`refused`, or a
    /// notice that failed to read back). The flag/latch is unchanged; the cursor holds.
    NoPart(String),
    /// The posture write succeeded and the latch's `door` cursor advanced to this record's identity.
    Applied { word: String, detail: Option<String> },
}

/// The identity the latch stores as `door = [dev, ino, end, uuid]` (Python's `source`): the
/// opened transcript's `(st_dev, st_ino)`, the byte just past the record's line, and the `uuid`.
type Cursor = (u64, u64, u64, String);

/// Everything the commit needs, resolved once at emission so `apply` re-reads no transcript. The
/// latch is re-read under the lock at commit (Python re-reads too), so `state` is NOT captured.
#[derive(Debug, Clone)]
struct Prepared {
    chat_dir: PathBuf,
    latch: PathBuf,
    cursor: Cursor,
    verb: String,
    message: String,
    seat: String,
    session: String,
}

type Settings = BTreeMap<String, Value>;
type Object = Map<String, Value>;

/// The effect to emit for an allowed guarded `PreToolUse` / final `Stop`, or None when the door has nothing to settle.
pub(crate) fn effect(
    global_dir: &Path,
    payload: &Object,
    chat_dir: &Path,
    environ: &BTreeMap<String, String>,
    settings: &Settings,
) -> Option<ValidatedEffect> {
    let p = prepare(global_dir, payload, chat_dir, environ, settings)?;
    let mut args = Map::new();
    args.insert("chat_dir".into(), Value::String(p.chat_dir.to_string_lossy().into_owned()));
    args.insert("latch".into(), Value::String(p.latch.to_string_lossy().into_owned()));
    args.insert("cursor".into(), cursor_value(&p.cursor));
    args.insert("verb".into(), Value::String(p.verb));
    args.insert("message".into(), Value::String(p.message));
    args.insert("seat".into(), Value::String(p.seat));
    args.insert("session".into(), Value::String(p.session));
    Some(ValidatedEffect { op: OP.to_string(), args })
}

/// The effect's commit, run once the answer has left (crate::settle::after -> the sink's `settle`).
pub(crate) fn apply(global_dir: &Path, settings: &Settings, eff: &ValidatedEffect) -> Result<(), String> {
    let Some(p) = prepared_from_args(eff) else {
        return Err("settle.turn_door.args".to_string());
    };
    match commit_prepared(global_dir, settings, &p) {
        Door::NoPart(why) if why.starts_with("settle.turn_door.") => Err(why),
        Door::NoPart(_) | Door::NotApplicable | Door::Transient | Door::Applied { .. } => Ok(()),
    }
}

fn prepared_from_args(eff: &ValidatedEffect) -> Option<Prepared> {
    let s = |k: &str| eff.args.get(k).and_then(Value::as_str).map(str::to_string);
    let cursor = cursor_of_value(eff.args.get("cursor")?)?;
    Some(Prepared {
        chat_dir: PathBuf::from(s("chat_dir")?),
        latch: PathBuf::from(s("latch")?),
        cursor,
        verb: s("verb")?,
        message: s("message").unwrap_or_default(),
        seat: s("seat")?,
        session: s("session")?,
    })
}

/// `away._turn_door`'s read half: the provenance of this turn's own record, and (when it is a
/// settleable owner/command with a configured verb and a seat) everything the commit needs. None on
/// every "nothing to settle" path; a TRANSIENT read (latch unreadable / no seat) is None here too —
/// emission stays silent, a later event retries. Read-only.
fn prepare(
    global_dir: &Path,
    payload: &Object,
    chat_dir: &Path,
    environ: &BTreeMap<String, String>,
    settings: &Settings,
) -> Option<Prepared> {
    let field = |k: &str| payload.get(k).and_then(Value::as_str);
    let event = field("hook_event_name")?;
    if event != "PreToolUse" && event != "Stop" {
        return None;
    }
    let session = field("session_id").filter(|s| !s.is_empty())?;
    let prompt_id = field("prompt_id").filter(|s| !s.is_empty())?;
    let transcript = field("transcript_path").filter(|s| !s.is_empty())?;

    // `punt.turn_record(with_identity=True)`: provenance, record, cursor from ONE bounded tail read.
    // A None record is UNKNOWN provenance → nothing settles.
    let (record, cursor) = tail_read(global_dir, transcript, session, prompt_id, settings)?;
    if record.get("sessionId").and_then(Value::as_str) != Some(session)
        || record.get("promptId").and_then(Value::as_str) != Some(prompt_id)
    {
        return None;
    }
    // Syntax-first short-circuit: `typed_command` is pure over `record` + `settings` with no side
    // effects, whereas `record_provenance` consults fleet's send ledgers. Returning early for
    // non-command prompts (99.9%+ of PreToolUse/Stop calls) is semantically identical and avoids
    // touching the ledger files altogether.
    let (verb, message) = typed_command(&record, settings)?;
    let ledgers = Ledgers::new(global_dir, settings);
    let provenance = record_provenance(&ledgers, &record);
    if provenance != Provenance::Owner && provenance != Provenance::Command {
        return None;
    }

    let seat = posture_seat(chat_dir, environ, session)?;
    let room = room_of_payload(global_dir, environ, field("cwd"));
    let latch = presence_path(chat_dir, &room, &seat, session);

    // Already settled? `prior` covers this record when `(dev,ino)` differ, `end` did not move, or
    // the same `uuid` is recorded. A read-only peek (the commit re-reads under the lock).
    if let Some(state) = posture::presence_state(&latch) {
        if let Some(prior) = door_cursor(&state) {
            if prior.0 != cursor.0 || prior.1 != cursor.1 || prior.2 >= cursor.2 || prior.3 == cursor.3 {
                return None;
            }
        }
    }
    Some(Prepared {
        chat_dir: chat_dir.to_path_buf(),
        latch,
        cursor,
        verb,
        message,
        seat,
        session: session.to_string(),
    })
}

/// `commit()`: under the session lock, re-read the latch, re-check the cursor, then write the
/// flag/notice and advance `door`. A latch that is UNKNOWN/unheld is TRANSIENT (nothing written).
fn commit_prepared(global_dir: &Path, settings: &Settings, p: &Prepared) -> Door {
    let dir = super::session_dir(global_dir, &p.session);
    let _held = match super::locked(&dir) {
        Some(f) => f,
        None => return Door::Transient,
    };
    let mut state = match posture::presence_state(&p.latch) {
        Some(s) => s,
        None => return Door::Transient,
    };
    if let Some(prior) = door_cursor(&state) {
        if prior.0 != p.cursor.0 || prior.1 != p.cursor.1 || prior.2 >= p.cursor.2 || prior.3 == p.cursor.3 {
            return Door::NotApplicable;
        }
    }
    let outcome = from_command(&p.chat_dir, &p.verb, &p.message, &p.seat, settings);
    let (word, detail) = match &outcome {
        Some((w, d)) => (w.clone(), d.clone()),
        None => return Door::NotApplicable,
    };
    if word == "refused" || detail.is_some() {
        return Door::NoPart(detail.unwrap_or(word));
    }
    state.set("door", cursor_py(&p.cursor));
    if let Err(why) = posture::write_presence(&p.latch, &state) {
        // A latch write that failed leaves the command unsettled: name it as a door-args failure so
        // `apply` surfaces Err. In rust-only there is no retry, and the cursor simply did not
        // advance — the next guarded tool settles it.
        return Door::NoPart(format!("settle.turn_door.latch:{why}"));
    }
    Door::Applied { word, detail: None }
}

/// `ownerposture._from_command(verb, message, session)`: None when the door prefix is disabled;
/// else `/back` lifts, any other configured verb declares (owner name, prompt door) and, when a
/// message was typed, writes the notice.
fn from_command(
    chat_dir: &Path,
    verb: &str,
    message: &str,
    seat: &str,
    settings: &Settings,
) -> posture::Outcome {
    let prefix = posture::prompt_door_prefix(settings);
    if prefix.is_empty() {
        return None;
    }
    if verb == posture::LIFT_VERB {
        return Some(match posture::lift(chat_dir) {
            Ok(pair) => pair,
            Err(why) => ("refused".to_string(), Some(why)),
        });
    }
    let door = format!("{prefix}{seat}");
    let who = posture::owner_name(settings);
    // `ownerposture.declare(door=door)`: the declarer is the owner by name, provenance `door.door`
    // (the full `owner-prompt:<seat>` string, NOT the `key` a bare `fleet away` seat writes).
    let declared = match posture::declare(chat_dir, &who, &door) {
        Ok((word, _standing)) if word == "already" => (word, None),
        Ok(pair) => pair,
        Err(why) => return Some(("refused".to_string(), Some(why))),
    };
    if declared.0 == "refused" {
        return Some(declared);
    }
    if message.is_empty() {
        return Some(declared);
    }
    let cap = posture::notice_max(settings).max(0) as usize;
    let text: String = message.chars().take(cap).collect();
    let (_written, why) = posture::write_notice(chat_dir, settings, &text, &door);
    if let Some(why) = why {
        return Some((declared.0, Some(format!("the notice was not written: {why}"))));
    }
    Some(declared)
}

// ---------------------------------------------------------------- read ------

#[derive(Debug, Clone, Copy, PartialEq)]
enum Provenance {
    Owner,
    Command,
    Machine,
}

/// `punt.record_provenance(record)`: OWNER when `owner_prompt_identity`, COMMAND when
/// `owner_typed_command`, else MACHINE. Both stand on `punt._human_user_record`
/// ([`Ledgers::human_user_record`]), which includes `_fleet_typed(content) is not False`; both are
/// narrowed by their own stamps (OWNER: turnOrigin human + a promptSource in
/// OWNER_PROMPT_SOURCES; COMMAND: turnOrigin None|human + a harness `<command-name>` envelope).
/// The shared `[from <seat>]`/ghost-tip mark and a machine envelope are refused inside
/// `_human_user_record`'s `_injected_prompt` and `command_envelope`.
fn record_provenance(ledgers: &Ledgers<'_>, record: &Object) -> Provenance {
    if !ledgers.human_user_record(record) {
        return Provenance::Machine;
    }
    if record.get("turnOrigin").and_then(Value::as_str) == Some("human")
        && record
            .get("promptSource")
            .and_then(Value::as_str)
            .is_some_and(|s| OWNER_PROMPT_SOURCES.contains(&s))
    {
        return Provenance::Owner;
    }
    // COMMAND: turnOrigin must be absent or "human" (a peer/task_notification stamp cannot become
    // the owner's by carrying an envelope), and a harness `<command-name>` envelope must be present.
    match record.get("turnOrigin") {
        None | Some(Value::Null) => {}
        Some(v) => match v.as_str() {
            Some("human") => {}
            _ => return Provenance::Machine,
        },
    }
    if command_envelope(record).is_some() {
        return Provenance::Command;
    }
    Provenance::Machine
}

/// `promptshape.command_envelope(record)`: `(name, args)` from the `<command-name>` /
/// `<command-args>` tags in the record's message content, or None. Refuses a content that opens a
/// machine frame and a non-string content (`_COMMAND_NAME`/`_COMMAND_ARGS` are `.*?` dot-all).
fn command_envelope(record: &Object) -> Option<(String, String)> {
    let content = record.get("message")?.as_object()?.get("content")?.as_str()?;
    if super::owner_provenance::opens_a_machine_envelope(content) {
        return None;
    }
    let name = extract_tag(content, "<command-name>", "</command-name>")?;
    let args = extract_tag(content, "<command-args>", "</command-args>").unwrap_or_default();
    Some((name.trim().to_string(), args.trim().to_string()))
}

/// The first `<open>...</open>` body carried by one line (`.*?`, dot-all). A body may itself carry a
/// newline; the tags never do, so a bounded search is exact.
fn extract_tag(text: &str, open: &str, close: &str) -> Option<String> {
    let start = text.find(open)? + open.len();
    let rest = &text[start..];
    let end = rest.find(close)?;
    Some(rest[..end].to_string())
}

/// Maximum entries held in `PROMPT_MEMO` (per `(transcript, session, prompt_id)`).
const PROMPT_MEMO_MAX: usize = 512;
/// Hard byte ceiling for `PROMPT_MEMO` line/tail buffers + metadata.
const PROMPT_MEMO_MAX_BYTES: usize = 4 * 1024 * 1024;
/// Maximum single prompt line cached in `PROMPT_MEMO` so one huge prompt never evicts the rest.
const PROMPT_MEMO_LINE_CAP: usize = 256 * 1024;
/// Default tail overlap verified on `NotFound` entries when `punt.tail_hold_verify_bytes` is small.
const NOT_FOUND_VERIFY_MIN: usize = 64;
const NOT_FOUND_VERIFY_MAX: usize = 64 * 1024;

type PromptMemoKey = (PathBuf, String, String);

#[derive(Clone)]
enum PromptMemoVal {
    Found {
        dev: u64,
        ino: u64,
        size: u64,
        mtime_ns: Option<i64>,
        ctime_ns: Option<i64>,
        line_lo: u64,
        line_hi: u64,
        line_bytes: Vec<u8>,
        doc: Object,
        cursor: Cursor,
    },
    NotFound {
        dev: u64,
        ino: u64,
        size: u64,
        mtime_ns: Option<i64>,
        ctime_ns: Option<i64>,
        limit: u64,
        tail_bytes: Vec<u8>,
    },
}

impl PromptMemoVal {
    fn approx_bytes(&self, key: &PromptMemoKey) -> usize {
        let key_b = key.0.as_os_str().len() + key.1.len() + key.2.len() + 128;
        match self {
            Self::Found { line_bytes, cursor, .. } => {
                // `doc` holds parsed fields of `line_bytes` (~2x serialized size conservative bound).
                key_b + line_bytes.len().saturating_mul(3) + cursor.3.len() + 192
            }
            Self::NotFound { tail_bytes, .. } => key_b + tail_bytes.len() + 128,
        }
    }
}

#[derive(Default)]
struct PromptMemo {
    tick: u64,
    total_bytes: usize,
    entries: HashMap<PromptMemoKey, (u64, usize, PromptMemoVal)>,
    order: BTreeMap<u64, PromptMemoKey>,
}

impl PromptMemo {
    fn get_clone(&mut self, key: &PromptMemoKey) -> Option<PromptMemoVal> {
        let old_tick = self.entries.get(key)?.0;
        self.tick = self.tick.wrapping_add(1);
        if let Some(k) = self.order.remove(&old_tick) {
            self.order.insert(self.tick, k);
        }
        let slot = self.entries.get_mut(key)?;
        slot.0 = self.tick;
        Some(slot.2.clone())
    }

    fn remove(&mut self, key: &PromptMemoKey) {
        if let Some((old_tick, bytes, _)) = self.entries.remove(key) {
            self.order.remove(&old_tick);
            self.total_bytes = self.total_bytes.saturating_sub(bytes);
        }
    }

    fn put(&mut self, key: PromptMemoKey, val: PromptMemoVal) {
        self.remove(&key);
        let cost = val.approx_bytes(&key);
        if cost > PROMPT_MEMO_MAX_BYTES {
            return;
        }
        while self.entries.len() >= PROMPT_MEMO_MAX
            || self.total_bytes.saturating_add(cost) > PROMPT_MEMO_MAX_BYTES
        {
            let Some((_, oldest)) = self.order.pop_first() else {
                break;
            };
            if let Some((_, bytes, _)) = self.entries.remove(&oldest) {
                self.total_bytes = self.total_bytes.saturating_sub(bytes);
            }
        }
        self.tick = self.tick.wrapping_add(1);
        self.order.insert(self.tick, key.clone());
        self.entries.insert(key, (self.tick, cost, val));
        self.total_bytes = self.total_bytes.saturating_add(cost);
    }
}

static PROMPT_MEMO: OnceLock<Mutex<PromptMemo>> = OnceLock::new();

fn prompt_memo() -> &'static Mutex<PromptMemo> {
    PROMPT_MEMO.get_or_init(Default::default)
}

/// Non-blocking heap census reading for `turn_door`'s bounded per-prompt line memo.
pub(crate) fn census() -> Vec<Reading> {
    let Some(memo) = PROMPT_MEMO.get() else {
        return Vec::new();
    };
    vec![Reading::new(
        "hooks.turn_door.prompt_memo",
        "settle/turn_door.rs:PROMPT_MEMO",
        "PROMPT_MEMO_MAX / PROMPT_MEMO_MAX_BYTES LRU prompt-line memo",
    )
    .bound(PROMPT_MEMO_MAX)
    .bound_bytes(PROMPT_MEMO_MAX_BYTES as u64)
    .read(memo, |r, held| r.entries(held.entries.len()).bytes(held.total_bytes as u64))]
}

fn stat_ns(secs: i64, nsec: i64) -> Option<i64> {
    secs.checked_mul(1_000_000_000)?.checked_add(nsec)
}

enum MemoProbe {
    HitFound(Object, Cursor),
    HitNotFound,
    Miss,
}

/// Fast live-verified check for a repeated `PreToolUse`/`Stop` on the same `(transcript, session, prompt_id)`.
///
/// Unlike stat-only caching, every hit performs a live disk read of either the exact prompt line
/// (~500 bytes, `Found`) or the append-only tail overlap + newly appended bytes (`NotFound`), so
/// bursts of tool calls inside the 2 s racy mtime window read ~0.5–4 KiB instead of 8 MiB while
/// preserving exact parity on rewrites, truncations, and window eviction.
fn probe_prompt_memo(
    path: &Path,
    key: &PromptMemoKey,
    prompt_id: &str,
    limit: u64,
    verify_len: usize,
) -> MemoProbe {
    let Some(entry) = prompt_memo().lock().unwrap_or_else(|e| e.into_inner()).get_clone(key) else {
        return MemoProbe::Miss;
    };
    // Fast settled-stat check: when the transcript has not changed and is past the 2 s racy-clean
    // window, return the cached prompt lookup in 0 bytes without opening or re-reading the prompt line.
    if let Some(stamp) = fleetd_infra::filecache::FileStamp::of_file(path) {
        if stamp.settled() {
            let s_mtime = stat_ns(stamp.mtime, stamp.mtime_nsec);
            let s_ctime = stat_ns(stamp.ctime, stamp.ctime_nsec);
            match &entry {
                PromptMemoVal::Found {
                    dev: e_dev,
                    ino: e_ino,
                    size: e_size,
                    mtime_ns: e_mtime,
                    ctime_ns: e_ctime,
                    line_lo,
                    line_hi,
                    doc,
                    cursor,
                    ..
                } if stamp.dev == *e_dev
                    && stamp.ino == *e_ino
                    && stamp.len == *e_size
                    && s_mtime == *e_mtime
                    && s_ctime == *e_ctime =>
                {
                    let window_start = stamp.len.saturating_sub(limit);
                    let truncated = window_start > 0;
                    if *line_lo >= window_start
                        && !(*line_lo == window_start && truncated)
                        && *line_hi < stamp.len
                    {
                        return MemoProbe::HitFound(doc.clone(), cursor.clone());
                    }
                }
                PromptMemoVal::NotFound {
                    dev: e_dev,
                    ino: e_ino,
                    size: e_size,
                    mtime_ns: e_mtime,
                    ctime_ns: e_ctime,
                    limit: e_limit,
                    ..
                } if stamp.dev == *e_dev
                    && stamp.ino == *e_ino
                    && stamp.len == *e_size
                    && limit <= *e_limit
                    && s_mtime == *e_mtime
                    && s_ctime == *e_ctime =>
                {
                    return MemoProbe::HitNotFound;
                }
                _ => {}
            }
        }
    }
    let mut opts = OpenOptions::new();
    opts.read(true);
    // fail-open-allow: memo probe miss falls through to tail_read's own no-follow read on any open failure
    let Ok(mut fh) = fleetd_infra::fs::open_no_follow(path, &mut opts, true) else {
        return MemoProbe::Miss;
    };
    let Ok(meta) = fh.metadata() else {
        return MemoProbe::Miss;
    };
    if !meta.is_file() {
        return MemoProbe::Miss;
    }
    let (dev, ino, size) = (meta.dev(), meta.ino(), meta.len());
    let mtime_ns = stat_ns(meta.mtime(), meta.mtime_nsec());
    let ctime_ns = stat_ns(meta.ctime(), meta.ctime_nsec());

    match entry {
        PromptMemoVal::Found {
            dev: e_dev,
            ino: e_ino,
            size: e_size,
            mtime_ns: e_mtime,
            ctime_ns: e_ctime,
            line_lo,
            line_hi,
            line_bytes,
            doc,
            cursor,
        } => {
            if dev != e_dev || ino != e_ino || size < e_size {
                return MemoProbe::Miss;
            }
            if size == e_size && (mtime_ns != e_mtime || ctime_ns != e_ctime) {
                return MemoProbe::Miss;
            }
            let window_start = size.saturating_sub(limit);
            let truncated = window_start > 0;
            // Must still lie cleanly inside the current `limit` tail window (not truncated at `lo == 0`).
            if line_lo < window_start || (line_lo == window_start && truncated) || line_hi >= size {
                return MemoProbe::Miss;
            }
            let read_from = line_lo.saturating_sub(1);
            let prefix_nl = usize::from(line_lo > 0);
            let need = prefix_nl + line_bytes.len() + 1;
            if fh.seek(SeekFrom::Start(read_from)).is_err() {
                return MemoProbe::Miss;
            }
            let mut buf = Vec::with_capacity(need);
            if fh.by_ref().take(need as u64).read_to_end(&mut buf).is_err() || buf.len() != need {
                return MemoProbe::Miss;
            }
            if (prefix_nl > 0 && buf[0] != b'\n')
                || &buf[prefix_nl..prefix_nl + line_bytes.len()] != line_bytes.as_slice()
                || buf[need - 1] != b'\n'
            {
                return MemoProbe::Miss;
            }
            if size > e_size {
                prompt_memo().lock().unwrap_or_else(|e| e.into_inner()).put(
                    key.clone(),
                    PromptMemoVal::Found {
                        dev,
                        ino,
                        size,
                        mtime_ns,
                        ctime_ns,
                        line_lo,
                        line_hi,
                        line_bytes,
                        doc: doc.clone(),
                        cursor: cursor.clone(),
                    },
                );
            }
            MemoProbe::HitFound(doc, cursor)
        }
        PromptMemoVal::NotFound {
            dev: e_dev,
            ino: e_ino,
            size: e_size,
            mtime_ns: e_mtime,
            ctime_ns: e_ctime,
            limit: e_limit,
            tail_bytes,
        } => {
            if dev != e_dev || ino != e_ino || size < e_size || limit > e_limit {
                return MemoProbe::Miss;
            }
            if size == e_size {
                if mtime_ns != e_mtime || ctime_ns != e_ctime {
                    return MemoProbe::Miss;
                }
                if tail_bytes.is_empty() {
                    return if e_size == 0 { MemoProbe::HitNotFound } else { MemoProbe::Miss };
                }
                let start = e_size.saturating_sub(tail_bytes.len() as u64);
                if fh.seek(SeekFrom::Start(start)).is_err() {
                    return MemoProbe::Miss;
                }
                let mut buf = Vec::with_capacity(tail_bytes.len());
                if fh.by_ref().take(tail_bytes.len() as u64).read_to_end(&mut buf).is_err()
                    || buf != tail_bytes
                {
                    return MemoProbe::Miss;
                }
                return MemoProbe::HitNotFound;
            }
            // Append-only growth: `tail_bytes` ends with `\n` (enforced at store time), so no new
            // complete line can begin before `e_size`. Verify the overlap and scan only the delta.
            let delta = size - e_size;
            if delta >= limit {
                return MemoProbe::Miss;
            }
            let vlen = tail_bytes.len();
            let start = e_size.saturating_sub(vlen as u64);
            let Ok(need) = usize::try_from((vlen as u64).saturating_add(delta)) else {
                return MemoProbe::Miss;
            };
            if fh.seek(SeekFrom::Start(start)).is_err() {
                return MemoProbe::Miss;
            }
            let mut buf = Vec::with_capacity(need);
            if fh.by_ref().take(need as u64).read_to_end(&mut buf).is_err() || buf.len() != need {
                return MemoProbe::Miss;
            }
            if &buf[..vlen] != tail_bytes.as_slice() {
                return MemoProbe::Miss;
            }
            let appended = &buf[vlen..];
            let needle = prompt_id.as_bytes();
            if find(appended, needle, 0).is_some() {
                return MemoProbe::Miss;
            }
            // Still absent; advance the NotFound cursor if the file still ends on a line boundary.
            if buf.ends_with(b"\n") {
                let keep = verify_len.clamp(NOT_FOUND_VERIFY_MIN, NOT_FOUND_VERIFY_MAX).min(buf.len());
                let new_tail = buf[buf.len() - keep..].to_vec();
                prompt_memo().lock().unwrap_or_else(|e| e.into_inner()).put(
                    key.clone(),
                    PromptMemoVal::NotFound {
                        dev,
                        ino,
                        size,
                        mtime_ns,
                        ctime_ns,
                        limit: e_limit,
                        tail_bytes: new_tail,
                    },
                );
            }
            MemoProbe::HitNotFound
        }
    }
}

/// `punt._tail_read(path, session, ident, events, with_identity=True)` over
/// `_bounded_transcript_snapshot(path, limit, tail=True)`: the FIRST record in window order whose
/// `promptId` is the hook's own, its `(record, (dev, ino, start+hi+1, uuid))`. A candidate line that
/// fails to parse, a needle line whose `sessionId` disagrees, or a record with no `uuid` aborts the
/// whole read (UNKNOWN). Record order is file order, never newest-wins.
fn tail_read(
    global_dir: &Path,
    transcript: &str,
    session: &str,
    prompt_id: &str,
    settings: &Settings,
) -> Option<(Object, Cursor)> {
    let _ = (global_dir, K_TAIL_HOLD_BYTES);
    // `_hook_transcript`: the file must be this session's own `<session>.jsonl`.
    if Path::new(transcript).file_name().and_then(|s| s.to_str()) != Some(format!("{session}.jsonl").as_str()) {
        return None;
    }
    let limit = settings
        .get(K_TAIL_BYTES)
        .or_else(|| crate::facts::catalog_default(K_TAIL_BYTES))
        .and_then(Value::as_i64)
        .map(|n| n.max(1) as u64)
        .unwrap_or(DEFAULT_TAIL_BYTES);
    let path = Path::new(transcript);
    let hold_budget = crate::transcript_tail::hold_bytes(settings);
    let verify_len = crate::transcript_tail::verify_bytes(settings);
    let memo_key = if hold_budget > 0 {
        let key = (path.to_path_buf(), session.to_string(), prompt_id.to_string());
        match probe_prompt_memo(path, &key, prompt_id, limit, verify_len) {
            MemoProbe::HitFound(doc, cursor) => return Some((doc, cursor)),
            MemoProbe::HitNotFound => return None,
            MemoProbe::Miss => Some(key),
        }
    } else {
        None
    };

    // Fast path: offset-only PromptIndexCache avoids pinning or thrashing 8 MiB TailCache buffers
    // across 21+ active transcripts on new turns. Populate PROMPT_MEMO on hits so subsequent
    // PreToolUse/Stop calls in the same turn verify only the single prompt line (~500 B) instead
    // of re-reading and strict-parsing every appended tool-output line.
    match crate::transcript_tail::find_prompt_in_tail(path, limit, prompt_id, settings) {
        crate::transcript_tail::PromptLookup::Found {
            doc,
            dev,
            ino,
            size,
            mtime_ns,
            ctime_ns,
            line_start,
            line_end,
            line_bytes,
            ..
        } => {
            if doc.get("sessionId").and_then(Value::as_str) != Some(session) {
                return None;
            }
            let uuid = doc
                .get("uuid")
                .and_then(Value::as_str)
                .filter(|u| !u.is_empty())
                .map(str::to_string)?;
            let cursor = (dev, ino, line_end, uuid);
            if let Some(key) = memo_key {
                if line_bytes.len() <= PROMPT_MEMO_LINE_CAP && line_end > line_start {
                    prompt_memo().lock().unwrap_or_else(|e| e.into_inner()).put(
                        key,
                        PromptMemoVal::Found {
                            dev,
                            ino,
                            size,
                            mtime_ns,
                            ctime_ns,
                            line_lo: line_start,
                            line_hi: line_end - 1,
                            line_bytes,
                            doc: doc.clone(),
                            cursor: cursor.clone(),
                        },
                    );
                }
            }
            return Some((doc, cursor));
        }
        crate::transcript_tail::PromptLookup::NotFound {
            dev,
            ino,
            size,
            mtime_ns,
            ctime_ns,
            scanned_end,
            tail_overlap,
        } => {
            if scanned_end == size && (size == 0 || tail_overlap.ends_with(b"\n")) {
                if let Some(key) = memo_key {
                    let keep = verify_len
                        .clamp(NOT_FOUND_VERIFY_MIN, NOT_FOUND_VERIFY_MAX)
                        .min(tail_overlap.len());
                    let tail_bytes = tail_overlap[tail_overlap.len() - keep..].to_vec();
                    prompt_memo().lock().unwrap_or_else(|e| e.into_inner()).put(
                        key,
                        PromptMemoVal::NotFound {
                            dev,
                            ino,
                            size,
                            mtime_ns,
                            ctime_ns,
                            limit,
                            tail_bytes,
                        },
                    );
                }
            }
            return None;
        }
        crate::transcript_tail::PromptLookup::Fallback => {}
    }

    let tail = crate::transcript_tail::read_tail(path, limit, settings).ok()?;
    let identity = (tail.dev, tail.ino);
    let start = tail.file_start;
    let raw = tail.as_slice();
    let truncated = tail.truncated;
    let partial_tail = !raw.is_empty() && !raw.ends_with(b"\n");
    let needle = prompt_id.as_bytes();
    let mut pos = 0usize;
    let mut clean_scan = true;
    while let Some(hit) = find(raw, needle, pos) {
        let lo = raw[..hit].iter().rposition(|b| *b == b'\n').map(|p| p + 1).unwrap_or(0);
        let hi = raw[hit..].iter().position(|b| *b == b'\n').map(|p| hit + p).unwrap_or(raw.len());
        pos = hit + 1;
        if (lo == 0 && truncated) || (hi == raw.len() && partial_tail) {
            continue; // a fragment at the window's own edge
        }
        let Some(line) = std::str::from_utf8(&raw[lo..hi]).ok() else {
            clean_scan = false;
            break;
        };
        let doc = match fleetd_infra::json::decode_strict(line.as_bytes()) {
            Ok(Value::Object(doc)) => doc,
            Ok(_) => continue,
            Err(_) => {
                clean_scan = false;
                break;
            }
        };
        if doc.get("promptId").and_then(Value::as_str) != Some(prompt_id) {
            continue; // the id's bytes in another field
        }
        if doc.get("sessionId").and_then(Value::as_str) != Some(session) {
            clean_scan = false;
            break;
        }
        let Some(uuid) = doc
            .get("uuid")
            .and_then(Value::as_str)
            .filter(|u| !u.is_empty())
            .map(str::to_string)
        else {
            clean_scan = false;
            break;
        };
        let end = start + hi as u64 + 1;
        let cursor = (identity.0, identity.1, end, uuid);
        if let Some(key) = memo_key {
            let line_len = hi - lo;
            if line_len <= PROMPT_MEMO_LINE_CAP && hi < raw.len() && raw[hi] == b'\n' {
                if let Ok(meta) = std::fs::symlink_metadata(path) {
                    if meta.is_file() && meta.dev() == tail.dev && meta.ino() == tail.ino && meta.len() == tail.size {
                        prompt_memo().lock().unwrap_or_else(|e| e.into_inner()).put(
                            key,
                            PromptMemoVal::Found {
                                dev: tail.dev,
                                ino: tail.ino,
                                size: tail.size,
                                mtime_ns: stat_ns(meta.mtime(), meta.mtime_nsec()),
                                ctime_ns: stat_ns(meta.ctime(), meta.ctime_nsec()),
                                line_lo: start + lo as u64,
                                line_hi: start + hi as u64,
                                line_bytes: raw[lo..hi].to_vec(),
                                doc: doc.clone(),
                                cursor: cursor.clone(),
                            },
                        );
                    }
                }
            }
        }
        return Some((doc, cursor));
    }
    if clean_scan && !partial_tail {
        if let Some(key) = memo_key {
            if let Ok(meta) = std::fs::symlink_metadata(path) {
                if meta.is_file() && meta.dev() == tail.dev && meta.ino() == tail.ino && meta.len() == tail.size {
                    let keep = verify_len.clamp(NOT_FOUND_VERIFY_MIN, NOT_FOUND_VERIFY_MAX).min(raw.len());
                    let tail_bytes = raw[raw.len() - keep..].to_vec();
                    prompt_memo().lock().unwrap_or_else(|e| e.into_inner()).put(
                        key,
                        PromptMemoVal::NotFound {
                            dev: tail.dev,
                            ino: tail.ino,
                            size: tail.size,
                            mtime_ns: stat_ns(meta.mtime(), meta.mtime_nsec()),
                            ctime_ns: stat_ns(meta.ctime(), meta.ctime_nsec()),
                            limit,
                            tail_bytes,
                        },
                    );
                }
            }
        }
    }
    None
}

fn find(hay: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    let (&first, _) = needle.split_first()?;
    let last = hay.len().checked_sub(needle.len())?;
    let mut at = from;
    while at <= last {
        at += hay[at..=last].iter().position(|b| *b == first)?;
        if hay[at..].starts_with(needle) {
            return Some(at);
        }
        at += 1;
    }
    None
}

// ------------------------------------------------------------ commands ------

/// `away._typed_command(record)`: `(verb, message)` from the harness command envelope
/// (`_record_command`) first, then the raw words (`_record_text`), the FIRST word of either being a
/// configured verb. None when neither names one (`(None, None)` in Python).
fn typed_command(record: &Object, settings: &Settings) -> Option<(String, String)> {
    let verbs = posture::prompt_verbs(settings);
    let command_line = command_envelope(record).map(|(name, args)| {
        if args.is_empty() {
            name
        } else {
            format!("{name} {args}")
        }
    });
    let line = command_line
        .as_deref()
        .and_then(|l| command_line_of(l, &verbs))
        .or_else(|| record_text(record).as_deref().and_then(|t| command_line_of(t, &verbs)))?;
    let (verb, rest) = match line.split_once(' ') {
        Some((v, r)) => (v.to_string(), r.to_string()),
        None => (line, String::new()),
    };
    Some((verb, rest.trim().to_string()))
}

/// `away._command_line(text)`: `text` collapsed to single spaces when its first word is a
/// configured verb, else None. A verb matches as a whole token, so `/awayx` is not `/away`.
fn command_line_of(text: &str, verbs: &[String]) -> Option<String> {
    let line: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.is_empty() {
        return None;
    }
    let first = line.split(' ').next().unwrap_or("");
    verbs.iter().any(|v| v == first).then_some(line)
}

/// `away._record_text(record)`: the words the record's message carries — a joined list of text
/// blocks, or a plain string — else None.
fn record_text(record: &Object) -> Option<String> {
    let content = record.get("message")?.as_object()?.get("content")?;
    match content {
        Value::Array(items) => {
            let texts: Vec<&str> = items
                .iter()
                .filter_map(Value::as_object)
                .map(|b| b.get("text").and_then(Value::as_str).unwrap_or(""))
                .collect();
            Some(texts.join("\n"))
        }
        Value::String(s) => Some(s.clone()),
        _ => None,
    }
}

// --------------------------------------------------------------- paths ------

/// `home.env_get(env, name)`: `FLEET_<name>` else `MELD_<name>`, non-empty.
fn env_get<'a>(env: &'a BTreeMap<String, String>, name: &str) -> Option<&'a str> {
    env.get(&format!("FLEET_{name}"))
        .or_else(|| env.get(&format!("MELD_{name}")))
        .map(String::as_str)
        .filter(|s| !s.is_empty())
}

/// `seatwho.posture_seat(session)` = `home.chat_name() or seat_for_session(session)`.
fn posture_seat(chat_dir: &Path, env: &BTreeMap<String, String>, session: &str) -> Option<String> {
    if let Some(name) = env_get(env, "CHAT_NAME") {
        return Some(name.to_string());
    }
    fleetd_chat::roster::seat_for_session(chat_dir, session)
}

/// `seatwho.resolve_homing(None, cwd)[0] or "main"`: the room is CHAT_ROOM, else the cwd's checkout room, else "main".
fn room_of_payload(global_dir: &Path, env: &BTreeMap<String, String>, cwd: Option<&str>) -> String {
    if let Some(room) = env_get(env, "CHAT_ROOM") {
        return room.to_string();
    }
    let Some(cwd) = cwd.filter(|s| !s.is_empty()) else { return "main".to_string() };
    let Some(root) = git_root(cwd) else { return "main".to_string() };
    room_of_root(global_dir, &root).unwrap_or_else(|| "main".to_string())
}

fn git_root(cwd: &str) -> Option<PathBuf> {
    let mut at = PathBuf::from(cwd);
    loop {
        let parent = at.parent()?;
        if at.join(".git").try_exists().unwrap_or(false) {
            return Some(at);
        }
        if parent == at {
            return None;
        }
        at = parent.to_path_buf();
    }
}

/// `seatwho._room_of_root`: the room a checkout names, None for main. A worktree's `.git` file names
/// its main checkout; the project is the minted registry row's name, else a fingerprint of the real
/// path.
fn room_of_root(global_dir: &Path, root: &Path) -> Option<String> {
    let checkout = main_checkout(root);
    let real = std::fs::canonicalize(&checkout).unwrap_or(checkout);
    let real_str = real.to_string_lossy().into_owned();
    let base = real_str.trim_end_matches('/').rsplit('/').next().unwrap_or("");
    let project = minted_project(global_dir, &real_str).unwrap_or_else(|| fingerprint(base, &real));
    if fleetd_chat::store::slug(&project) == "main" {
        None
    } else {
        Some(room_label(&project))
    }
}

/// `seatwho._main_checkout`: a linked worktree's `.git` file names the main checkout.
fn main_checkout(root: &Path) -> PathBuf {
    let git = root.join(".git");
    if let Some(text) = fleetd_infra::fs::read_regular(&git).ok().and_then(|b| String::from_utf8(b).ok()) {
        if let Some(rest) = text.trim().strip_prefix("gitdir:") {
            let marker = rest.trim().split("/.git/").next().unwrap_or("");
            if !marker.is_empty() {
                return PathBuf::from(marker);
            }
        }
    }
    root.to_path_buf()
}

/// `seatwho._minted().get(real)`: the project name a checkout's real path carries, or None.
fn minted_project(global_dir: &Path, real: &str) -> Option<String> {
    let bytes = fleetd_infra::fs::read_regular(&global_dir.join("registry.json")).ok()?;
    let doc: Value = fleetd_infra::json::decode(&bytes).ok()?;
    let projects = doc.get("projects")?.as_object()?;
    let mut by_path: BTreeMap<String, String> = BTreeMap::new();
    let mut label_paths: BTreeMap<String, std::collections::BTreeSet<String>> = BTreeMap::new();
    for (name, row) in projects {
        let Some(path) = row.get("path").and_then(Value::as_str).filter(|p| !p.is_empty()) else { continue };
        let row_real = std::fs::canonicalize(path)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| path.to_string());
        label_paths.entry(room_label(name)).or_default().insert(row_real.clone());
        by_path.insert(row_real, name.clone());
    }
    let name = by_path.get(real)?.clone();
    let real_path = Path::new(real);
    let label = real_path.to_string_lossy();
    let base = label.trim_end_matches('/').rsplit('/').next().unwrap_or("");
    if label_paths.get(&room_label(&name)).is_some_and(|s| s.len() > 1) {
        Some(fingerprint(base, real_path))
    } else {
        Some(name)
    }
}

fn room_label(project: &str) -> String {
    let room = fleetd_chat::store::slug(project);
    if room.starts_with("dm-") {
        fleetd_chat::store::slug(&format!("room-{room}"))
    } else {
        room
    }
}

/// `seatwho._fingerprinted`: readable label + blake2b-8 of the real path — NO label truncation
/// (readop's `fingerprinted` caps at 60 chars; this spelling does not).
fn fingerprint(label: &str, root: &Path) -> String {
    let real = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let hex = fleetd_infra::crypto::blake2b_hex(real.to_string_lossy().as_bytes(), 8);
    format!("{}-{}", fleetd_chat::store::slug(label), hex)
}

/// `away._presence_path(room, seat, session)`:
/// `<chat_dir>/<slug(room)>.presencecount.<seat_key>.<s8>`.
fn presence_path(chat_dir: &Path, room: &str, seat: &str, session: &str) -> PathBuf {
    let seat_key = fleetd_chat::store::seat_key(seat);
    let s8: String = fleetd_chat::store::slug(session).chars().take(8).collect();
    chat_dir.join(format!("{}.presencecount.{}.{}", fleetd_chat::store::slug(room), seat_key, s8))
}

// --------------------------------------------------------------- cursor -----

/// The latch's `door` as `(dev, ino, end, uuid)`, if it holds a well-formed 4-list (the PyJson
/// spelling, for the latch state `presence_state` returns).
fn door_cursor(state: &fleetd_infra::pyjson::PyJson) -> Option<Cursor> {
    cursor_of_py(state.get("door")?)
}

fn cursor_of_py(v: &fleetd_infra::pyjson::PyJson) -> Option<Cursor> {
    use fleetd_infra::pyjson::PyJson;
    let PyJson::Array(arr) = v else { return None };
    if arr.len() != 4 {
        return None;
    }
    let n = |i: usize| match arr.get(i) {
        Some(PyJson::Int(d)) => d.trim().parse::<i64>().ok().filter(|v| *v >= 0).map(|v| v as u64),
        _ => None,
    };
    let uuid = arr.get(3).and_then(PyJson::as_str).filter(|s| !s.is_empty())?;
    Some((n(0)?, n(1)?, n(2)?, uuid.to_string()))
}

/// The same 4-list read off an effect arg's serde `Value`.
fn cursor_of_value(v: &Value) -> Option<Cursor> {
    let arr = v.as_array()?;
    if arr.len() != 4 {
        return None;
    }
    let n = |i: usize| arr.get(i).and_then(Value::as_i64).filter(|v| *v >= 0).map(|v| v as u64);
    let uuid = arr.get(3).and_then(Value::as_str).filter(|s| !s.is_empty())?;
    Some((n(0)?, n(1)?, n(2)?, uuid.to_string()))
}

fn cursor_py(c: &Cursor) -> fleetd_infra::pyjson::PyJson {
    use fleetd_infra::pyjson::PyJson;
    PyJson::Array(vec![
        PyJson::int(c.0 as i64),
        PyJson::int(c.1 as i64),
        PyJson::int(c.2 as i64),
        PyJson::str(&c.3),
    ])
}

fn cursor_value(c: &Cursor) -> Value {
    Value::Array(vec![
        Value::from(c.0 as i64),
        Value::from(c.1 as i64),
        Value::from(c.2 as i64),
        Value::String(c.3.clone()),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn first_byte_find_and_prompt_memo_verb_reevaluation() {
        // (a) Exact equivalence with .windows().position() across needles and offsets.
        let hay = b"aab-pid-1x\npid-1\n--pid-pid-1";
        let naive = |needle: &[u8], from: usize| {
            if needle.is_empty() || from >= hay.len() {
                return None;
            }
            hay[from..]
                .windows(needle.len())
                .position(|w| w == needle)
                .map(|p| p + from)
        };
        for needle in [&b"pid-1"[..], b"a", b"x\n", b"zz", b"pid-1--", b"", b"aab-pid-1x\npid-1\n--pid-pid-1!"] {
            for from in 0..=hay.len() {
                assert_eq!(find(hay, needle, from), naive(needle, from), "{needle:?} from {from}");
            }
        }

        // (b) PROMPT_MEMO caches a no-verb turn (avoiding re-reading the 256 KiB transcript) and
        // immediately re-evaluates to emit `turn_door` once the turn's verb joins `away.prompt_verbs`.
        let global = std::env::temp_dir().join(format!("g5-turn-door-41f4-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&global);
        let chat = global.join("chat");
        std::fs::create_dir_all(&chat).unwrap();
        let session = format!("s-41f4-{}", std::process::id());
        let transcript = global.join(format!("{session}.jsonl"));

        let mut body = String::new();
        let pad = "p".repeat(500);
        for i in 0..550 {
            let line = json!({
                "type": "assistant",
                "sessionId": session,
                "uuid": format!("a-pad-{i}"),
                "message": {"role": "assistant", "content": pad},
            });
            body.push_str(&line.to_string());
            body.push('\n');
        }
        let rec = json!({
            "type": "user",
            "turnOrigin": "human",
            "origin": {"kind": "human"},
            "promptSource": "typed",
            "sessionId": session,
            "promptId": "p-41f4-1",
            "uuid": "u-41f4-1",
            "isSidechain": false,
            "message": {"role": "user", "content": "please fix the flaky test"},
        });
        body.push_str(&rec.to_string());
        body.push('\n');
        assert!(body.len() > 256 * 1024, "fixture must exceed 256 KiB, got {}", body.len());
        std::fs::write(&transcript, &body).unwrap();

        let env = BTreeMap::from([
            ("FLEET_CHAT_NAME".to_string(), "test-seat".to_string()),
            ("FLEET_CHAT_ROOM".to_string(), "main".to_string()),
        ]);
        let mut settings = Settings::new();
        let Value::Object(payload) = json!({
            "hook_event_name": "PreToolUse",
            "session_id": session,
            "prompt_id": "p-41f4-1",
            "transcript_path": transcript.to_string_lossy(),
        }) else {
            unreachable!()
        };

        // First call: scans the tail, caches the line in PROMPT_MEMO, returns None (no configured verb).
        assert!(
            effect(&global, &payload, &chat, &env, &settings).is_none(),
            "ordinary owner prompt names no default door verb"
        );

        // Second call: hits PROMPT_MEMO and verifies only the cached prompt line, never re-reading 256 KiB.
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        assert!(
            effect(&global, &payload, &chat, &env, &settings).is_none(),
            "cached no-verb turn stays None under unchanged verbs"
        );
        let reread = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert!(
            reread < 16 * 1024,
            "PROMPT_MEMO hit must not re-read the 256 KiB transcript, read {reread} bytes"
        );

        // Once "please" is added to away.prompt_verbs, the same turn immediately re-evaluates and emits turn_door.
        settings.insert("away.prompt_verbs".into(), json!(["please"]));
        let eff = effect(&global, &payload, &chat, &env, &settings)
            .expect("adding the turn's verb to away.prompt_verbs must emit turn_door immediately");
        assert_eq!(eff.op, OP);
        assert_eq!(eff.args.get("verb").and_then(Value::as_str), Some("please"));
        assert_eq!(eff.args.get("message").and_then(Value::as_str), Some("fix the flaky test"));

        let _ = std::fs::remove_dir_all(&global);
    }

    /// danger: stuck: turn_door::probe_prompt_memo re-reads the prompt line from disk on every settled PreToolUse call
    #[test]
    fn settled_prompt_memo_hit_reads_zero_bytes_on_repeat_pretool() {
        let global = std::env::temp_dir().join(format!(
            "g5-turndoor-settled-{}-{}",
            std::process::id(),
            fleetd_infra::time::unix_now_ns().unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&global);
        let chat = global.join("chat");
        std::fs::create_dir_all(&chat).unwrap();
        let session = "sess-turndoor-settled";
        let transcript = global.join(format!("{session}.jsonl"));
        let rec = json!({
            "type": "user",
            "sessionId": session,
            "promptId": "p-settled-1",
            "uuid": "u-settled-1",
            "isSidechain": false,
            "message": {"role": "user", "content": format!("status check {}", "w".repeat(16 * 1024))},
        });
        std::fs::write(&transcript, format!("{rec}\n")).unwrap();

        let env = BTreeMap::from([
            ("FLEET_CHAT_NAME".to_string(), "test-seat".to_string()),
            ("FLEET_CHAT_ROOM".to_string(), "main".to_string()),
        ]);
        let settings = Settings::new();
        let Value::Object(payload) = json!({
            "hook_event_name": "PreToolUse",
            "session_id": session,
            "prompt_id": "p-settled-1",
            "transcript_path": transcript.to_string_lossy(),
        }) else {
            unreachable!()
        };

        assert!(effect(&global, &payload, &chat, &env, &settings).is_none());
        let _clock = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(5));

        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for _ in 0..10 {
            assert!(effect(&global, &payload, &chat, &env, &settings).is_none());
        }
        let delta = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        let _ = std::fs::remove_dir_all(&global);
        assert!(
            delta < 2048,
            "10 settled repeat PreToolUse turn_door::effect calls must read < 2 KiB, read {delta} B"
        );
    }
}
