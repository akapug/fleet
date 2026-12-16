//! The record of what fleet typed into a pane (gen3 fleetd/hooks/panetyped.py `record`, `digest`, `path`): one append-only
//! row per send, so the owner-words readers (fleetd-hooks `settle::owner_provenance` `Ledgers::pane_sends`) can tell fleet's
//! typing from his. The harness stamps a send into a pane exactly as it stamps the owner's own keys (origin.kind human,
//! promptSource typed), so only the sender knows it typed, and the sender writes it down.
//!
//! A row is `{"at": epoch seconds, "chars": n, "digest": sha256 of the whitespace-folded text, "to": the pane handle, session or
//! seat typed into (null when unknown), "via": the door}`, Python's `json.dumps(row, sort_keys=True)`. The text itself is never
//! written. Gen 5 wrote no row from the reboot until 12-12 (the file's last row, 12-06 21:40Z, is gen3's), so every line fleet
//! typed read as the owner's unless an upkeep wire named it.

use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use crate::pyjson::{self, PyJson};

/// The record's name under `<global>/.state`.
pub const FILE: &str = "panetyped.jsonl";

/// `panetyped.path(global_dir)`: the record under the fleet global dir.
pub fn path(global: &Path) -> PathBuf {
    global.join(".state").join(FILE)
}

/// Python's `str.isspace` for one character (Rust's white space plus the four separators U+001C..U+001F).
fn py_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

/// `panetyped.digest(text)`: sha256 of `" ".join(text.split())`, the form a transcript's words are asked by.
pub fn digest(text: &str) -> String {
    let folded = text.split(py_space).filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" ");
    crate::crypto::sha256_hex(folded.as_bytes())
}

/// `panetyped.record`: append one send's row. A blank text is no send (nothing written, `Ok(false)`).
pub fn record(global: &Path, via: &str, to: Option<&str>, text: &str, at: f64) -> std::io::Result<bool> {
    if text.trim_matches(py_space).is_empty() {
        return Ok(false);
    }
    let to = to.filter(|t| !t.is_empty());
    append(global, &PyJson::obj([
        ("at", PyJson::Float(at)),
        ("chars", PyJson::int(text.chars().count() as i64)),
        ("digest", PyJson::str(&digest(text))),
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

/// What one send's Enter came to, a second row after the send's own (gen5 only; gen3 wrote none): the send's fields plus
/// `submitted`, whether the line left the pane's input box (`null` when nothing proved it), `enters`, the extra Enters typed
/// after the first, and `proof`, which proof decided it ([`Submitted`]). A row reading `submitted: false` is a line that still sits in the box, typed and never
/// sent (12-12 18:01:47Z: a beacon reach line sat in cred-steward-seat-next's box until the owner pressed Enter at 18:04:31Z).
/// The send's own row is written before its keys go, so a reader that asks "did fleet type these words" never waits on
/// this one. A blank text is no send (nothing written, `Ok(false)`).
pub fn record_submitted(global: &Path, via: &str, to: Option<&str>, text: &str, verdict: Submitted<'_>, at: f64) -> std::io::Result<bool> {
    let Submitted { submitted, enters, proof } = verdict;
    if text.trim_matches(py_space).is_empty() {
        return Ok(false);
    }
    let to = to.filter(|t| !t.is_empty());
    append(global, &PyJson::obj([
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

/// Append one row to the record, creating it private.
fn append(global: &Path, row: &PyJson) -> std::io::Result<bool> {
    let line = pyjson::dumps_spaced(row) + "\n";
    let p = path(global);
    if let Some(dir) = p.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut opts = OpenOptions::new();
    opts.append(true).create(true).mode(0o600);
    crate::fs::open_no_follow(&p, &mut opts, true)?.write_all(line.as_bytes())?;
    Ok(true)
}

/// `panetyped.record_quietly`: `record` for a door that types whatever happens; a failure is said on stderr, never raised
/// into the send.
pub fn record_quietly(global: &Path, via: &str, to: Option<&str>, text: &str) {
    let at = crate::time::UtcTimestamp::now().map_or(0.0, crate::time::UtcTimestamp::as_unix_f64);
    if let Err(e) = record(global, via, to, text, at) {
        eprintln!("fleet: a pane send by {via} was not written to the typed record: {e}");
    }
}

/// `record_submitted` for a door that types whatever happens: a failure is said on stderr, never raised.
pub fn record_submitted_quietly(global: &Path, via: &str, to: Option<&str>, text: &str, verdict: Submitted<'_>) {
    let at = crate::time::UtcTimestamp::now().map_or(0.0, crate::time::UtcTimestamp::as_unix_f64);
    if let Err(e) = record_submitted(global, via, to, text, verdict, at) {
        eprintln!("fleet: what a pane send by {via} came to was not written to the typed record: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_row_is_gen3s_shape_and_never_the_text() {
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
