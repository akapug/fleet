//! The Stop reads ledger (gen3 `fleetd/hooks/stopreads.py`, its native half in `rust/crates/fleetd-hooks/src/settle.rs`
//! `native_line`/`ledger_append` and `stopguard.rs` `ReadsRec`): what one live Stop read, kept so a replay judges the
//! Stop on those facts and not on the state a later pack holds.
//!
//! A Stop answered while `stop_guard.reads_ledger` is on carries a [`ReadsRec`] on its call ([`crate::Call`]): the
//! fact readers `stop_clean` asks tap into it as they answer (`crate::facts::lane_stop`), the chain taps the rule's
//! outcome (`phase`, `taught.<kind>`, `reply`), and the record rides the answer's settlement. Once the answer has
//! left, one line goes to `<global>/.state/stop-reads/stop-reads.jsonl` ([`record`]); an answer never delivered writes
//! nothing, and one delivered twice writes once (its settlement runs once). Every value is cut down to ids, senders,
//! stamps, state words and booleans, never a row's text. Recording never changes an answer, and every failure here loses
//! one line, never the turn.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write as _;
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::sync::{Arc, Mutex};

use fleetd_infra::pyjson::{self, PyJson};
use serde_json::{Map, Value};

use super::{py_str, truthy, Settlement};

/// `stopreads.ON`: the switch that records a live Stop.
pub const ON: &str = "stop_guard.reads_ledger";
/// `stopreads.CAP_MB`: MiB the ledger grows to before it turns over to its one older generation.
pub const CAP_MB: &str = "stop_guard.reads_ledger_mb";
/// `stopreads.DIR` / `FILE` / `VERSION`.
pub const DIR: &str = "stop-reads";
pub const FILE: &str = "stop-reads.jsonl";
const VERSION: i64 = 1;
/// `stopreads.MAX_ROWS`: owed rows kept per record; more marks it cut.
pub const MAX_ROWS: usize = 64;
/// `stopreads.MAX_WORD`: characters one recorded word may take before the record is cut.
pub const MAX_WORD: usize = 128;
const MIB: u64 = 1 << 20;

/// The live record of one Stop (`stopreads._Call(pin=False)`): each fact as `stopreads.tap`'s encoder keeps it, and
/// whether the record was cut. Shared by the call's fact readers, which may answer on another thread.
#[derive(Debug, Default)]
pub struct ReadsRec {
    held: Mutex<Held>,
}

#[derive(Debug, Default)]
struct Held {
    facts: BTreeMap<String, Value>,
    cut: bool,
    /// The checks whose answer held (`inbox`, `beacon`): `hooktext.held`'s taught taps follow a refusal of them.
    holding: BTreeSet<String>,
}

/// `word(value)`: `str(value)` when at most [`MAX_WORD`] characters; None past it.
fn word(v: &str) -> Option<Value> {
    (v.chars().count() <= MAX_WORD).then(|| Value::String(v.to_string()))
}

impl ReadsRec {
    /// `stopreads.begin`: a record for a Stop when the ledger is on.
    pub fn begin(settings: &BTreeMap<String, Value>) -> Option<Arc<Self>> {
        settings.get(ON).is_some_and(truthy).then(|| Arc::new(Self::default()))
    }

    fn with<T>(&self, f: impl FnOnce(&mut Held) -> T) -> T {
        f(&mut self.held.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// `_keep`: a fact the ledger may not hold is null, and the record is cut.
    fn keep(&self, name: &str, value: Option<Value>) {
        self.with(|h| {
            if value.is_none() {
                h.cut = true;
            }
            h.facts.insert(name.to_string(), value.unwrap_or(Value::Null));
        });
    }

    /// `tap(name, read, enc=word)`.
    pub fn word(&self, name: &str, v: Option<&str>) {
        match v {
            None => self.raw(name, Value::Null),
            Some(s) => self.keep(name, word(s)),
        }
    }

    /// `tap`/`check` of a boolean.
    pub fn flag(&self, name: &str, v: bool) {
        self.raw(name, Value::Bool(v));
    }

    /// `tap(name, read)` with no encoder.
    pub fn raw(&self, name: &str, v: Value) {
        self.with(|h| h.facts.insert(name.to_string(), v));
    }

    /// `enc_rows`: `[(room, row)]` -> `[[room, id, sender, ts]]`, the first [`MAX_ROWS`]; more cuts the record.
    pub fn rows(&self, name: &str, rows: &[(String, Map<String, Value>)]) {
        if rows.len() > MAX_ROWS {
            self.with(|h| h.cut = true);
        }
        let cell = |v: Option<&Value>| match v {
            None | Some(Value::Null) => Some(Value::Null),
            Some(v) => word(&py_str(v)),
        };
        let enc: Option<Vec<Value>> = rows
            .iter()
            .take(MAX_ROWS)
            .map(|(room, row)| {
                let sender = row.get("sender").filter(|v| truthy(v)).or(row.get("from"));
                Some(Value::Array(vec![word(room)?, cell(row.get("id"))?, cell(sender)?, cell(row.get("ts"))?]))
            })
            .collect();
        self.keep(name, enc.map(Value::Array));
    }

    /// `enc_ids`: a latch's list of id words, or null when it holds no list; past 4 x [`MAX_ROWS`] the record is cut.
    pub fn ids(&self, name: &str, value: Option<&[Value]>) {
        let Some(list) = value else {
            return self.raw(name, Value::Null);
        };
        if list.len() > 4 * MAX_ROWS {
            self.with(|h| h.cut = true);
        }
        let enc: Option<Vec<Value>> = list.iter().take(4 * MAX_ROWS).map(|v| word(&py_str(v))).collect();
        self.keep(name, enc.map(Value::Array));
    }

    /// A check whose answer held this Stop.
    pub fn holding(&self, kind: &str) {
        self.with(|h| h.holding.insert(kind.to_string()));
    }

    pub fn held(&self, kind: &str) -> bool {
        self.with(|h| h.holding.contains(kind))
    }

    fn snapshot(&self) -> (BTreeMap<String, Value>, bool) {
        self.with(|h| (h.facts.clone(), h.cut))
    }

    /// The record's durable half for the after-work journal (gen3 2faa84a0f7dc): the kept facts and
    /// the cut flag [`line`] reads. The live taps (`holding`) are call-time state a replay never
    /// needs — the ledger line is already fixed.
    pub(crate) fn wire(&self) -> (BTreeMap<String, Value>, bool) {
        self.snapshot()
    }

    /// Rebuild a record from [`wire`](Self::wire)'s pair: a journaled settlement replayed after a
    /// restart writes the same ledger line the dead process would have.
    pub(crate) fn from_wire(facts: BTreeMap<String, Value>, cut: bool) -> Self {
        Self {
            held: Mutex::new(Held { facts, cut, holding: BTreeSet::new() }),
        }
    }
}

/// `stopreads._tag`: the line's leading `[tag]` and an upper-case word after it (`\[[^\]\n]{1,40}\](?: [A-Z][A-Z-]+\b)?`).
fn tag(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.first() != Some(&'[') {
        return String::new();
    }
    let Some(close) = chars.iter().skip(1).take(41).position(|c| *c == ']' || *c == '\n').map(|i| i + 1) else {
        return String::new();
    };
    if chars[close] != ']' || close < 2 {
        return String::new();
    }
    let head: String = chars[..=close].iter().collect();
    let rest = &chars[close + 1..];
    if rest.len() < 3 || rest[0] != ' ' || !rest[1].is_ascii_uppercase() {
        return head;
    }
    let run = rest[2..].iter().take_while(|c| c.is_ascii_uppercase() || **c == '-').count();
    let is_word = |c: Option<&char>| c.is_some_and(|c| c.is_alphanumeric() || *c == '_');
    for n in (1..=run).rev() {
        let end = 2 + n;
        if is_word(rest.get(end - 1)) != is_word(rest.get(end)) {
            return head + &rest[..end].iter().collect::<String>();
        }
    }
    head
}

/// `stopreads.end`'s line for a Stop whose answer left: the bytes (newline included), or None where gen3's `except`
/// drops it (a session word over its bound).
pub fn line(payload: &Map<String, Value>, said: &str, aside: &str, code: i64, at: f64, rec: &ReadsRec) -> Option<String> {
    let session = match payload.get("session_id") {
        None | Some(Value::Null) => PyJson::Null,
        Some(v) => PyJson::Str(word(&py_str(v))?.as_str()?.to_string()),
    };
    let triple = PyJson::Array(vec![PyJson::str(said), PyJson::str(aside), PyJson::int(code)]);
    let digest = fleetd_infra::crypto::sha256_hex(pyjson::dumps_spaced(&triple).as_bytes());
    let (facts, cut) = rec.snapshot();
    let facts = PyJson::Object(facts.iter().map(|(k, v)| (k.clone(), PyJson::from(v))).collect());
    let doc = PyJson::obj([
        ("answer", PyJson::obj([
            ("digest", PyJson::str(&digest[..16])),
            ("exit", PyJson::int(code)),
            ("tag", PyJson::str(&tag(if aside.is_empty() { said } else { aside }))),
        ])),
        ("cut", PyJson::Bool(cut)),
        ("facts", facts),
        ("native", PyJson::Bool(true)),
        ("session", session),
        ("stop_hook_active", PyJson::Bool(payload.get("stop_hook_active").is_some_and(truthy))),
        ("ts", PyJson::Float(at)),
        ("v", PyJson::int(VERSION)),
    ]);
    Some(format!("{}\n", pyjson::dumps(&doc)))
}

/// `stopreads._append`: one line onto the ledger; past [`CAP_MB`] the ledger turns over to its one older generation.
/// A cap that does not read loses the line, as gen3's `except` does.
fn append(global_dir: &std::path::Path, settings: &BTreeMap<String, Value>, data: &str) -> Option<()> {
    let cap = (settings.get(CAP_MB).and_then(Value::as_i64)?.max(0) as u64).saturating_mul(MIB);
    let dir = global_dir.join(".state").join(DIR);
    std::fs::create_dir_all(&dir).ok()?;
    let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    let path = dir.join(FILE);
    let size = std::fs::symlink_metadata(&path).map(|m| m.len()).unwrap_or(0);
    if size > 0 && size.saturating_add(data.len() as u64) > cap {
        let _ = std::fs::rename(&path, dir.join(format!("{FILE}.1")));
    }
    let mut f = super::append_to(&path, std::fs::OpenOptions::new().mode(0o600))?;
    f.write_all(data.as_bytes()).ok()
}

/// The ledger line of a delivered Stop that carried a record (fail-open: a line that cannot be made or written is lost).
pub fn record(env: &super::record::Env<'_>, s: &Settlement) {
    let Some(rec) = s.reads.as_deref() else { return };
    if let Some(data) = line(&s.payload, &s.action, &s.stderr, s.exit, s.at, rec) {
        let _ = append(env.global_dir, env.settings, &data);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_tag_is_the_bracket_and_an_upper_case_word_after_it() {
        assert_eq!(tag("[fleet stop-guard] Stop held: x"), "[fleet stop-guard]");
        assert_eq!(tag("[fleet stop-guard] INBOX: x"), "[fleet stop-guard] INBOX");
        assert_eq!(tag("[x] A-B- y"), "[x] A-B");
        assert_eq!(tag("no tag"), "");
        assert_eq!(tag(""), "");
    }

    #[test]
    fn a_word_past_its_bound_cuts_the_record_and_nulls_the_fact() {
        let rec = ReadsRec::default();
        rec.word("seat", Some(&"x".repeat(MAX_WORD + 1)));
        let (facts, cut) = rec.snapshot();
        assert!(cut);
        assert_eq!(facts["seat"], Value::Null);
    }
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    #[test]
    fn append_does_not_overflow_on_huge_cap_mb() {
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("g5-stopreads-w3-cap-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let mut settings = BTreeMap::new();
        settings.insert(CAP_MB.into(), Value::from(i64::MAX));
        let line = format!("{}\n", serde_json::json!({"v": 1}));
        let res = append(&dir, &settings, &line);
        let written = std::fs::read_to_string(dir.join(".state").join(DIR).join(FILE)).ok();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(res.is_some(), "huge CAP_MB must saturate without overflow panic");
        assert_eq!(written.as_deref(), Some(line.as_str()));
    }
}
