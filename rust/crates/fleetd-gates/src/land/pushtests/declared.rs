
use crate::land::git::{self, PINNED_GIT};
use serde_json::Value;
use std::path::Path;
use std::time::Duration;

const DECLARED: &str = "gate.json";
const PLAIN_PROTOCOL: &str = "unittest";

fn ran_text(r: &git::Ran) -> &str {
    git::py_strip(&r.out)
}

fn unknown(rev: &str, why: &str) -> String {
    format!("which gate this tree declares is UNKNOWN ({DECLARED} at {}: {why})", git::short(rev))
}

fn declared_command(raw: &[u8], rev: &str) -> Result<Option<Vec<String>>, String> {
    let doc = match serde_json::from_slice::<Value>(raw) {
        Ok(Value::Object(doc)) => doc,
        Ok(_) => return Err(unknown(rev, "not an object")),
        Err(e) => return Err(unknown(rev, &e.to_string())),
    };
    let command = match doc.get("command") {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::Array(words))
            if words.first().and_then(Value::as_str).is_some_and(|w| !w.is_empty())
                && words.iter().all(|w| w.as_str().is_some_and(|s| !s.contains('\0'))) =>
        {
            words.iter().filter_map(Value::as_str).map(str::to_owned).collect::<Vec<_>>()
        }
        Some(_) => return Err(unknown(rev, "command is not a list of words")),
    };
    if doc.get("protocol").and_then(Value::as_str) == Some(PLAIN_PROTOCOL)
        && command.get(1).map(String::as_str) == Some("-m")
        && matches!(command.get(2).map(String::as_str), Some("unittest" | "tests"))
    {
        return Ok(None);
    }
    Ok(Some(command))
}

pub(super) fn holds_declaration(root: &Path, rev: &str, bound: Duration) -> Result<bool, String> {
    let listed = git::run(root, &["ls-tree", "--full-tree", "--name-only", rev, "--", DECLARED], bound, &PINNED_GIT);
    if !listed.ok() {
        return Err(unknown(rev, &listed.said(200)));
    }
    Ok(!ran_text(&listed).is_empty())
}

pub(super) fn declared_gate(root: &Path, rev: &str, bound: Duration) -> Result<Option<Vec<String>>, String> {
    match declared_bytes(root, rev, bound)? {
        Some(raw) => declared_command(&raw, rev),
        None => Ok(None),
    }
}

const MAX_DECLARATION_BYTES: usize = 64 * 1024;

/// Read only a bounded regular blob from the candidate. An unreadable entry is not absent.
fn declared_bytes(root: &Path, rev: &str, bound: Duration) -> Result<Option<Vec<u8>>, String> {
    let (rc, listed, err) = git::run_bytes(root, &["ls-tree", "--full-tree", "--long", "-z", rev, "--", DECLARED], bound, &PINNED_GIT, None);
    if rc != 0 {
        return Err(unknown(rev, err.trim()));
    }
    if listed.is_empty() {
        return Ok(None);
    }
    let header = listed.strip_suffix(b"\tgate.json\0").and_then(|s| std::str::from_utf8(s).ok())
        .ok_or_else(|| unknown(rev, "malformed tree entry"))?;
    let mut fields = header.split_ascii_whitespace();
    if !matches!(fields.next(), Some("100644" | "100755")) || fields.next() != Some("blob") {
        return Err(unknown(rev, "not a regular blob"));
    }
    let oid = fields.next().filter(|oid| git::is_oid(oid)).ok_or_else(|| unknown(rev, "invalid blob identity"))?;
    let size = fields.next().and_then(|s| s.parse::<usize>().ok()).ok_or_else(|| unknown(rev, "invalid blob size"))?;
    if fields.next().is_some() || size > MAX_DECLARATION_BYTES {
        return Err(unknown(rev, "invalid or oversized declaration"));
    }
    let (rc, raw, err) = git::run_bytes(root, &["cat-file", "blob", oid], bound, &PINNED_GIT, None);
    if rc != 0 || raw.len() != size {
        return Err(unknown(rev, if rc == 0 { "the blob length changed" } else { err.trim() }));
    }
    Ok(Some(raw))
}
