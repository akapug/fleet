//! gen3's follow fence (fleetd/follow.py a8e73dcfbc, \`Follow.custody_path\` :702): \`<ledger>.custody.json\` beside the task
//! record, the cursor every append moves and every read proves. It names the record's file identity, the byte offset the
//! last fenced append ended at and the sha256 of every byte before it; an append first writes a \`pending\` intent holding
//! the line it is about to add (\`_append_rows_unlocked\` :1121-1162), then the \`committed\` cursor past it. A reader that
//! finds the record longer than the fence, replaced, rewritten or mid-intent refuses every call (\`_state_locked\` :975-1017)
//! until an operator restores the bytes and reconciles the cursor.
//!
//! The file contract is gen3's byte for byte, because the two releases share it across a cutover and its rollback: the
//! same name, the same fields in the same order, \`json.dumps(doc, ensure_ascii=False)\` and a newline, replaced atomically,
//! private (0600), the file and its directory synced. The cursor token a refusal names is gen3's \`_custody_token\`: the
//! sha256 of \`json.dumps(doc, sort_keys=True, ensure_ascii=False)\` over the doc as read, unknown fields included.
//!
//! This is not \`custody.json\` (crate::actuator, \`custody.store_file\`): that is gen3's custody.sqlite lease store ported to
//! a file, a different contract gen3 keeps beside this one.

use fleetd_infra::crypto::{sha256_hex, Sha256Running};
use fleetd_infra::fs::{open_no_follow, replace_atomic, ReplaceOptions};
use fleetd_infra::peer::effective_uid as euid;
use fleetd_infra::pyjson::{dumps_spaced_utf8, PyJson};
use serde_json::Value;
use std::fs::{File, Metadata, OpenOptions};
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// gen3 ledgerfile.MAX_EVENT_BYTES: a pending line is at most one event, the fence file at most three.
pub const MAX_EVENT_BYTES: u64 = 64 * 1024;

/// gen3 foldcheckpoint.identity: [st_dev, st_ino, st_size, st_mtime_ns, st_ctime_ns].
pub fn identity(m: &Metadata) -> [i64; 5] {
    [
        m.dev() as i64,
        m.ino() as i64,
        m.size() as i64,
        m.mtime().saturating_mul(1_000_000_000).saturating_add(m.mtime_nsec()),
        m.ctime().saturating_mul(1_000_000_000).saturating_add(m.ctime_nsec()),
    ]
}

/// gen3 foldcheckpoint.cursor with its sha256: the ledger as folded to \`offset\`.
#[derive(Clone, Debug, PartialEq)]
pub struct Point {
    pub path: String,
    pub identity: [i64; 5],
    pub offset: u64,
    pub sha256: String,
}

impl Point {
    /// Its keys in gen3's order (\`cursor\` builds path, identity, offset, then sha256).
    fn py(&self) -> PyJson {
        PyJson::obj([
            ("path", PyJson::str(&self.path)),
            ("identity", PyJson::Array(self.identity.iter().map(|n| PyJson::int(*n)).collect())),
            ("offset", PyJson::Int(self.offset.to_string())),
            ("sha256", PyJson::str(&self.sha256)),
        ])
    }

    /// gen3 \`_custody_read\`'s check of one point (follow.py:858-865), or why it is no cursor.
    fn read(doc: &Value, name: &str, ledger: &str) -> Result<Point, String> {
        let p = doc.get(name).ok_or_else(|| format!("'{name}'"))?;
        let unknown = || "unknown retained cursor".to_string();
        let ints = p.get("identity").and_then(Value::as_array).filter(|a| a.len() == 5).ok_or_else(unknown)?;
        let mut identity = [0i64; 5];
        for (slot, n) in identity.iter_mut().zip(ints) {
            *slot = n.as_i64().ok_or_else(unknown)?;
        }
        let sha256 = p.get("sha256").and_then(Value::as_str).filter(|s| hex64(s)).ok_or_else(unknown)?;
        if p.get("path").and_then(Value::as_str) != Some(ledger) {
            return Err(unknown());
        }
        let offset = p.get("offset").and_then(Value::as_u64).ok_or_else(unknown)?;
        Ok(Point { path: ledger.to_owned(), identity, offset, sha256: sha256.to_owned() })
    }
}

fn hex64(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The fence as read: committed (\`after\`) or pending (\`before\`, \`after\`, \`line\`), and the doc itself, which the token
/// hashes whole.
#[derive(Clone, Debug, PartialEq)]
pub struct Doc {
    pub pending: Option<(Point, String)>,
    pub after: Point,
    pub raw: Value,
}

impl Doc {
    /// gen3 \`_custody_token\`: sha256 of \`json.dumps(doc, sort_keys=True, ensure_ascii=False)\`.
    pub fn token(&self) -> String {
        sha256_hex(dumps_spaced_utf8(&sorted(&self.raw)).as_bytes())
    }
}

/// A JSON value as Python's \`sort_keys=True\` writes it: every object's keys in code-point order.
fn sorted(v: &Value) -> PyJson {
    match v {
        Value::Array(items) => PyJson::Array(items.iter().map(sorted).collect()),
        Value::Object(map) => {
            let mut pairs: Vec<(String, PyJson)> = map.iter().map(|(k, v)| (k.clone(), sorted(v))).collect();
            pairs.sort_by(|a, b| a.0.cmp(&b.0));
            PyJson::Object(pairs)
        }
        other => PyJson::from(other),
    }
}

/// gen3's pending intent (follow.py:1150): v, state, before, after, line.
pub fn pending(before: &Point, after: &Point, line: &str) -> PyJson {
    PyJson::obj([
        ("v", PyJson::int(1)),
        ("state", PyJson::str("pending")),
        ("before", before.py()),
        ("after", after.py()),
        ("line", PyJson::str(line)),
    ])
}

/// gen3's committed cursor (follow.py:1159): v, state, after.
pub fn committed(after: &Point) -> PyJson {
    PyJson::obj([("v", PyJson::int(1)), ("state", PyJson::str("committed")), ("after", after.py())])
}

/// The fence beside one ledger, read by file identity as gen3 keeps it (\`custody_seen\`, \`custody_key\`, \`custody\`).
pub struct Fence {
    path: PathBuf,
    ledger: String,
    seen: bool,
    key: Option<[i64; 5]>,
    doc: Option<Doc>,
}

impl Fence {
    /// The fence of the ledger at \`ledger\`: \`<ledger>.custody.json\`, its cursor naming the ledger by this path.
    pub fn of(ledger: &Path) -> Result<Fence, String> {
        let name = ledger.to_str().ok_or_else(|| format!("the task record's path is not UTF-8: {}", ledger.display()))?;
        Ok(Fence { path: PathBuf::from(format!("{name}.custody.json")), ledger: name.to_owned(), seen: false, key: None, doc: None })
    }

    /// The ledger path the cursor names.
    pub fn ledger(&self) -> &str {
        &self.ledger
    }

    /// gen3 \`_custody_read\` (follow.py:834-876): the fence, None when there is none and never was, or the refusal.
    pub fn read(&mut self) -> Result<Option<Doc>, String> {
        let key = match std::fs::symlink_metadata(&self.path) {
            Ok(m) => identity(&m),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if self.seen {
                    return Err("native custody cursor was lost; restore its retained bytes".into());
                }
                return Ok(None);
            }
            Err(e) => return Err(format!("native custody cursor: {e}")),
        };
        if self.key == Some(key) {
            return Ok(self.doc.clone());
        }
        let mut file = open_no_follow(&self.path, OpenOptions::new().read(true), true)
            .map_err(|e| format!("native custody cursor: {e}"))?;
        let doc = self.parse(&mut file)?;
        let now = file.metadata().map(|m| identity(&m)).ok();
        let named = std::fs::symlink_metadata(&self.path).map(|m| identity(&m)).ok();
        if now != Some(key) || named != Some(key) {
            return Err("native custody cursor changed during read".into());
        }
        (self.seen, self.key, self.doc) = (true, Some(key), Some(doc.clone()));
        Ok(Some(doc))
    }

    fn parse(&self, file: &mut File) -> Result<Doc, String> {
        let m = file.metadata().map_err(|e| format!("native custody cursor: {e}"))?;
        if !m.is_file() || m.nlink() != 1 || m.uid() != euid() || m.mode() & 0o077 != 0 || m.size() > 3 * MAX_EVENT_BYTES {
            return Err("native custody cursor is not a bounded private regular file".into());
        }
        let mut raw = Vec::new();
        file.take(3 * MAX_EVENT_BYTES + 1)
            .read_to_end(&mut raw)
            .map_err(|e| format!("native custody cursor: {e}"))?;
        if raw.len() as u64 > 3 * MAX_EVENT_BYTES {
            return Err("native custody cursor is not a bounded private regular file".into());
        }
        self.judge(&raw).map_err(|why| format!("native custody cursor UNKNOWN: {why}"))
    }

    /// The doc's checks (follow.py:852-868).
    fn judge(&self, raw: &[u8]) -> Result<Doc, String> {
        let doc: Value = serde_json::from_slice(raw).map_err(|e| e.to_string())?;
        let state = doc.get("state").and_then(Value::as_str);
        if doc.get("v").and_then(Value::as_i64) != Some(1)
            || !doc.get("v").is_some_and(|v| v.is_i64() || v.is_u64())
            || !matches!(state, Some("committed" | "pending"))
        {
            return Err("unknown cursor format".into());
        }
        let after = Point::read(&doc, "after", &self.ledger)?;
        let pending = if state == Some("pending") {
            let before = Point::read(&doc, "before", &self.ledger)?;
            let line = doc
                .get("line")
                .and_then(Value::as_str)
                .filter(|l| l.ends_with('\n') && l.len() as u64 <= MAX_EVENT_BYTES)
                .ok_or("unknown pending event")?;
            if before.offset.checked_add(line.len() as u64) != Some(after.offset) {
                return Err("pending cursor length mismatch".into());
            }
            Some((before, line.to_owned()))
        } else {
            None
        };
        Ok(Doc { pending, after, raw: doc })
    }

    /// gen3 \`_custody_save\` (follow.py:878-889): refused through a link; replaced atomically, private, the file and its
    /// directory synced; then read back.
    pub fn save(&mut self, doc: &PyJson) -> Result<Doc, String> {
        if std::fs::symlink_metadata(&self.path).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err("native custody cursor is linked".into());
        }
        let mut text = dumps_spaced_utf8(doc);
        text.push('\n');
        replace_atomic(&self.path, text.as_bytes(), ReplaceOptions { mode: 0o600 })
            .map_err(|e| format!("native custody cursor write: {e}"))?;
        self.key = None;
        self.read()?.ok_or_else(|| "native custody cursor was lost; restore its retained bytes".into())
    }
}

/// The point a fenced append of \`line\` ends at: \`before\` moved past it, its digest carried on from the fold's.
pub fn past(before: &Point, digest: &Sha256Running, line: &[u8]) -> Point {
    let mut digest = digest.clone();
    digest.update(line);
    Point { offset: before.offset.saturating_add(line.len() as u64), sha256: digest.hexdigest(), ..before.clone() }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// gen3's bytes and token for one pending intent, computed by gen3's own spelling:
    /// python3 -c 'json.dumps(p, ensure_ascii=False)' and hashlib.sha256(json.dumps(p, sort_keys=True,
    /// ensure_ascii=False).encode()).hexdigest() over this doc (a line with a non-ASCII letter, quotes and a backslash).
    #[test]
    fn the_file_and_its_token_are_gen3s_bytes() {
        let before = Point {
            path: "/s/_global/follow.jsonl".into(),
            identity: [2049, 131, 10, 1700000000000000000, 1700000000000000001],
            offset: 10,
            sha256: "ab".repeat(32),
        };
        let line = "{\"id\":\"task/1\",\"title\":\"caf\u{e9} \"q\"\",\"note\":\"a\\b\"}\n";
        let after = Point { offset: 10 + line.len() as u64, sha256: "cd".repeat(32), ..before.clone() };
        let text = dumps_spaced_utf8(&pending(&before, &after, line));
        assert_eq!(
            text,
            "{\"v\": 1, \"state\": \"pending\", \"before\": {\"path\": \"/s/_global/follow.jsonl\", \"identity\": [2049, 131, 10, 1700000000000000000, 1700000000000000001], \"offset\": 10, \"sha256\": \"abababababababababababababababababababababababababababababababab\"}, \"after\": {\"path\": \"/s/_global/follow.jsonl\", \"identity\": [2049, 131, 10, 1700000000000000000, 1700000000000000001], \"offset\": 59, \"sha256\": \"cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd\"}, \"line\": \"{\\\"id\\\":\\\"task/1\\\",\\\"title\\\":\\\"caf\u{e9} \\\"q\\\"\\\",\\\"note\\\":\\\"a\\\\b\\\"}\\n\"}"
        );
        let fence = Fence::of(Path::new("/s/_global/follow.jsonl")).unwrap();
        let doc = fence.judge(text.as_bytes()).unwrap();
        assert_eq!(doc.token(), "cf95abe3d11405368a51ab6e04c12727cdd89c58907c759eaaf6b36da9f6ac17");
        assert_eq!(doc.pending, Some((before, line.to_owned())));
        let mut done: Value = serde_json::from_str(&dumps_spaced_utf8(&committed(&after))).unwrap();
        done["reconciled"] = Value::String("ef".repeat(32));
        let doc = fence.judge(done.to_string().as_bytes()).unwrap();
        assert_eq!(doc.token(), "d3c802eb3b8dfdb2046228868de2a995d5ac4fe11eaade760ba947fb0ed4282e");
    }

    #[test]
    fn a_cursor_of_another_ledger_or_shape_is_unknown() {
        use serde_json::json;
        let fence = Fence::of(Path::new("/s/follow.jsonl")).unwrap();
        let point = |path: &str| json!({"path": path, "identity": [1, 2, 3, 4, 5], "offset": 3, "sha256": "0".repeat(64)});
        let ok = json!({"v": 1, "state": "committed", "after": point("/s/follow.jsonl")});
        assert!(fence.judge(ok.to_string().as_bytes()).is_ok());
        for bad in [
            json!({"v": 1, "state": "committed", "after": point("/t/follow.jsonl")}),
            json!({"v": 2, "state": "committed", "after": point("/s/follow.jsonl")}),
            json!({"v": 1.0, "state": "committed", "after": point("/s/follow.jsonl")}),
            json!({"v": 1, "state": "done", "after": point("/s/follow.jsonl")}),
            json!({"v": 1, "state": "pending", "before": point("/s/follow.jsonl"), "after": point("/s/follow.jsonl"), "line": "x\n"}),
        ] {
            assert!(fence.judge(bad.to_string().as_bytes()).is_err(), "{bad}");
        }
    }
}

#[cfg(test)]
mod hardening_w2_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn fence_judge_rejects_u64_max_pending_offset_without_overflow() {
        let fence = Fence::of(Path::new("/s/follow.jsonl")).unwrap();
        let sha = "0".repeat(64);
        let bad = json!({
            "v": 1,
            "state": "pending",
            "before": {"path": "/s/follow.jsonl", "identity": [1, 2, 3, 4, 5], "offset": u64::MAX, "sha256": sha},
            "after": {"path": "/s/follow.jsonl", "identity": [1, 2, 3, 4, 5], "offset": 1u64, "sha256": sha},
            "line": "x\n"
        });
        assert!(
            fence.judge(bad.to_string().as_bytes()).is_err(),
            "u64::MAX + line.len() must be rejected without overflow or wraparound"
        );
    }
}
