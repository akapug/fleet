
use fleetd_infra::crypto::{sha256_hex, Sha256Running};
use fleetd_infra::fs::{open_no_follow, replace_atomic, ReplaceOptions};
use fleetd_infra::peer::effective_uid as euid;
use fleetd_infra::pyjson::{dumps_spaced_utf8, PyJson};
use serde_json::Value;
use std::fs::{File, Metadata, OpenOptions};
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

pub const MAX_EVENT_BYTES: u64 = 64 * 1024;

pub fn identity(m: &Metadata) -> [i64; 5] {
    [
        m.dev() as i64,
        m.ino() as i64,
        m.size() as i64,
        m.mtime().saturating_mul(1_000_000_000).saturating_add(m.mtime_nsec()),
        m.ctime().saturating_mul(1_000_000_000).saturating_add(m.ctime_nsec()),
    ]
}

#[derive(Clone, Debug, PartialEq)]
pub struct Point {
    pub path: String,
    pub identity: [i64; 5],
    pub offset: u64,
    pub sha256: String,
}

impl Point {
    fn py(&self) -> PyJson {
        PyJson::obj([
            ("path", PyJson::str(&self.path)),
            ("identity", PyJson::Array(self.identity.iter().map(|n| PyJson::int(*n)).collect())),
            ("offset", PyJson::Int(self.offset.to_string())),
            ("sha256", PyJson::str(&self.sha256)),
        ])
    }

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
    fleetd_infra::crypto::is_lower_hex(s, 64)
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
    pub fn token(&self) -> String {
        sha256_hex(dumps_spaced_utf8(&sorted(&self.raw)).as_bytes())
    }

    /// The file of this cursor over other bytes of the same length: what it names and where it ends stay.
    pub fn over(&self, sha256: &str, head: &str) -> String {
        let mut next = self.raw.clone();
        next["after"]["sha256"] = sha256.into();
        if next.get("chain_head").is_some() { next["chain_head"] = head.into(); }
        format!("{}\n", dumps_spaced_utf8(&PyJson::from(&next)))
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

pub fn pending(before: &Point, after: &Point, line: &str) -> PyJson {
    PyJson::obj([
        ("v", PyJson::int(1)),
        ("state", PyJson::str("pending")),
        ("before", before.py()),
        ("after", after.py()),
        ("line", PyJson::str(line)),
    ])
}

pub fn committed(after: &Point) -> PyJson {
    PyJson::obj([("v", PyJson::int(1)), ("state", PyJson::str("committed")), ("after", after.py())])
}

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

    /// The fence beside a ledger that was carried here with it: its cursor still names the path it was written at.
    pub fn carried(ledger: &Path) -> Result<Fence, String> {
        let mut fence = Self::of(ledger)?;
        if let Some((file, _)) = fleetd_infra::fs::open_regular(&fence.path).map_err(|e| format!("native custody cursor: {e}"))? {
            let mut raw = Vec::new();
            file.take(3 * MAX_EVENT_BYTES).read_to_end(&mut raw).map_err(|e| format!("native custody cursor: {e}"))?;
            let doc: Value = serde_json::from_slice(&raw).map_err(|e| format!("native custody cursor UNKNOWN: {e}"))?;
            fence.ledger = doc["after"]["path"].as_str().ok_or("native custody cursor UNKNOWN: it names no ledger")?.to_owned();
        }
        Ok(fence)
    }

    /// The ledger path the cursor names.
    pub fn ledger(&self) -> &str {
        &self.ledger
    }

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

    /// Only a cold open can observe a remount. Hold the ordinary writer lock through both atomic
    /// replacements. A crash between them leaves the old fence; another cold open repeats the proof.
    pub fn remount(path: &Path, wait: std::time::Duration, poll: std::time::Duration) -> Result<(), String> {
        use fleetd_infra::fs::chain;
        let mut fence = Self::of(path)?;
        let Some(doc) = fence.read()? else { return Ok(()) };
        let prior = &doc.after;
        let old = prior.identity[0] as u64;
        let Some(volume) = doc.raw.get("volume").and_then(Value::as_u64).filter(|v| *v != 0) else { return Ok(()) };
        let Some(head) = doc.raw.get("chain_head").and_then(Value::as_str).filter(|s| hex64(s)) else { return Ok(()) };
        if doc.pending.is_some() || !std::fs::symlink_metadata(path).is_ok_and(|m| m.dev() != old) { return Ok(()); }
        let lock = chain::lock(path, std::time::Instant::now() + wait, poll)
            .map_err(|e| format!("task ledger busy at remount: {e}"))?;
        // After a reboot several open it at once: whoever held the lock has moved the fence, and the ordinary open judges it.
        if fence.read()?.as_ref() != Some(&doc) { return Ok(()); }
        let file = open_no_follow(path, OpenOptions::new().read(true), true).map_err(|e| e.to_string())?;
        let now = identity(&file.metadata().map_err(|e| e.to_string())?);
        if now[1..] != prior.identity[1..] || now[2] as u64 != prior.offset {
            return Err("native task source lost retained events: the ledger was replaced (not a device-only change)".into());
        }
        let proof = chain::Remount { device: old, inode: now[1] as u64, volume, cursor: Some((prior.offset, &prior.sha256, head)) };
        chain::renumber(path, &file, &lock, proof, || fence.unchanged(&doc, path, now))?;
        let mut next = doc.raw.clone();
        next["after"]["identity"][0] = Value::from(now[0]);
        fence.publish(&doc, path, now, &next)?;
        eprintln!("fleetd: task ledger {}: verified the same volume, device {old} -> {}", path.display(), now[0]);
        Ok(())
    }

    fn unchanged(&mut self, doc: &Doc, path: &Path, now: [i64; 5]) -> std::io::Result<()> {
        if identity(&std::fs::symlink_metadata(path)?) != now || self.read().map_err(std::io::Error::other)?.as_ref() != Some(doc) {
            return Err(std::io::Error::other("task ledger or fence changed during volume verification"));
        }
        Ok(())
    }

    /// Preserve unknown fields of an existing committed fence, including on upgrade.
    pub fn publish(&mut self, doc: &Doc, path: &Path, now: [i64; 5], next: &Value) -> Result<(), String> {
        let text = format!("{}\n", dumps_spaced_utf8(&PyJson::from(next)));
        fleetd_infra::fs::replace_atomic_checked(&self.path.clone(), text.as_bytes(), ReplaceOptions { mode: 0o600 }, || self.unchanged(doc, path, now))
            .map_err(|e| format!("task volume witness: {e}"))?;
        self.key = None;
        if let Some(named) = next["after"]["path"].as_str() { self.ledger = named.to_owned(); }
        if self.read()?.as_ref().map(|d| &d.raw) != Some(next) { return Err("task volume fence changed after publication".into()); }
        Ok(())
    }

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

    #[test]
    fn the_file_and_its_token_match_canonical_utf8_bytes() {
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
