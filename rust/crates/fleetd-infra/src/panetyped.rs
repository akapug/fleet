
use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::pyjson::{self, PyJson};

/// The record's name under `<global>/.state`.
pub const FILE: &str = "panetyped.jsonl";

/// The typed record's shipped bound: the file keeps its newest whole lines under `panetyped.ledger_max_bytes`,
/// never fewer than [`MIN_LINES`]. 4 MiB holds months of sends at the shipped rate (~40 KB/day live) while the
/// readers' windows (`punt.typed_window_s`, `resumeturn.relay_text_window_secs`) are hours, so the floor never
/// comes near binding.
pub const DEFAULT_MAX_BYTES: u64 = 4 << 20;
/// The fewest whole lines a trim keeps, however far over the byte cap the file sits: far more than any reader's window.
pub const MIN_LINES: usize = 512;

/// One ledger's trim bound: `max_bytes` byte cap with a `min_lines` whole-line floor ([`crate::fs::trim_jsonl_tail`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cap {
    pub max_bytes: u64,
    pub min_lines: usize,
}

impl Default for Cap {
    fn default() -> Self {
        Cap { max_bytes: DEFAULT_MAX_BYTES, min_lines: MIN_LINES }
    }
}

/// `panetyped.path(global_dir)`: the record under the fleet global dir.
pub fn path(global: &Path) -> PathBuf {
    global.join(".state").join(FILE)
}

/// `panetyped.digest(text)`: sha256 of `" ".join(text.split())`, the form a transcript's words are asked by.
pub fn digest(text: &str) -> String {
    let folded = text.split(crate::attribution::py_space).filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" ");
    crate::crypto::sha256_hex(folded.as_bytes())
}

/// `panetyped.record`: append one send's row under the shipped [`Cap`]. A blank text is no send (nothing written,
/// `Ok(false)`).
pub fn record(global: &Path, via: &str, to: Option<&str>, text: &str, at: f64) -> std::io::Result<bool> {
    record_capped(global, via, to, text, at, Cap::default())
}

/// `record` under `cap`: after the append, a file past `cap.max_bytes` is FIFO-trimmed to its newest whole lines
/// ([`crate::fs::trim_jsonl_tail`]). A trim failure is reported, never raised into the send: the row is already down.
pub fn record_capped(global: &Path, via: &str, to: Option<&str>, text: &str, at: f64, cap: Cap) -> std::io::Result<bool> {
    record_within(global, via, to, Some(text), at, cap, LOCK_WAIT)
}

/// [`record_capped`] for a door that may not hold a call up: it waits `wait` for the record's lock, no longer.
pub fn record_within(global: &Path, via: &str, to: Option<&str>, text: Option<&str>, at: f64, cap: Cap, wait: Duration) -> std::io::Result<bool> {
    if text.is_some_and(|t| t.trim_matches(crate::attribution::py_space).is_empty()) {
        return Ok(false);
    }
    let to = to.filter(|t| !t.is_empty());
    append(global, cap, wait, &PyJson::obj([
        ("at", PyJson::Float(at)),
        ("chars", text.map_or(PyJson::Null, |t| PyJson::int(t.chars().count() as i64))),
        ("digest", text.map_or(PyJson::Null, |t| PyJson::str(&digest(t)))),
        ("to", PyJson::opt(to)),
        ("via", PyJson::str(via)),
    ]))
}

/// What one send's Enter came to: `submitted` (`None` when nothing proved either way), `enters` (the extra Enters typed after
/// the first) and `proof`, what decided it: `receipt` (the pane host's own receipt of a turn start, Orca's `--wait-submit`),
/// `screen` (the input box read off the screen), `None` when neither read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Submitted<'a> {
    pub submitted: Option<bool>,
    pub enters: u32,
    pub proof: Option<&'a str>,
}

pub fn record_submitted_capped(global: &Path, via: &str, to: Option<&str>, text: &str, verdict: Submitted<'_>, at: f64, cap: Cap) -> std::io::Result<bool> {
    let Submitted { submitted, enters, proof } = verdict;
    if text.trim_matches(crate::attribution::py_space).is_empty() {
        return Ok(false);
    }
    let to = to.filter(|t| !t.is_empty());
    append(global, cap, LOCK_WAIT, &PyJson::obj([
        ("at", PyJson::Float(at)),
        ("chars", PyJson::int(text.chars().count() as i64)),
        ("digest", PyJson::str(&digest(text))),
        ("enters", PyJson::int(i64::from(enters))),
        ("proof", proof.map_or(PyJson::Null, PyJson::str)),
        ("submitted", submitted.map_or(PyJson::Null, PyJson::Bool)),
        ("to", PyJson::opt(to)),
        ("via", PyJson::str(via)),
    ]))
}

/// Whether the one key `key` a door typed into pane `to` still stands there by this record: a `send` of it that no
/// `take_back` followed. A front that ended between the two leaves exactly that. Any other send into the pane starts the
/// count afresh (a line goes only into a box proven empty). An unread record proves nothing: false.
pub fn key_stands(global: &Path, to: &str, key: &str) -> bool {
    let Ok(bytes) = crate::fs::read_regular(&path(global)) else { return false };
    let (text, want, mut standing) = (String::from_utf8_lossy(&bytes), digest(key), 0_u32);
    for line in text.lines().filter(|line| line.contains(to)) {
        let Some(row) = pyjson::loads(line) else { continue };
        if row.get("to").and_then(|v| v.as_str()) != Some(to) { continue; }
        match row.get("via").and_then(|v| v.as_str()).and_then(|via| via.rsplit('/').next()) {
            Some("take_back") => standing = standing.saturating_sub(1),
            Some("send") if row.get("digest").and_then(|v| v.as_str()) == Some(want.as_str()) => standing += 1,
            Some("send" | "send_into_bare" | "send_fold_input") => standing = 0,
            _ => {}
        }
    }
    standing > 0
}

/// Whether fleet sent exactly `text` into pane `to` between `from` and `until` by this record. An unread record names none.
pub fn sent_between(global: &Path, to: &str, text: &str, from: f64, until: f64) -> bool {
    let Ok(bytes) = crate::fs::read_regular(&path(global)) else { return false };
    let want = digest(text);
    String::from_utf8_lossy(&bytes).lines().filter(|line| line.contains(to) && line.contains(&want)).filter_map(pyjson::loads).any(|row| {
        row.get("to").and_then(|v| v.as_str()) == Some(to) && matches!(row.get("at"), Some(PyJson::Float(at)) if (from..=until).contains(at))
    })
}

/// The record's writer lock wait: `panetyped.jsonl.lock`, taken by every append so the trim's rewrite never races one.
const LOCK_WAIT: Duration = Duration::from_secs(5);
const LOCK_STEP: Duration = Duration::from_millis(5);

/// Append one row to the record, creating it private, then trim it to `cap` when it sits past the byte bound. The
/// append and the trim share `<record>.lock`, so a trim's rename never loses a row another writer just appended.
fn append(global: &Path, cap: Cap, wait: Duration, row: &PyJson) -> std::io::Result<bool> {
    let line = pyjson::dumps_spaced(row) + "\n";
    let p = path(global);
    if let Some(dir) = p.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let lock = p.with_file_name(format!("{}.lock", FILE));
    let _held = crate::fs::LockGuard::exclusive_until(&lock, Instant::now() + wait, LOCK_STEP)?;
    let mut opts = OpenOptions::new();
    opts.append(true).create(true).mode(0o600);
    crate::fs::open_no_follow(&p, &mut opts, true)?.write_all(line.as_bytes())?;
    if let Err(e) = crate::fs::trim_jsonl_tail(&p, cap.max_bytes, cap.min_lines) {
        eprintln!("fleet: the typed record's trim failed: {e}");
    }
    Ok(true)
}

/// `panetyped.record_quietly`: `record` under `cap` for a door that types whatever happens; a failure is said on
/// stderr, never raised into the send.
pub fn record_quietly(global: &Path, via: &str, to: Option<&str>, text: &str, cap: Cap) {
    let at = crate::time::UtcTimestamp::now().map_or(0.0, crate::time::UtcTimestamp::as_unix_f64);
    if let Err(e) = record_capped(global, via, to, text, at, cap) {
        eprintln!("fleet: a pane send by {via} was not written to the typed record: {e}");
    }
}

/// `record_submitted` under `cap` for a door that types whatever happens: a failure is said on stderr, never raised.
pub fn record_submitted_quietly(global: &Path, via: &str, to: Option<&str>, text: &str, verdict: Submitted<'_>, cap: Cap) {
    let at = crate::time::UtcTimestamp::now().map_or(0.0, crate::time::UtcTimestamp::as_unix_f64);
    if let Err(e) = record_submitted_capped(global, via, to, text, verdict, at, cap) {
        eprintln!("fleet: what a pane send by {via} came to was not written to the typed record: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_row_records_metadata_and_digest_never_the_text() {
        let dir = std::env::temp_dir().join(format!("panetyped-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(record(&dir, "orca/send", Some("term_1"), "ship  it\n now", 1_796_621_930.5).unwrap());
        assert!(!record(&dir, "orca/send", Some("term_1"), " \n ", 1.0).unwrap(), "a blank send is no row");
        let body = std::fs::read_to_string(path(&dir)).unwrap();
        assert_eq!(
            body,
            format!("{{\"at\": 1796621930.5, \"chars\": 13, \"digest\": \"{}\", \"to\": \"term_1\", \"via\": \"orca/send\"}}\n", digest("ship it now"))
        );
        assert!(!body.contains("ship"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
