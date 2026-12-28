//! The long command texts of old jobs, kept once.
//!
//! No setting ever bounded them. The retention round (retention.rs, job.spec_text_mode) takes each such argument
//! out of a finished job's spec past retention.rs Pace::spec_text_days (14 days), keeps its text once in
//! job_spec_texts, and leaves a note with its sha256 and length in its place, all in one transaction. Every read of
//! a job row puts the texts back (sqlite_store.rs read_job_rows), so job.get, a rerun of an old job and the learned
//! kinds see the command as it was sent.
//!
//! The note is itself a command that fails: a fabd from before this file shows it as it is, and a rerun of it exits 97 in
//! place of running half a script. A submit that carries one is refused (server.rs).
//!
//! Down: job.spec_text_mode restore puts every text back into its spec; then nothing names the table and it can be dropped.

use crate::sqlite_store::canon_encode;
use fleetd_infra::crypto::sha256_hex;
use serde_json::{json, Value};

pub const TABLE_SQL: &str = "CREATE TABLE IF NOT EXISTS job_spec_texts (sha256 TEXT PRIMARY KEY, text TEXT NOT NULL) STRICT";
/// In a cut spec: the bytes the cut took out, so the load window counts the spec as it was.
pub const CUT_KEY: &str = "text_cut_bytes";
const NOTE: &str = "exit 97 # this text was cut after job.spec_text_days: sha256 ";

/// A spec row to rewrite: its bytes before, its bytes after, and the texts to keep first (sha256, text).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rewrite {
    pub project: String,
    pub job: String,
    pub was: Vec<u8>,
    pub now: Vec<u8>,
    pub texts: Texts,
}

fn note(text: &str) -> String { format!("{NOTE}{}, {} bytes", sha256_hex(text.as_bytes()), text.len()) }

/// The sha256 a note names, if the argument is one.
pub fn noted(arg: &str) -> Option<&str> {
    let (sha, bytes) = arg.strip_prefix(NOTE)?.strip_suffix(" bytes")?.split_once(", ")?;
    (sha.len() == 64 && sha.bytes().all(|b| b.is_ascii_hexdigit()) && bytes.bytes().all(|b| b.is_ascii_digit())).then_some(sha)
}

/// Each command argument of a spec: its own argv, and the command of the job record in it.
fn each_arg(spec: &mut Value, mut on: impl FnMut(&mut String)) {
    for (key, held) in spec.as_object_mut().into_iter().flatten() {
        let args = if key == "argv" { Some(held) } else { held.get_mut("command") };
        for arg in args.and_then(Value::as_array_mut).into_iter().flatten() {
            if let Value::String(text) = arg { on(text); }
        }
    }
}

/// Texts to keep: (sha256, text).
pub type Texts = Vec<(String, String)>;

/// The spec with each argument of min bytes or more cut to its note, and those texts. None: it holds none.
pub fn cut(stored: &[u8], min: usize) -> Option<(Vec<u8>, Texts)> {
    let mut spec: Value = serde_json::from_slice(stored).ok()?;
    if spec.get(CUT_KEY).is_none() {
        let mut has_note = false;
        each_arg(&mut spec, |arg| { if noted(arg).is_some() { has_note = true; } });
        if has_note { return None; }
    }
    let mut texts = Vec::new();
    each_arg(&mut spec, |arg| {
        if arg.len() < min || noted(arg).is_some() { return; }
        let note = note(arg);
        texts.push((sha256_hex(arg.as_bytes()), std::mem::replace(arg, note)));
    });
    if texts.is_empty() { return None; }
    let whole = stored.len() as u64 + spec.get(CUT_KEY).and_then(Value::as_u64).unwrap_or(0);
    // The count is in the bytes it counts; its own width settles in a turn or two.
    let mut now = Vec::new();
    let mut took = 0;
    for _ in 0..4 {
        spec[CUT_KEY] = json!(took);
        now = canon_encode(&spec);
        let left = whole.saturating_sub(now.len() as u64);
        if left == took { break; }
        took = left;
    }
    (now.len() < stored.len()).then_some((now, texts))
}

/// Put the texts back into a cut spec. A text that is not kept leaves its note. False: the spec was not cut.
pub fn restore(spec: &mut Value, mut text: impl FnMut(&str) -> Option<String>) -> bool {
    if spec.as_object_mut().and_then(|s| s.remove(CUT_KEY)).is_none() { return false; }
    each_arg(spec, |arg| {
        if let Some(whole) = noted(arg).and_then(&mut text) { *arg = whole; }
    });
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cut_spec_is_restored_and_counts_as_long_as_it_was() {
        for n in [600, 990, 1200, 9_990, 100_100] {
            let long = format!("echo \"é\"\n{}", "x".repeat(n));
            let stored = canon_encode(&json!({"argv": ["bash", "-c", long], "record": {"command": ["bash", "-c", long]}, "v": 1}));
            let (now, texts) = cut(&stored, 512).unwrap();
            assert!(now.len() < 700 && texts.len() == 2, "{}", now.len());
            let mut spec: Value = serde_json::from_slice(&now).unwrap();
            let counted = now.len() as u64 + spec[CUT_KEY].as_u64().unwrap();
            assert!(counted.abs_diff(stored.len() as u64) <= 1, "{counted} for {}", stored.len());
            assert_eq!(cut(&now, 512), None, "a cut spec has nothing more to cut");
            assert!(restore(&mut spec, |sha| texts.iter().find(|(s, _)| s == sha).map(|(_, t)| t.clone())));
            assert_eq!(canon_encode(&spec), stored);
        }
    }

    #[test]
    fn a_note_in_a_spec_nobody_cut_is_only_text() {
        let sent = json!({"argv": ["bash", "-c", note("another job's script")]});
        let mut spec = sent.clone();
        assert!(!restore(&mut spec, |_| panic!("no text is looked up")));
        assert_eq!(spec, sent);
    }

    #[test]
    fn an_uncut_spec_that_already_carries_a_note_is_never_cut() {
        let foreign = note("another job's script");
        let long = "x".repeat(600);
        let stored = canon_encode(&json!({"argv": ["bash", "-c", foreign, long], "v": 1}));
        assert_eq!(cut(&stored, 512), None, "cutting would add text_cut_bytes and let restore rewrite the pre-existing note");
    }
}
