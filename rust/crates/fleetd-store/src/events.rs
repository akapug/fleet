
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

pub const DIRNAME: &str = "events";
pub const LOGNAME: &str = "events.jsonl";
/// The receipt ledger beside the journal, under the same lock.
pub const RECEIPTS: &str = "events-receipts.jsonl";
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
type ReceiptKey = (String, String);

struct Ledger {
    rows: HashMap<ReceiptKey, Receipt>,
    read_at: u64,
    commit_seq: u64,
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

    /// `fleetd.events_receipts_max`: the most receipts the in-process ledger holds.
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

    fn append(&self, call: &Call<'_>) -> Result<Value, Refusal> {
        let request = call.request;
        let Some(text) = request.get("text").and_then(Value::as_str) else {
            return Err(refusal(
                "invalid_request",
                "events.append needs a string text",
            ));
        };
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
        let actor = call
            .session_id()
            .filter(|s| !s.is_empty())
            .or_else(|| call.caller_text("principal_id").filter(|s| !s.is_empty()))
            .unwrap_or("cli")
            .to_string();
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
                "UNAPPLIED" => retry = Some(found),
                _ => return Err(refusal("storage_io", "unknown receipt state")),
            }
        }

        let mut rotated = false;
        if self.log_size()? > EVENTS_MAX {
            self.rotate(&mut led)?;
            rotated = true;
        }
        let offset = self.repair_tail()?;
        let gen = led.gen;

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

/// Up to `n` lines from byte `offset`, and the offset after the last examined one.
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

fn append_locked(path: &Path, line: &[u8]) -> std::io::Result<()> {
    let mut options = OpenOptions::new();
    options.append(true).create(true).mode(0o600);
    let mut file = open_no_follow(path, &mut options, false)?;
    file.write_all(line)?;
    file.sync_data()
}

pub mod receipts {
    use super::{append_locked, cut_marked, open_no_follow, EVENTS_MAX, SUMMARY_MAX, SUMMARY_WIDTH};
    use serde_json::{json, Value};
    use std::fs::{self, OpenOptions};
    use std::os::unix::fs::DirBuilderExt;
    use std::path::{Path, PathBuf};

    pub fn path(home: &Path) -> PathBuf {
        home.join(".state").join("events.jsonl")
    }

    fn rotated(path: &Path) -> PathBuf {
        let mut name = path.as_os_str().to_owned();
        name.push(".1");
        PathBuf::from(name)
    }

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

    /// Past `fleetd.events_receipts_max` the COMMITTED receipts with the lowest sequence go first; a PENDING one is
    /// never dropped.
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
    fn the_operation_key_grammar_is_priors() {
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
        let (lines, end) = lines_from(bytes, 99, 2);
        assert_eq!(lines, vec!["one", "two"], "past the end restarts");
        assert_eq!(end, 8);
    }

    #[test]
    fn a_garbled_line_empties_the_window_and_still_advances_a_resume() {
        let bytes: &[u8] = b"one\n\xff\xff\nthree\n";
        assert_eq!(
            last_lines(bytes, 3),
            Vec::<String>::new(),
            "an undecodable served line fails the whole window open-empty"
        );
        assert_eq!(last_lines(bytes, 1), vec!["three"], "the clean tail still reads");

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
    fn the_rotation_suffix_is_the_generation_prior_names() {
        assert_eq!(
            rotated_path(Path::new("/x/events.jsonl")),
            Path::new("/x/events.jsonl.1")
        );
    }
}

#[cfg(test)]
mod ledger_stream_tooth {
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
