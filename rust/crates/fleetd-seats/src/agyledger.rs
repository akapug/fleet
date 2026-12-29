//! What an Antigravity (agy) transcript says of its own helpers and commands, for every reader of the process: the
//! planner's census, the lane census and the helper counts ask [`read`], and nothing else goes through such a
//! transcript whole. A live one is 25 to 130 MB. Now one thread reads while the rest wait for what it finds, and
//! [`crate::followers::Kept`] carries it over a restart.

use fleetd_infra::filecache::FileStamp;
use fleetd_infra::transcript::{is_packed, open_own, partly_packed};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::fs;
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, OnceLock, TryLockError};
use std::time::{Duration, Instant};

const CAP: usize = 256;
const PROOF_BYTES: usize = 64;
/// How much of a transcript one step reads. What a step read is kept, so a parent too big for one count's budget is
/// read to its end over the next ones instead of from its start each time.
const STEP_BYTES: u64 = 8 << 20;
const SPAWNED: &str = "Created the following subagent:";

/// The conversations a transcript spawned, in order, and the background tasks of its own (agy's
/// `<conversation>/task-<n>`: a command it left running, a timer) that started and have not ended.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgyLedger {
    pub ids: Vec<String>,
    pub open: Vec<u64>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Entry {
    pub(crate) tick: u64,
    cursor: u64,
    stamp: FileStamp,
    proof: Vec<u8>,
    ledger: AgyLedger,
}

#[derive(Default)]
pub(crate) struct Store {
    pub(crate) tick: u64,
    /// Transcript bytes scanned so far: what [`crate::followers::Kept`] weighs a save by.
    pub(crate) scanned: u64,
    pub(crate) entries: HashMap<PathBuf, Entry>,
}

impl Store {
    fn keep(&mut self, path: &Path, mut entry: Entry) {
        if !self.entries.contains_key(path) && self.entries.len() >= CAP {
            if let Some(oldest) = self.entries.iter().min_by_key(|(_, e)| e.tick).map(|(k, _)| k.clone()) {
                self.entries.remove(&oldest);
            }
        }
        self.tick = self.tick.wrapping_add(1);
        entry.tick = self.tick;
        self.entries.insert(path.to_path_buf(), entry);
    }

    fn held(&mut self, path: &Path, stamp: &FileStamp) -> Option<Entry> {
        self.tick = self.tick.wrapping_add(1);
        let e = self.entries.get_mut(path).filter(|e| (e.stamp.dev, e.stamp.ino) == (stamp.dev, stamp.ino))?;
        e.tick = self.tick;
        Some(e.clone())
    }
}

pub(crate) fn store() -> MutexGuard<'static, Store> {
    static STORE: OnceLock<Mutex<Store>> = OnceLock::new();
    STORE.get_or_init(Mutex::default).lock().unwrap_or_else(|e| e.into_inner())
}

/// The turn to read, one thread at a time. None: `deadline` passed while another read.
fn turn(deadline: Option<Instant>) -> Option<MutexGuard<'static, ()>> {
    static TURN: Mutex<()> = Mutex::new(());
    loop {
        match TURN.try_lock() {
            Ok(turn) => return Some(turn),
            Err(TryLockError::Poisoned(turn)) => return Some(turn.into_inner()),
            Err(TryLockError::WouldBlock) if deadline.is_some_and(|d| Instant::now() >= d) => return None,
            Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(5)),
        }
    }
}

fn open(path: &Path) -> std::io::Result<fs::File> {
    if is_packed(path) || partly_packed(path) {
        return open_own(path);
    }
    fleetd_infra::fs::open_regular(path)?.map(|(f, _)| f).ok_or_else(|| ErrorKind::NotFound.into())
}

/// The ledger of the transcript at `parent`: 0 bytes of a settled unchanged one, a 64-byte proof of an active unchanged one
/// over 4 KiB, and what was appended of one that grew. One that is not there spawned nothing. Err says why it did not read:
/// "budget" past `deadline` (the next read goes on from where this one stopped), else the path.
pub fn read(parent: &Path, deadline: Option<Instant>) -> Result<AgyLedger, String> {
    let unread = || parent.to_string_lossy().into_owned();
    let mut mine = None;
    loop {
        let stamp = match fs::symlink_metadata(parent) {
            Ok(st) if st.file_type().is_file() => FileStamp::from_meta(&st),
            Err(e) if e.kind() == ErrorKind::NotFound => {
                store().entries.remove(parent);
                return Ok(AgyLedger::default());
            }
            _ => {
                store().entries.remove(parent);
                return Err(unread());
            }
        };
        let held = store().held(parent, &stamp);
        let (mut cursor, mut proof, mut ledger) = (0u64, Vec::new(), AgyLedger::default());
        if let Some(e) = held {
            if stamp.len == e.cursor && e.stamp == stamp && stamp.settled() {
                return Ok(e.ledger);
            }
            let proven = !e.proof.is_empty() && e.cursor >= e.proof.len() as u64 && {
                let mut check = vec![0u8; e.proof.len()];
                open(parent).is_ok_and(|mut f| {
                    f.seek(SeekFrom::Start(e.cursor - e.proof.len() as u64)).is_ok() && f.read_exact(&mut check).is_ok()
                }) && check == e.proof
            };
            if proven && stamp.len == e.cursor && stamp.len > 4096 {
                return Ok(e.ledger);
            }
            if proven && stamp.len > e.cursor {
                (cursor, proof, ledger) = (e.cursor, e.proof, e.ledger);
            }
        }
        if mine.is_none() {
            // Another thread may be reading this very transcript: look again once it is this one's turn.
            mine = Some(turn(deadline).ok_or("budget")?);
            continue;
        }
        let mut f = open(parent).map_err(|_| unread())?;
        f.seek(SeekFrom::Start(cursor)).map_err(|_| unread())?;
        let (me, mut buf) = (conversation(parent), Vec::new());
        loop {
            let got = (&mut f).take(STEP_BYTES).read_to_end(&mut buf).map_err(|_| unread())? as u64;
            let cut = ledger.take(&buf, &me);
            if cut > 0 {
                cursor += cut as u64;
                proof = buf[cut - cut.min(PROOF_BYTES)..cut].to_vec();
                buf.drain(..cut);
            }
            let mut store = store();
            store.scanned += got;
            store.keep(parent, Entry { tick: 0, cursor, stamp, proof: proof.clone(), ledger: ledger.clone() });
            drop(store);
            if got < STEP_BYTES {
                return Ok(ledger);
            }
            if deadline.is_some_and(|d| Instant::now() >= d) {
                return Err("budget".into());
            }
        }
    }
}

/// The conversation id an agy transcript path `<brain>/<id>/.system_generated/logs/transcript.jsonl` belongs to.
fn conversation(path: &Path) -> String {
    path.ancestors().nth(3).and_then(Path::file_name).map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()
}

/// How many of the first bytes of `s` spell an agy id.
pub fn ident(s: &str) -> usize {
    s.bytes().take_while(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-')).count()
}

/// The text of an agy record that IS a spawn, or None for one that only quotes an envelope: agy answers
/// `invoke_subagent` with a `GENERIC` record that opens on the envelope, below its own time stamps and its note of
/// a hook's change. A command's output or a file view that shows a transcript carries the same words further in.
fn spawn_text(rec: &Value) -> Option<&str> {
    let content = rec.get("content").and_then(Value::as_str).filter(|_| rec.get("type").and_then(Value::as_str) == Some("GENERIC"))?;
    let own = ["Created At:", "Completed At:", "A pre-tool hook changed the arguments of this tool call"];
    let first = content.lines().find(|l| !l.trim().is_empty() && !own.iter().any(|p| l.starts_with(p)))?;
    first.starts_with(SPAWNED).then_some(content)
}

fn spawn_ids(content: &str) -> Vec<String> {
    let (mut out, mut from) = (Vec::new(), 0);
    while let Some(at) = content[from..].find(SPAWNED).map(|i| from + i) {
        from = at + 1;
        let rest = content[at + SPAWNED.len()..].trim_start();
        let Some(body) = rest.strip_prefix('{') else { continue };
        let window: String = body.chars().take_while(|c| *c != '}').take(4001).collect();
        let window = &window[..window.char_indices().nth(4000).map_or(window.len(), |(i, _)| i)];
        let found = window.match_indices("\"conversationId\"").find_map(|(i, key)| {
            let tail = body[i + key.len()..].trim_start().strip_prefix(':')?.trim_start().strip_prefix('"')?;
            let n = ident(tail);
            (n > 0 && tail[n..].starts_with('"')).then(|| (tail[..n].to_owned(), body.len() - tail.len() + n + 1))
        });
        if let Some((cid, end)) = found {
            out.push(cid);
            from = content.len() - body.len() + end;
        }
    }
    out
}

/// The task number of `<me>/task-<n>` at the start of `at`, and the text after it.
fn task_at<'a>(at: &'a str, me: &str) -> Option<(u64, &'a str)> {
    let rest = at.strip_prefix(me)?.strip_prefix("/task-")?;
    let n = rest.bytes().take_while(u8::is_ascii_digit).count();
    Some((rest[..n].parse().ok()?, &rest[n..]))
}

impl AgyLedger {
    /// Reads `buf` to its last whole line; returns the bytes read. `me` is the transcript's own conversation id.
    fn take(&mut self, buf: &[u8], me: &str) -> usize {
        let cut = buf.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
        for line in buf[..cut].split(|b| *b == b'\n') {
            // A record is JSON, so one that is not UTF-8 would not parse below either.
            let Ok(text) = std::str::from_utf8(line) else { continue };
            let spawn = text.contains(SPAWNED);
            let task = !me.is_empty() && text.contains("/task-");
            if !spawn && !task {
                continue;
            }
            let Ok(rec) = serde_json::from_slice::<Value>(line) else { continue };
            let Some(content) = rec.get("content").and_then(Value::as_str) else { continue };
            if let Some(content) = spawn_text(&rec).filter(|_| spawn) {
                for cid in spawn_ids(content) {
                    if !self.ids.contains(&cid) {
                        self.ids.push(cid);
                    }
                }
            }
            if task {
                self.task_record(rec["type"].as_str().unwrap_or_default(), rec["status"].as_str().unwrap_or_default(), content, me);
            }
        }
        cut
    }

    /// One record's word on this conversation's own background tasks. A RUNNING step "running as a background task with
    /// task id: <me>/task-<n>" opens one. It ends when a message from it is delivered (its result, its cancel, a timer's
    /// prompt; never the "still running" notice), a kill answers `Task "<me>/task-<n>" cancelled.`, or a status check reads
    /// other than RUNNING.
    fn task_record(&mut self, kind: &str, status: &str, content: &str, me: &str) {
        let at = |pat: &'static str| content.match_indices(pat).filter_map(move |(i, p)| task_at(&content[i + p.len()..], me));
        if kind == "GENERIC" && status == "RUNNING" {
            for (n, _) in at("running as a background task with task id: ") {
                if !self.open.contains(&n) {
                    self.open.push(n);
                }
            }
        }
        let mut ended = Vec::new();
        if kind == "SYSTEM_MESSAGE" {
            for (n, rest) in at("sender=") {
                let line = rest.split('\n').next().unwrap_or_default();
                if line.find(" content=").is_some_and(|c| !line[c + 9..].starts_with("Background command is still running")) {
                    ended.push(n);
                }
            }
        }
        if kind == "GENERIC" {
            ended.extend(at("Task \"").filter(|(_, rest)| rest.starts_with("\" cancelled")).map(|(n, _)| n));
            ended.extend(at("Task: ").filter(|(_, rest)| rest.strip_prefix("\nStatus: ").is_some_and(|s| !s.starts_with("RUNNING"))).map(|(n, _)| n));
        }
        self.open.retain(|n| !ended.contains(n));
    }
}
