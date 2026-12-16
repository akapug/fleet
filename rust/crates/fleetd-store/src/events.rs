//! Gen3's event journal and the two ops that own it (`fleetd/eventsops.py`; the native twin is gen3's
//! `rust/crates/fleetd-bin/src/events.rs`): `events.append` writes one row to
//! `<state_root>/events/events.jsonl` under `events/writer.lock`, rotating one generation at
//! `EVENTS_MAX`; `events.tail` reads a bounded window (the last `n`, or a byte-offset resume through
//! `since`) and answers `{rows, offset}`.
//!
//! The row is gen3's: `{v:1, ts, actor, verb, target, summary[, summary_full][, op_id]}`, with
//! `summary` cut at `SUMMARY_WIDTH` and the whole value beside it at `SUMMARY_MAX` (pk.py
//! `cut_marked`); `verb` is the request's `kind`.
//!
//! `events.append` is idempotent on the caller's key: the same key returns the first commit's
//! receipt and journals no second row, and the same key with a different caller or payload is
//! `idempotency_conflict` (gen3 `writejournal.apply_append`). Gen3 keeps that in a sqlite
//! `WriteJournal`; gen5 carries no sqlite, so the receipt ledger is a file beside the journal under
//! the same `events/writer.lock`: `events/events-receipts.jsonl`, one line when an append is
//! admitted (`PENDING`, with the journal generation and byte offset it will write at) and one when
//! it lands (`COMMITTED`, with its result) or is settled `UNAPPLIED`. A `PENDING` whose row is at
//! its pinned `(journal_gen, offset)` after a crash is a commit; one whose row is not is an attempt
//! that never landed and is retried under the SAME `op_id`/`commit_seq` (gen3 `recover_pending`).
//! Every rotation settles all `PENDING` receipts against the generation about to become `.1` BEFORE
//! the rename (gen3 `_settle_pending_locked`), and every append repairs a torn tail and re-pins
//! before it writes (gen3 `_repair_unterminated_tail_locked`), so 2+ rotations never discard a
//! `PENDING` witness or cause a duplicate append. `journal_gen` rides the ledger as `meta` lines.
//!
//! The [`receipts`] submodule is the other journal gen3 keeps: `pk.event`'s mutation-receipt trail
//! (`<home>/.state/events.jsonl`), which `fleet store add` writes and `fleet store events` reads.

use crate::settings_ops;
use crate::time;
use fleetd_infra::crypto;
use fleetd_infra::duty::{Call, Duty, Refusal, Writes};
use fleetd_infra::fs::{open_no_follow, sync_dir, LockGuard};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// The journal's directory under the state root and the log's filename (gen3 eventsops `_DIRNAME`,
/// `_LOGNAME`).
pub const DIRNAME: &str = "events";
pub const LOGNAME: &str = "events.jsonl";
/// The receipt ledger beside the journal, under the same lock.
pub const RECEIPTS: &str = "events-receipts.jsonl";
/// `events.tail`'s default and its contract bound (gen3 `_DEFAULT_TAIL`, `_MAX_TAIL`).
pub const DEFAULT_TAIL: usize = 20;
pub const MAX_TAIL: usize = 4096;
/// The journal rotates one generation (`events.jsonl.1`) above this size (pk.py `EVENTS_MAX`).
pub const EVENTS_MAX: u64 = 5 * 1024 * 1024;
/// The summary's display width and storage bound (pk.py `SUMMARY_WIDTH`, `SUMMARY_MAX`).
pub const SUMMARY_WIDTH: usize = 200;
pub const SUMMARY_MAX: usize = 4000;
/// Default bounded wait for `events/writer.lock` (`fleetd.events_writer_lock_wait_ms`).
const LOCK_WAIT_MS: u64 = 2000;
const LOCK_POLL_MS: u64 = 10;
/// Default for `fleetd.events_receipts_max`: the receipts the in-process ledger holds.
const RECEIPTS_MAX: u64 = 16_384;
/// The witness probe and tail repair never scan past one record (gen3
/// `writejournal.MAX_WITNESS_RECORD_BYTES`).
const MAX_WITNESS_RECORD_BYTES: usize = 64 * 1024;

/// The ops this duty answers; each is a handler row of duty 11 in the route table.
pub const OPS: [&str; 2] = ["events.append", "events.tail"];

fn refusal(code: &'static str, detail: impl Into<String>) -> Refusal {
    Refusal::with(code, detail)
}

/// `text` bounded to `keep` characters, saying so when anything is lost (pk.py `cut_marked`): a value
/// that fits comes back byte-identical, so the notice is evidence of a real loss.
pub fn cut_marked(text: &str, keep: usize) -> String {
    let total = text.chars().count();
    if total <= keep {
        return text.to_string();
    }
    let head: String = text.chars().take(keep).collect();
    format!("{head}{}", cut_notice(keep, total))
}

/// The notice that turns a cut value into one which says it was cut (pk.py `cut_notice`).
pub fn cut_notice(kept: usize, total: usize) -> String {
    format!(" … [cut: {kept} of {total} chars]")
}

/// The operation-key grammar gen3 admits after `append:`: 1..256 characters, first alphanumeric, then
/// `[A-Za-z0-9_.:/-]` (eventsops `_IDEMPOTENCY_KEY`).
pub fn key_ok(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() || bytes.len() > 256 {
        return false;
    }
    if !bytes[0].is_ascii_alphanumeric() {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'/' | b'-'))
}

/// One admitted-or-landed append, as the receipt ledger holds it.
#[derive(Clone, Debug)]
struct Receipt {
    op_key: String,
    principal_id: String,
    op_id: String,
    commit_seq: u64,
    actor: String,
    payload_hash: String,
    offset: u64,
    /// The journal generation the pinned `offset` lives in (gen3 `journal_gen`);
    /// `None` only on rows written before generations were pinned.
    gen: Option<u64>,
    state: String,
    result: Value,
}

impl Receipt {
    fn committed(&self) -> bool {
        self.state == "COMMITTED"
    }
}

/// The in-process half of the ledger: what the receipt file last said, and how far it has been read.
/// The receipt rows by gen3's key: `(op_key, principal_id)`. A key is the CALLER's, so another
/// principal reusing it is another write, not a replay (`writejournal.apply_append`'s lookup).
type ReceiptKey = (String, String);

struct Ledger {
    rows: HashMap<ReceiptKey, Receipt>,
    read_at: u64,
    commit_seq: u64,
    /// The current journal generation (gen3 `write_meta.journal_gen`), carried on the
    /// ledger's `meta` lines; generations start at 1.
    gen: u64,
}

impl Default for Ledger {
    fn default() -> Self {
        Self {
            rows: HashMap::new(),
            read_at: 0,
            commit_seq: 0,
            gen: 1,
        }
    }
}

/// Duty 11's event journal: `events.append` and `events.tail` over one state root.
pub struct EventsDuty {
    state_root: PathBuf,
    settings_root: PathBuf,
    ledger: Mutex<Ledger>,
}

impl EventsDuty {
    pub fn new(state_root: &Path) -> Self {
        Self {
            state_root: state_root.to_path_buf(),
            settings_root: state_root.to_path_buf(),
            ledger: Mutex::new(Ledger::default()),
        }
    }

    /// Override the directory `settings.json` is read from (the estate's `_global` directory when
    /// `state_root` is `<global>/fleetd-front`).
    pub fn with_settings_root(mut self, settings_root: &Path) -> Self { self.settings_root = settings_root.to_path_buf(); self }

    fn dir(&self) -> PathBuf {
        self.state_root.join(DIRNAME)
    }

    fn log(&self) -> PathBuf {
        self.dir().join(LOGNAME)
    }

    fn receipts(&self) -> PathBuf {
        self.dir().join(RECEIPTS)
    }

    fn ledger(&self) -> std::sync::MutexGuard<'_, Ledger> {
        self.ledger.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Take `events/writer.lock`, bounded by `fleetd.events_writer_lock_wait_ms` (gen3 `_lock_wait_ms`).
    fn lock(&self) -> Result<LockGuard, Refusal> {
        let dir = self.dir();
        let _ = fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(&dir);
        if !dir.is_dir() {
            return Err(refusal(
                "storage_unavailable",
                "the events directory is unusable",
            ));
        }
        let root = fleetd_infra::fs::effective_settings_root(&self.settings_root);
        let wait = settings_ops::raw_setting_value(root, "fleetd.events_writer_lock_wait_ms").and_then(|v| v.as_u64()).unwrap_or(LOCK_WAIT_MS);
        LockGuard::exclusive_until(
            &dir.join("writer.lock"),
            Instant::now() + fleetd_infra::time::safe_duration_secs(wait as f64 / 1000.0),
            Duration::from_millis(LOCK_POLL_MS),
        )
        .map_err(|_| refusal("storage_io", "events/writer.lock held past its wait"))
    }

    /// `fleetd.events_receipts_max`: the most receipts the in-process ledger holds (12-07 heap census: one per append
    /// ever made, never dropped). gen3 keeps them in sqlite on disk and compacts COMMITTED ones past a retention
    /// (writejournal.py `compact_committed`); here the oldest COMMITTED go first, a PENDING or UNAPPLIED one never.
    fn receipts_max(&self) -> usize {
        settings_ops::raw_setting_value(&self.state_root, "fleetd.events_receipts_max")
            .and_then(|v| v.as_u64())
            .filter(|n| *n > 0)
            .unwrap_or(RECEIPTS_MAX) as usize
    }

    /// Fold the receipt lines appended since the last read (the caller holds the lock). A line that
    /// does not read is skipped: the journal itself is the record, the ledger only replays.
    fn refresh(&self, led: &mut Ledger) -> Result<(), Refusal> {
        let got = self.fold_receipts(led);
        hold_receipts(led, self.receipts_max());
        got
    }

    fn fold_receipts(&self, led: &mut Ledger) -> Result<(), Refusal> {
        let path = self.receipts();
        let mut options = OpenOptions::new();
        options.read(true);
        let mut file = match open_no_follow(&path, &mut options, true) {
            Ok(f) => f,
            // A ledger that vanished after rows were folded was wiped, not
            // born empty: the fold restarts so a recreated file is read whole.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if led.read_at > 0 {
                    led.read_at = 0;
                    led.rows.clear();
                    led.commit_seq = 0;
                    led.gen = 1;
                }
                return Ok(());
            }
            Err(_) => {
                return Err(refusal(
                    "storage_unavailable",
                    "the receipt ledger cannot be read",
                ))
            }
        };
        if !file.metadata().map(|m| m.is_file()).unwrap_or(false) {
            return Err(refusal(
                "storage_unavailable",
                "the receipt ledger is not a regular file",
            ));
        }
        // The ledger is append-only by contract; a file that shrank or was
        // replaced underneath the cache invalidates every folded row, so the
        // fold restarts from byte 0 (gen3 reads its journal fresh each call).
        if file.metadata().map(|m| m.len()).unwrap_or(0) < led.read_at {
            led.read_at = 0;
            led.rows.clear();
            led.commit_seq = 0;
            led.gen = 1;
        }
        use std::io::{Seek, SeekFrom};
        if file.seek(SeekFrom::Start(led.read_at)).is_err() {
            return Ok(());
        }
        let mut fresh = Vec::new();
        if file.read_to_end(&mut fresh).is_err() {
            return Ok(());
        }
        let Some(at) = fresh.iter().rposition(|b| *b == b'\n') else {
            return Ok(());
        };
        led.read_at += at as u64 + 1;
        for line in fresh[..=at].split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
            let Ok(row) = serde_json::from_slice::<Value>(line) else {
                continue;
            };
            // A `meta` line carries the journal generation a rotation bumped
            // (gen3 `write_meta.journal_gen`); file order is chronological, last wins.
            if row.get("meta").and_then(Value::as_bool) == Some(true) {
                if let Some(g) = row.get("journal_gen").and_then(Value::as_u64) {
                    led.gen = g;
                }
                continue;
            }
            let text = |k: &str| {
                row.get(k)
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string()
            };
            let Some(op_key) = row.get("op_key").and_then(Value::as_str) else {
                continue;
            };
            let principal_id = text("principal_id");
            let key = (op_key.to_string(), principal_id.clone());
            if row.get("state").and_then(Value::as_str) != Some("COMMITTED")
                && led.rows.get(&key).is_some_and(Receipt::committed)
            {
                continue;
            }
            let receipt = Receipt {
                op_key: op_key.to_string(),
                principal_id,
                op_id: text("op_id"),
                commit_seq: row.get("commit_seq").and_then(Value::as_u64).unwrap_or(0),
                actor: text("actor"),
                payload_hash: text("payload_hash"),
                offset: row.get("offset").and_then(Value::as_u64).unwrap_or(0),
                gen: row.get("gen").and_then(Value::as_u64),
                state: text("state"),
                result: row.get("result").cloned().unwrap_or_else(|| json!({})),
            };
            led.commit_seq = led.commit_seq.max(receipt.commit_seq);
            led.rows.insert(
                (receipt.op_key.clone(), receipt.principal_id.clone()),
                receipt,
            );
        }
        Ok(())
    }

    /// One line of the receipt ledger; the caller holds the lock. A written
    /// line is already folded into `led.rows` by the caller, so `read_at`
    /// advances past it here — the fold then reads only lines it did not
    /// write, and a file that shrank below `read_at` was rewritten, not
    /// appended to (the fold restarts from byte 0).
    fn note(&self, led: &mut Ledger, receipt: &Receipt) -> Result<(), Refusal> {
        let mut row = json!({
            "op_key": receipt.op_key,
            "principal_id": receipt.principal_id,
            "op_id": receipt.op_id,
            "commit_seq": receipt.commit_seq,
            "actor": receipt.actor,
            "payload_hash": receipt.payload_hash,
            "offset": receipt.offset,
            "state": receipt.state,
        });
        if let Some(gen) = receipt.gen {
            row["gen"] = json!(gen);
        }
        if receipt.committed() {
            row["result"] = receipt.result.clone();
        }
        let mut line = fleetd_infra::json::encode(&row)
            .map_err(|_| refusal("storage_io", "the receipt ledger could not be encoded"))?;
        line.push(b'\n');
        append_locked(&self.receipts(), &line)
            .map_err(|_| refusal("storage_io", "the receipt ledger could not be written"))?;
        led.read_at += line.len() as u64;
        Ok(())
    }

    /// The pinned-generation witness probe — gen3 `_witness_contains_op_id`
    /// (writejournal.py:187-243): read AT MOST one `\n`-terminated record at the
    /// pinned offset of the pinned generation file (`current` or `.1`), and
    /// promote only a complete frame naming `op_id`. Fails closed (`storage_io`)
    /// on an unreadable witness or an out-of-range generation; a missing file,
    /// an empty pin, an unterminated frame or a different `op_id` is a miss.
    fn witness(&self, receipt: &Receipt, current_gen: u64) -> Result<bool, Refusal> {
        // A receipt written before generations were pinned carries no `gen`;
        // its offset can only mean the generation that was current then, which
        // a later rotation has already overwritten — probe the current file,
        // the same bounded read the pre-generation code made.
        let pinned = receipt.gen.unwrap_or(current_gen);
        let candidate = if pinned == current_gen {
            self.log()
        } else if pinned + 1 == current_gen {
            rotated_path(&self.log())
        } else {
            return Err(refusal(
                "storage_io",
                format!(
                    "pending witness generation {pinned} out of range for current generation {current_gen}"
                ),
            ));
        };
        let meta = match fs::symlink_metadata(&candidate) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(_) => return Err(refusal("storage_io", "witness stat failed")),
            Ok(m) => m,
        };
        if !meta.file_type().is_file() {
            return Err(refusal(
                "storage_io",
                "witness path is not a regular file",
            ));
        }
        let size = meta.len();
        if receipt.offset > size {
            return Err(refusal(
                "storage_io",
                format!(
                    "witness offset {} exceeds file length {}",
                    receipt.offset, size
                ),
            ));
        }
        if receipt.offset == size {
            return Ok(false);
        }
        let mut options = OpenOptions::new();
        options.read(true);
        let file = open_no_follow(&candidate, &mut options, true)
            .map_err(|_| refusal("storage_io", "witness read failed"))?;
        // gen3 `fh.readline(MAX+1)`: read AT MOST ONE `\n`-terminated record —
        // never the prefix before the pin nor a long tail after it.
        let want = ((size - receipt.offset).min(MAX_WITNESS_RECORD_BYTES as u64 + 1)) as usize;
        let raw = read_full(&file, receipt.offset, want);
        let line: &[u8] = match raw.iter().position(|&b| b == b'\n') {
            Some(nl) => &raw[..=nl],
            None => &raw[..],
        };
        if line.len() > MAX_WITNESS_RECORD_BYTES {
            return Err(refusal(
                "storage_io",
                "witness record exceeds MAX_WITNESS_RECORD_BYTES",
            ));
        }
        // Only a COMPLETE newline-terminated frame is a valid witness; an
        // unterminated frame is an interrupted/torn tail and must not promote.
        if !line.ends_with(b"\n") {
            return Ok(false);
        }
        let seg = &line[..line.len() - 1];
        if seg.is_empty() {
            return Ok(false);
        }
        let found = serde_json::from_slice::<Value>(seg)
            .ok()
            .and_then(|v| v.get("op_id").and_then(Value::as_str).map(str::to_string))
            .is_some_and(|id| id == receipt.op_id);
        if found {
            // Prove witness durability (file fsync; the directory sync is
            // best-effort as everywhere else here) BEFORE promoting.
            file.sync_all()
                .map_err(|_| refusal("storage_io", "witness fsync failed"))?;
            let _ = sync_dir(candidate.parent().unwrap_or(Path::new(".")));
        }
        Ok(found)
    }

    /// Settle every `PENDING` receipt against the generation about to become
    /// `.1`, BEFORE the rename overwrites it — gen3 `_rotate_locked` ->
    /// `_settle_pending_locked` (writejournal.py:304-327, 433-437): every
    /// PENDING row is durably settled (`COMMITTED` if its pinned witness is
    /// found, `UNAPPLIED` if not), so even 2+ rotations never discard a
    /// `PENDING` witness or cause a duplicate append. Caller holds `writer.lock`.
    fn settle_pending(&self, led: &mut Ledger) -> Result<(), Refusal> {
        let current_gen = led.gen;
        let pending: Vec<Receipt> = led
            .rows
            .values()
            .filter(|r| r.state == "PENDING")
            .cloned()
            .collect();
        for rec in pending {
            let settled = if self.witness(&rec, current_gen)? {
                Receipt {
                    state: "COMMITTED".into(),
                    result: json!({"appended": true, "rotated": false}),
                    ..rec.clone()
                }
            } else {
                Receipt {
                    state: "UNAPPLIED".into(),
                    ..rec.clone()
                }
            };
            self.note(led, &settled)?;
            led.rows.insert(
                (settled.op_key.clone(), settled.principal_id.clone()),
                settled,
            );
        }
        Ok(())
    }

    /// Rotate `events.jsonl` to `.1` — gen3 `_rotate_locked`: settle pending
    /// receipts against the current generation FIRST, then rename, sync the
    /// directory and bump the persisted `journal_gen` on a `meta` line.
    /// Caller holds `writer.lock`.
    fn rotate(&self, led: &mut Ledger) -> Result<(), Refusal> {
        self.settle_pending(led)?;
        fs::rename(self.log(), rotated_path(&self.log()))
            .map_err(|_| refusal("storage_io", "log rotate failed"))?;
        let _ = sync_dir(&self.dir());
        let new_gen = led.gen + 1;
        let meta = json!({"meta": true, "journal_gen": new_gen});
        let mut line = fleetd_infra::json::encode(&meta)
            .map_err(|_| refusal("storage_io", "the receipt ledger could not be encoded"))?;
        line.push(b'\n');
        append_locked(&self.receipts(), &line)
            .map_err(|_| refusal("storage_io", "the receipt ledger could not be written"))?;
        led.read_at += line.len() as u64;
        led.gen = new_gen;
        Ok(())
    }

    /// The length of the journal; a missing path is 0 and a non-regular one is
    /// `storage_io` (gen3 `_current_log_size`, lstat semantics: a symlink is
    /// not regular). Caller holds `writer.lock`.
    fn log_size(&self) -> Result<u64, Refusal> {
        match fs::symlink_metadata(self.log()) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(0),
            Err(_) => Err(refusal("storage_io", "log stat failed")),
            Ok(m) if !m.file_type().is_file() => {
                Err(refusal("storage_io", "log path is not a regular file"))
            }
            Ok(m) => Ok(m.len()),
        }
    }

    /// Truncate a torn/unterminated tail back to the last complete `\n` —
    /// gen3 `_repair_unterminated_tail_locked`: two JSON records must never
    /// concatenate. Answers the offset the next row lands at. Caller holds
    /// `writer.lock`.
    fn repair_tail(&self) -> Result<u64, Refusal> {
        let path = self.log();
        let meta = match fs::symlink_metadata(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(_) => return Err(refusal("storage_io", "tail stat failed")),
            Ok(m) => m,
        };
        if !meta.file_type().is_file() {
            return Err(refusal("storage_io", "log path is not a regular file"));
        }
        let size = meta.len();
        if size == 0 {
            return Ok(0);
        }
        let mut options = OpenOptions::new();
        options.read(true).write(true);
        let file = open_no_follow(&path, &mut options, true)
            .map_err(|_| refusal("storage_io", "tail repair failed"))?;
        if size == 1 || read_full(&file, size - 1, 1) == b"\n" {
            return Ok(size);
        }
        let window = size.min(MAX_WITNESS_RECORD_BYTES as u64);
        let start = size - window;
        let buf = read_full(&file, start, window as usize);
        let new_len = match buf.iter().rposition(|&b| b == b'\n') {
            Some(pos) => start + pos as u64 + 1,
            None if start == 0 => 0,
            None => {
                return Err(refusal(
                    "storage_io",
                    "unterminated tail exceeds MAX_WITNESS_RECORD_BYTES",
                ))
            }
        };
        file.set_len(new_len)
            .and_then(|()| file.sync_all())
            .map_err(|_| refusal("storage_io", "tail repair failed"))?;
        Ok(new_len)
    }

    /// `events.append` (gen3 `append_op`, eventsops.py:516): validate, cut, and commit once per
    /// caller key.
    fn append(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        let request = call.request;
        let Some(text) = request.get("text").and_then(Value::as_str) else {
            return Err(refusal(
                "invalid_request",
                "events.append needs a string text",
            ));
        };
        // A member the caller sent as JSON null is PRESENT, and gen3's `request.get` answers it
        // as None, which is not a string: only an ABSENT member takes the default. `key` is the one
        // exception, because gen3's None there means "no key, mint one".
        let kind = match request.get("kind") {
            None => "event".to_string(),
            Some(Value::String(k)) if !k.is_empty() => k.clone(),
            _ => {
                return Err(refusal(
                    "invalid_request",
                    "events.append kind must be a non-empty string",
                ))
            }
        };
        let target = match request.get("target") {
            None => String::new(),
            Some(Value::String(t)) => t.clone(),
            _ => {
                return Err(refusal(
                    "invalid_request",
                    "events.append target must be a string",
                ))
            }
        };
        // THE KEY IS THE CALLER'S: the same key returns the first commit's receipt and journals no
        // second row; no key gets a fresh one, so two bare identical appends stay two events.
        let raw_key = match request.get("key") {
            None | Some(Value::Null) => crypto::hex_encode(
                &crypto::random_bytes::<16>().map_err(|_| Refusal::new("internal_error"))?,
            ),
            Some(Value::String(k)) if key_ok(k) => k.clone(),
            _ => {
                return Err(refusal(
                    "invalid_request",
                    "events.append key must be 1..256 operation-key characters",
                ))
            }
        };
        // gen3 `context.get("session_id") or context.get("principal_id") or "cli"`:
        // Python truthiness, so an EMPTY string falls through exactly like an absent one.
        let actor = call
            .session_id()
            .filter(|s| !s.is_empty())
            .or_else(|| call.caller_text("principal_id").filter(|s| !s.is_empty()))
            .unwrap_or("cli")
            .to_string();
        // gen3 keys the receipt by (op_key, principal_id); with no principal the actor stands in, as
        // `eventsops.append_op` does (`principal_id = context.get("principal_id") or actor`).
        let principal_id = call
            .caller_text("principal_id")
            .filter(|s| !s.is_empty())
            .unwrap_or(actor.as_str())
            .to_string();
        let summary = cut_marked(text, SUMMARY_WIDTH);
        let summary_full =
            (text.chars().count() > SUMMARY_WIDTH).then(|| cut_marked(text, SUMMARY_MAX));
        let mut payload = Map::new();
        payload.insert("actor".into(), Value::from(actor.clone()));
        payload.insert("kind".into(), Value::from(kind.clone()));
        payload.insert("summary".into(), Value::from(summary.clone()));
        if let Some(full) = &summary_full {
            payload.insert("summary_full".into(), Value::from(full.clone()));
        }
        payload.insert("target".into(), Value::from(target.clone()));
        let payload_hash = fleetd_infra::json::encode_compact_sorted(&Value::Object(payload))
            .map(|text| crypto::sha256_hex(text.as_bytes()))
            .map_err(|_| Refusal::new("internal_error"))?;
        let op_key = format!("append:{raw_key}");
        let receipt_key = (op_key.clone(), principal_id.clone());

        let _lock = self.lock()?;
        let mut led = self.ledger();
        self.refresh(&mut led)?;

        // gen3 `apply_append`: the caller/payload conflict is judged BEFORE the
        // state, for every receipt state (COMMITTED, PENDING and UNAPPLIED alike).
        let mut retry: Option<Receipt> = None;
        if let Some(found) = led.rows.get(&receipt_key).cloned() {
            if found.actor != actor || found.payload_hash != payload_hash {
                return Err(refusal(
                    "idempotency_conflict",
                    "key reused with a different caller or payload",
                ));
            }
            match found.state.as_str() {
                "COMMITTED" => return Ok(committed_receipt(&found)),
                "PENDING" => {
                    // ONE bounded witness probe at the pinned generation: the
                    // row landed before the crash, so the attempt is the record
                    // — commit the stored receipt and append nothing (gen3
                    // `already_in_journal` -> `{"appended": true, "rotated": false}`).
                    if self.witness(&found, led.gen)? {
                        let mut committed = found.clone();
                        committed.state = "COMMITTED".into();
                        committed.result = json!({"appended": true, "rotated": false});
                        self.note(&mut led, &committed)?;
                        led.rows.insert(receipt_key.clone(), committed.clone());
                        return Ok(committed_receipt(&committed));
                    }
                    retry = Some(found);
                }
                // `UNAPPLIED` was settled as NOT in the journal, so its pinned
                // generation may since have been overwritten — never probe it;
                // go straight to the re-pin and single append (gen3 parity).
                "UNAPPLIED" => retry = Some(found),
                _ => return Err(refusal("storage_io", "unknown receipt state")),
            }
        }

        // EVERY actual append — fresh, PENDING witness-miss and UNAPPLIED
        // retry alike — rotates and repairs FIRST, then durably re-pins
        // (journal_gen, journal_offset) BEFORE appending (gen3 apply_append).
        let mut rotated = false;
        if self.log_size()? > EVENTS_MAX {
            self.rotate(&mut led)?;
            rotated = true;
        }
        let offset = self.repair_tail()?;
        let gen = led.gen;

        // A retry keeps the FIRST attempt's op_id/commit_seq (gen3 re-pins the
        // same row); only a fresh key mints them.
        let (op_id, commit_seq) = match &retry {
            Some(rec) => (rec.op_id.clone(), rec.commit_seq),
            None => {
                let seq = led.commit_seq + 1;
                let id = format!(
                    "evop-{}",
                    crypto::hex_encode(
                        &crypto::random_bytes::<16>()
                            .map_err(|_| Refusal::new("internal_error"))?,
                    ),
                );
                led.commit_seq = seq;
                (id, seq)
            }
        };
        let pending = Receipt {
            op_key,
            principal_id,
            op_id: op_id.clone(),
            commit_seq,
            actor: actor.clone(),
            payload_hash,
            offset,
            gen: Some(gen),
            state: "PENDING".into(),
            result: json!({}),
        };
        self.note(&mut led, &pending)?;
        led.rows.insert(
            (pending.op_key.clone(), pending.principal_id.clone()),
            pending.clone(),
        );

        let mut row = Map::new();
        row.insert("v".into(), json!(1));
        row.insert(
            "ts".into(),
            Value::from(time::iso_utc(time::now()).unwrap_or_default()),
        );
        row.insert("actor".into(), Value::from(actor));
        row.insert("verb".into(), Value::from(kind));
        row.insert("target".into(), Value::from(target));
        row.insert("summary".into(), Value::from(summary));
        if let Some(full) = summary_full {
            row.insert("summary_full".into(), Value::from(full));
        }
        row.insert("op_id".into(), Value::from(op_id));
        // Write + fsync at the exact pinned boundary (never rotates or truncates).
        let mut line = fleetd_infra::json::encode(&Value::Object(row))
            .map_err(|_| refusal("storage_io", "the event row could not be encoded"))?;
        line.push(b'\n');
        let existed = self.log().symlink_metadata().is_ok();
        append_locked(&self.log(), &line)
            .map_err(|_| refusal("storage_io", "the events journal could not be written"))?;
        if !existed {
            let _ = sync_dir(&self.dir());
        }

        let mut committed = pending;
        committed.state = "COMMITTED".into();
        committed.result = json!({"appended": true, "rotated": rotated});
        self.note(&mut led, &committed)?;
        led.rows.insert(
            (committed.op_key.clone(), committed.principal_id.clone()),
            committed.clone(),
        );
        hold_receipts(&mut led, self.receipts_max());
        Ok(committed_receipt(&committed))
    }

    /// `events.tail` (gen3 `tail_op`, eventsops.py:615): validate, then read the window or the byte
    /// resume.
    fn tail(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        let request = call.request;
        let n = match request.get("n") {
            None => DEFAULT_TAIL as i64,
            Some(v) => v.as_i64().unwrap_or(i64::MIN),
        };
        if !(0..=MAX_TAIL as i64).contains(&n) {
            return Err(refusal(
                "invalid_request",
                format!("events.tail needs n as an integer in [0, {MAX_TAIL}]"),
            ));
        }
        let since = match request.get("since") {
            None => None,
            Some(v) => match v.as_u64() {
                Some(offset) => Some(offset),
                None => {
                    return Err(refusal(
                        "invalid_request",
                        "events.tail since must be a non-negative integer byte offset",
                    ))
                }
            },
        };
        let (rows, offset) = self.window(n as usize, since)?;
        Ok(json!({"rows": rows, "offset": offset}))
    }

    /// (rows, offset): the last `n` rows, or up to `n` rows from byte `since`.
    fn window(&self, n: usize, since: Option<u64>) -> Result<(Vec<Value>, u64), Refusal> {
        let path = self.log();
        let current = read_generation(&path)?;
        match since {
            None => {
                let size = current.as_ref().map(|b| b.len() as u64).unwrap_or(0);
                let mut lines = current
                    .as_deref()
                    .map(|b| last_lines(b, n))
                    .unwrap_or_default();
                if lines.len() < n {
                    // The current generation ran short: the rotated one fills the window, oldest first.
                    let more = match read_generation(&rotated_path(&path))? {
                        Some(bytes) => last_lines(&bytes, n - lines.len()),
                        None => Vec::new(),
                    };
                    let mut combined = more;
                    combined.append(&mut lines);
                    lines = combined;
                }
                Ok((parse_rows(lines), size))
            }
            Some(offset) => {
                let bytes = current.unwrap_or_default();
                let (lines, end) = lines_from(&bytes, offset, n);
                Ok((parse_rows(lines), end))
            }
        }
    }
}

fn rotated_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".1");
    PathBuf::from(name)
}

fn committed_receipt(receipt: &Receipt) -> Value {
    let mut data = receipt.result.clone();
    if !data.is_object() {
        data = json!({});
    }
    data["op_id"] = Value::from(receipt.op_id.clone());
    data["commit_seq"] = Value::from(receipt.commit_seq);
    data
}

impl Duty for EventsDuty {
    /// The receipts ledger held in memory, one row per receipt key (values by size alone), at most
    /// `fleetd.events_receipts_max` beside the receipts still owed a settle.
    fn census(&self) -> Vec<fleetd_infra::heap::Reading> {
        vec![fleetd_infra::heap::Reading::new("store.events.ledger", "events.rs:Ledger::rows", "fleetd.events_receipts_max")
            .bound(self.receipts_max())
            .read(&self.ledger, |r, l| r.entries(l.rows.len()).bytes(fleetd_infra::heap::shallow_hash(&l.rows) as u64))]
    }

    fn number(&self) -> u8 {
        11
    }

    fn ops(&self) -> &[&'static str] {
        &OPS
    }

    fn call(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        if call.caller.is_none() {
            return Err(Refusal::new("authentication_required"));
        }
        match call.op {
            "events.append" => self.append(call),
            "events.tail" => self.tail(call),
            _ => Err(Refusal::new("unsupported_operation")),
        }
    }

    /// `append` writes and `tail` reads; the route table says which (`mutating`), so neither needs a
    /// per-request classifier.
    fn writes(&self, _op: &str) -> Option<Writes> {
        None
    }
}

/// A whole journal generation, or None when there is none. A journal that exists but cannot be read
/// is an error, never an empty one: a caller must never read "no events" off an unreadable log.
fn read_generation(path: &Path) -> Result<Option<Vec<u8>>, Refusal> {
    let mut options = OpenOptions::new();
    options.read(true);
    let mut file = match open_no_follow(path, &mut options, true) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => {
            return Err(refusal(
                "storage_unavailable",
                "the events journal cannot be read",
            ))
        }
    };
    if !file.metadata().map(|m| m.is_file()).unwrap_or(false) {
        return Err(refusal(
            "storage_unavailable",
            "the events journal is not a regular file",
        ));
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|_| refusal("storage_unavailable", "the events journal could not be read"))?;
    Ok(Some(bytes))
}

/// The last `n` lines of one generation: split on `\n`, a trailing empty fragment is no row, and a
/// served line that is not UTF-8 makes the whole window empty (gen3 `_last_lines` returns `([], size)`
/// on an undecodable served segment — fail-open empty, never a partial window).
fn last_lines(bytes: &[u8], n: usize) -> Vec<String> {
    if n == 0 {
        return Vec::new();
    }
    let mut rows: Vec<&[u8]> = bytes.split(|b| *b == b'\n').collect();
    if rows.last().is_some_and(|r| r.is_empty()) {
        rows.pop();
    }
    let start = rows.len().saturating_sub(n);
    rows[start..]
        .iter()
        .map(|line| std::str::from_utf8(line).map(str::to_string))
        .collect::<Result<Vec<_>, _>>()
        .unwrap_or_default()
}

/// Up to `n` lines from byte `offset`, and the offset after the last examined one. An offset past the
/// end is a rotation or a trim, so the read restarts at 0 (gen3 `_lines_from`). Every examined segment
/// counts toward `n`, decodable or not, and advances the cursor, so a resume always makes progress; a
/// segment that is not UTF-8 is skipped like an unparseable line. A buffer tail cut mid-line is not
/// examined; the next call re-reads it whole.
fn lines_from(bytes: &[u8], offset: u64, n: usize) -> (Vec<String>, u64) {
    let size = bytes.len() as u64;
    let mut at = if offset > size { 0 } else { offset };
    if n == 0 || at >= size {
        return (Vec::new(), at);
    }
    let mut lines = Vec::new();
    let mut examined = 0usize;
    while examined < n && at < size {
        let rest = &bytes[at as usize..];
        examined += 1;
        match rest.iter().position(|b| *b == b'\n') {
            Some(end) => {
                if let Ok(text) = std::str::from_utf8(&rest[..end]) {
                    lines.push(text.to_string());
                }
                at += end as u64 + 1;
            }
            None => {
                if let Ok(text) = std::str::from_utf8(rest) {
                    lines.push(text.to_string());
                }
                at = size;
            }
        }
    }
    (lines, at)
}

/// Hold the ledger to `max` receipts: the COMMITTED ones with the lowest commit sequence go first; a PENDING or UNAPPLIED
/// receipt is never dropped (its append is still owed a settle), so those alone may stand above `max`.
fn hold_receipts(led: &mut Ledger, max: usize) {
    if led.rows.len() <= max {
        return;
    }
    let mut done: Vec<(u64, ReceiptKey)> = led.rows.iter().filter(|(_, r)| r.committed()).map(|(k, r)| (r.commit_seq, k.clone())).collect();
    done.sort();
    let over = led.rows.len() - max;
    for (_, key) in done.into_iter().take(over) {
        led.rows.remove(&key);
    }
}

/// The rows of a window: each line parsed as JSON, objects kept and the garbled skipped.
fn parse_rows(lines: Vec<String>) -> Vec<Value> {
    lines
        .into_iter()
        .filter_map(|line| serde_json::from_str::<Value>(&line).ok())
        .filter(Value::is_object)
        .collect()
}

/// `want` bytes from `offset` of an already-open file, fewer at EOF (gen3 `_read_full`).
fn read_full(file: &fs::File, offset: u64, want: usize) -> Vec<u8> {
    let mut out = vec![0u8; want];
    let mut got = 0usize;
    while got < want {
        match file.read_at(&mut out[got..], offset + got as u64) {
            Ok(0) | Err(_) => break,
            Ok(n) => got += n,
        }
    }
    out.truncate(got);
    out
}

/// One append-only write, no-follow, 0600, fsynced (gen3's `O_WRONLY|O_CREAT|O_APPEND|O_NOFOLLOW`).
fn append_locked(path: &Path, line: &[u8]) -> std::io::Result<()> {
    let mut options = OpenOptions::new();
    options.append(true).create(true).mode(0o600);
    let mut file = open_no_follow(path, &mut options, false)?;
    file.write_all(line)?;
    file.sync_data()
}

/// Gen3 `pk.event` / `pk.read_events` (`fleetd/hooks/pk.py:113-210`): the mutation-receipt trail
/// `fleet store add` writes and `fleet store events` reads. Both directions fail open, as gen3
/// documents: a journal that cannot be written never fails the write it describes, and a journal
/// that cannot be read answers with fewer rows, never an error.
pub mod receipts {
    use super::{append_locked, cut_marked, open_no_follow, EVENTS_MAX, SUMMARY_MAX, SUMMARY_WIDTH};
    use serde_json::{json, Value};
    use std::fs::{self, OpenOptions};
    use std::os::unix::fs::DirBuilderExt;
    use std::path::{Path, PathBuf};

    /// `<home>/.state/events.jsonl` — gen3 pk.py `events_path`.
    pub fn path(home: &Path) -> PathBuf {
        home.join(".state").join("events.jsonl")
    }

    fn rotated(path: &Path) -> PathBuf {
        let mut name = path.as_os_str().to_owned();
        name.push(".1");
        PathBuf::from(name)
    }

    /// One `{v, ts, actor, verb, target, summary[, summary_full]}` line, after the write it describes
    /// landed; anything that goes wrong is swallowed (gen3 `pk.event` returns False).
    pub fn record(home: &Path, actor: &str, verb: &str, target: &str, summary: &str, now: f64) {
        let path = path(home);
        let Some(dir) = path.parent() else {
            return;
        };
        if fs::DirBuilder::new().mode(0o700).create(dir).is_err() && !dir.is_dir() {
            return;
        }
        if fs::metadata(&path).map(|m| m.len() > EVENTS_MAX).unwrap_or(false) {
            let _ = fs::rename(&path, rotated(&path));
        }
        let mut row = json!({
            "v": 1,
            "ts": crate::time::iso_utc(now).unwrap_or_default(),
            "actor": if actor.is_empty() { "cli" } else { actor },
            "verb": verb,
            "target": target,
            "summary": cut_marked(summary, SUMMARY_WIDTH),
        });
        if summary.chars().count() > SUMMARY_WIDTH {
            row["summary_full"] = Value::from(cut_marked(summary, SUMMARY_MAX));
        }
        let Ok(mut line) = fleetd_infra::json::encode(&row) else {
            return;
        };
        line.push(b'\n');
        let _ = append_locked(&path, &line);
    }

    /// The recent trail, oldest-first within the last `limit` rows, spanning the rotated generation
    /// when the current file runs short; garbled lines are skipped and any file trouble reads as
    /// fewer rows (gen3 `pk.read_events`).
    pub fn recent(home: &Path, limit: usize) -> Vec<Value> {
        let path = path(home);
        let mut lines = tail_lines(&path, limit);
        if lines.len() < limit {
            let mut older = tail_lines(&rotated(&path), limit - lines.len());
            older.append(&mut lines);
            lines = older;
        }
        lines
            .iter()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(Value::is_object)
            .collect()
    }

    /// The last `limit` lines of one generation (every line read as UTF-8 is one), held `limit` at a time while the file is
    /// read a line at a time (`fleetd_infra::lines`), never whole. A line past the bound counts as a line no row reads.
    fn tail_lines(path: &Path, limit: usize) -> std::collections::VecDeque<String> {
        let mut options = OpenOptions::new();
        options.read(true);
        let mut kept = std::collections::VecDeque::new();
        // fail-open-allow: gen3 `_last_lines` reads an unreadable generation as no rows (eventsops.py:107-121).
        let Ok(file) = open_no_follow(path, &mut options, true) else { return kept };
        let read = fleetd_infra::lines::Lines::new(file, 0).for_each(|line| {
            let text = if line.over_long { Some("") } else { std::str::from_utf8(line.bytes()).ok() };
            if let (Some(text), true) = (text, limit > 0) {
                if kept.len() == limit {
                    kept.pop_front();
                }
                kept.push_back(text.to_string());
            }
        });
        // fail-open-allow: the same gen3 contract, a mid-read failure is no rows.
        if read.is_err() {
            kept.clear();
        }
        kept
    }

}

#[cfg(test)]
mod tests {
    use super::*;

    fn receipt(key: &str, seq: u64, state: &str) -> (ReceiptKey, Receipt) {
        let r = Receipt {
            op_key: key.into(),
            principal_id: "p".into(),
            op_id: format!("evop-{seq}"),
            commit_seq: seq,
            actor: "a".into(),
            payload_hash: "h".into(),
            offset: 0,
            gen: Some(1),
            state: state.into(),
            result: json!({}),
        };
        ((key.into(), "p".into()), r)
    }

    /// 12-07 heap census: the receipt ledger held one row per append ever made. Past `fleetd.events_receipts_max` the
    /// COMMITTED receipts with the lowest sequence go first; a PENDING one is never dropped.
    #[test]
    fn the_receipt_ledger_drops_its_oldest_committed_receipts_past_its_bound() {
        let mut led = Ledger::default();
        led.rows.extend([receipt("pending", 1, "PENDING"), receipt("old", 2, "COMMITTED"), receipt("mid", 3, "COMMITTED"), receipt("new", 4, "COMMITTED")]);
        hold_receipts(&mut led, 2);
        let mut kept: Vec<&str> = led.rows.keys().map(|(k, _)| k.as_str()).collect();
        kept.sort();
        assert_eq!(kept, vec!["new", "pending"]);
        let root = std::env::temp_dir().join(format!("store-events-bound-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let duty = EventsDuty::new(&root);
        assert_eq!(duty.receipts_max(), RECEIPTS_MAX as usize);
        fs::write(root.join("settings.json"), br#"{"fleetd.events_receipts_max": 3}"#).unwrap();
        assert_eq!(duty.receipts_max(), 3);
        let r = duty.census().into_iter().next().unwrap();
        assert_eq!((r.bound_kind.as_str(), r.bound), ("fleetd.events_receipts_max", Some(3)));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_value_that_fits_is_returned_unchanged_and_a_cut_one_says_so() {
        assert_eq!(cut_marked("short", 200), "short");
        let cut = cut_marked(&"x".repeat(205), 200);
        assert_eq!(
            cut.chars().count(),
            200 + cut_notice(200, 205).chars().count()
        );
        assert!(cut.ends_with(" … [cut: 200 of 205 chars]"));
        assert_eq!(
            cut_marked(&"ü".repeat(3), 2),
            format!("üü{}", cut_notice(2, 3))
        );
    }

    #[test]
    fn the_operation_key_grammar_is_gen3s() {
        assert!(key_ok("a"));
        assert!(key_ok("req-bar2-001"));
        assert!(key_ok(&"a".repeat(256)));
        assert!(!key_ok(""));
        assert!(!key_ok(&"a".repeat(257)));
        assert!(!key_ok("-leading-dash"));
        assert!(!key_ok("has space"));
    }

    #[test]
    fn the_window_takes_the_last_n_and_resumes_from_a_byte_offset() {
        let bytes = b"one\ntwo\nthree\n";
        assert_eq!(last_lines(bytes, 2), vec!["two", "three"]);
        assert_eq!(last_lines(bytes, 0), Vec::<String>::new());
        assert_eq!(
            last_lines(b"one\ntwo", 2),
            vec!["one", "two"],
            "no trailing newline"
        );
        let (lines, end) = lines_from(bytes, 0, 2);
        assert_eq!(lines, vec!["one", "two"]);
        assert_eq!(end, 8);
        let (lines, end) = lines_from(bytes, end, 5);
        assert_eq!(lines, vec!["three"]);
        assert_eq!(end, 14);
        // An offset past the end is a rotation or a trim, so the read restarts at 0 and serves the
        // window from the current generation (gen3 `_lines_from`: `if offset > size: offset = 0`).
        let (lines, end) = lines_from(bytes, 99, 2);
        assert_eq!(lines, vec!["one", "two"], "past the end restarts");
        assert_eq!(end, 8);
    }

    #[test]
    fn a_garbled_line_empties_the_window_and_still_advances_a_resume() {
        // A served last-n window holding a line that is not UTF-8 reads EMPTY, never a partial window
        // (gen3 `_last_lines` returns `([], size)` on an undecodable served segment).
        let bytes: &[u8] = b"one\n\xff\xff\nthree\n";
        assert_eq!(
            last_lines(bytes, 3),
            Vec::<String>::new(),
            "an undecodable served line fails the whole window open-empty"
        );
        assert_eq!(last_lines(bytes, 1), vec!["three"], "the clean tail still reads");

        // A resume counts every examined segment, decodable or not, toward n and advances past it, so a
        // garbled line can never wedge a cursor (gen3 `_lines_from`: "a resume must make progress").
        let (lines, end) = lines_from(bytes, 0, 2);
        assert_eq!(lines, vec!["one"], "the garbled segment is skipped, not swapped for a later row");
        assert_eq!(
            end, 7,
            "the cursor advanced past the garbled segment: 4 bytes for `one\\n` plus 3 for the two 0xff bytes and their \\n"
        );
        let (lines, end) = lines_from(bytes, end, 1);
        assert_eq!(lines, vec!["three"], "the next resume lands on the clean row");
        assert_eq!(end, 13, "seven bytes then `three\\n`");
    }

    #[test]
    fn the_rotation_suffix_is_the_generation_gen3_names() {
        assert_eq!(
            rotated_path(Path::new("/x/events.jsonl")),
            Path::new("/x/events.jsonl.1")
        );
    }
}

#[cfg(test)]
mod ledger_stream_tooth {
    //! The 12-07 memory tooth: this reader over a 64 MiB ledger whose answer is small holds at most a quarter of the file
    //! at once (the thread's heap high water, crate::teeth::PeakCounting); read whole, it held the file and more.
    use super::*;
    use crate::teeth::{peak, tooth_ledger, TOOTH_PEAK_MAX};

    fn dir() -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("fleet-ledger-tooth-store-events-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// One kilobyte that is no JSON row.
    fn line() -> Vec<u8> {
        format!("{}\n", "t".repeat(1023)).into_bytes()
    }

    #[test]
    fn a_64_mib_events_journal_keeps_only_its_last_lines() {
        let d = dir();
        tooth_ledger(&receipts::path(&d), &line()).unwrap();
        let (got, held) = peak(|| receipts::recent(&d, 3));
        assert!(got.is_empty(), "no line is a row");
        assert!(held < TOOTH_PEAK_MAX, "recent held {held} bytes over a 64 MiB journal");
        std::fs::remove_dir_all(&d).unwrap();
    }
}
