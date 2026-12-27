//! All four settings-ledger readers (`settings stale`, `settings history`, `swings::read_rows`,
//! and `products_write::read_readback_rows`) previously streamed the entire ~3.2 MiB + ~1.8 MiB
//! ledgers from byte 0 on every call. This cache keeps one compact, heap-bounded parsed snapshot
//! per ledger path, validated on `(dev, ino, stamp, read_to, 64B head/tail probes)` with symlink-
//! safe `open_no_follow` reads and `O(appended bytes)` tail scanning on growth.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{Seek as _, SeekFrom};
#[cfg(unix)]
use std::os::unix::fs::FileExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use fleetd_infra::crypto::sha256;
use fleetd_infra::filecache::{meta_stamp, FileStamp};
use fleetd_infra::fs::open_no_follow;
use fleetd_infra::text::repr;
use fleetd_infra::time::UtcTimestamp;

use super::timed;
use super::val::{self, Value};

const CHANGES_CACHE_CAP: usize = 8;
const CHANGES_CACHE_MAX_BYTES: usize = 16 << 20;
const CHANGES_CACHE_MAX_FILE_BYTES: usize = 12 << 20;
const PROBE_BYTES: usize = 64;
const INLINE_REPR_MAX: usize = 512;
const MAX_SPAN_READ_BYTES: u64 = 4 << 20;

#[derive(Clone, Default)]
struct FileCursor {
    stamp: FileStamp,
    read_to: u64,
    head_probe: Vec<u8>,
    tail_probe: Vec<u8>,
}

pub(super) fn format_until(v: Option<&Value>) -> String {
    match v {
        Some(Value::Str(s)) if !s.is_empty() => format!(" until {s}"),
        Some(v @ (Value::Float(_) | Value::Int(_))) => val::as_f64(v)
            .and_then(timed::format_iso)
            .map(|s| format!(" until {s}"))
            .unwrap_or_default(),
        _ => String::new(),
    }
}

pub(super) fn readback_credited(phase: &str, obj: &Value) -> bool {
    let overlap_empty = match obj.get("overlap") {
        None | Some(Value::Null) => true,
        Some(Value::Array(items)) => items.is_empty(),
        _ => false,
    };
    let in_force_ok = matches!(
        obj.get("in_force"),
        None | Some(Value::Null) | Some(Value::Bool(true))
    );
    phase == "after" && overlap_empty && in_force_ok
}

#[derive(Clone)]
pub(super) struct LatestWrite {
    pub at: f64,
    pub ts: String,
    pub who: String,
    pub why: String,
}

/// Canonical `val::py_eq`-equivalent 32-byte fingerprint for swing detection without keeping raw JSON lines.
pub(super) fn py_eq_fingerprint(v: &Value) -> [u8; 32] {
    let mut buf = Vec::with_capacity(64);
    encode_py_eq(v, &mut buf);
    sha256(&[&buf])
}

fn encode_py_eq(v: &Value, buf: &mut Vec<u8>) {
    match v {
        Value::Null => buf.push(0),
        Value::Bool(b) => {
            buf.push(1);
            buf.push(u8::from(*b));
        }
        Value::Int(s) => {
            // Integers exact in IEEE-754 f64 (|i| <= 2^53) share tag 2 with Value::Float so Int("5") == Float(5.0).
            if let Ok(i) = s.parse::<i64>() {
                if (-9_007_199_254_740_992..=9_007_199_254_740_992).contains(&i) && i.to_string() == *s {
                    let f = if i == 0 { 0.0f64 } else { i as f64 };
                    buf.push(2);
                    buf.extend_from_slice(&f.to_bits().to_le_bytes());
                    return;
                }
            }
            buf.push(3);
            buf.extend_from_slice(&(s.len() as u64).to_le_bytes());
            buf.extend_from_slice(s.as_bytes());
        }
        Value::Float(f) => {
            if f.is_finite() {
                let norm = if *f == 0.0 { 0.0f64 } else { *f };
                buf.push(2);
                buf.extend_from_slice(&norm.to_bits().to_le_bytes());
            } else {
                buf.push(4);
                buf.extend_from_slice(&f.to_bits().to_le_bytes());
            }
        }
        Value::Str(s) => {
            buf.push(5);
            buf.extend_from_slice(&(s.len() as u64).to_le_bytes());
            buf.extend_from_slice(s.as_bytes());
        }
        Value::Array(items) => {
            buf.push(6);
            buf.extend_from_slice(&(items.len() as u64).to_le_bytes());
            for item in items {
                encode_py_eq(item, buf);
            }
        }
        Value::Object(pairs) => {
            buf.push(7);
            let mut sorted: Vec<(&str, &Value)> = pairs.iter().map(|(k, val)| (k.as_str(), val)).collect();
            sorted.sort_by(|a, b| a.0.cmp(b.0));
            buf.extend_from_slice(&(sorted.len() as u64).to_le_bytes());
            for (k, val) in sorted {
                buf.extend_from_slice(&(k.len() as u64).to_le_bytes());
                buf.extend_from_slice(k.as_bytes());
                encode_py_eq(val, buf);
            }
        }
    }
}

#[derive(Clone)]
pub(super) struct HistoryItem {
    pub key: String,
    pub ts: String,
    pub product: Option<String>,
    pub op: String,
    pub readback: bool,
    pub who: String,
    pub why: String,
    pub until: String,
    pub has_change: bool,
    pub short_change: String,
    pub change_from: Option<String>,
    pub change_to: Option<String>,
    /// The project a row names when it is one project's own change; none for the fleet and fab rows.
    pub project: Option<String>,
    /// Exact byte span in the source ledger for lazy `--json` and large-value swing hydration.
    pub line_at: u64,
    pub line_len: u32,
}

impl HistoryItem {
    pub(super) fn format_line(&self, default_prod: &str) -> String {
        let prod = self.product.as_deref().unwrap_or(default_prod);
        let project = self.project.as_deref().map(|p| format!(" project={p}")).unwrap_or_default();
        if !self.has_change {
            format!("{}  {prod}  {} {}{}{} by {}: {}", self.ts, self.op, self.key, project, self.until, self.who, self.why)
        } else {
            format!("{}  {prod}  {} {}: {}{}{} by {}: {}", self.ts, self.op, self.key, self.short_change, project, self.until, self.who, self.why)
        }
    }

    /// Structured JSON object for `fleet settings history ... --json`, preserving whole change values.
    pub(super) fn to_json(&self, default_prod: &str, inline_change: Option<&(Value, Value)>, file: Option<&File>) -> Value {
        let prod = self.product.as_deref().unwrap_or(default_prod);
        let until = self.until.strip_prefix(" until ").filter(|s| !s.is_empty());
        let mut fields = vec![
            ("ts", Value::Str(self.ts.clone())),
            ("product", Value::Str(prod.to_string())),
            ("op", Value::Str(self.op.clone())),
            ("key", Value::Str(self.key.clone())),
            ("who", Value::Str(self.who.clone())),
            ("why", Value::Str(self.why.clone())),
        ];
        let hydrated = match inline_change {
            Some(pair) => Some(pair.clone()),
            None if self.has_change => file.and_then(|f| read_change_pair_from_file(f, self.line_at, self.line_len)),
            None => None,
        };
        if let Some((from, to)) = hydrated {
            fields.push(("change", Value::Array(vec![from, to])));
        }
        if let Some(u) = until {
            fields.push(("until", Value::Str(u.to_string())));
        }
        if let Some(p) = self.project.as_deref().filter(|p| !p.is_empty()) {
            fields.push(("project", Value::Str(p.to_string())));
        }
        val::map(fields)
    }

    fn approx_bytes(&self) -> usize {
        192 + self.key.len()
            + self.ts.len()
            + self.product.as_ref().map_or(0, String::len)
            + self.op.len()
            + self.who.len()
            + self.why.len()
            + self.until.len()
            + self.short_change.len()
            + self.change_from.as_ref().map_or(0, String::len)
            + self.change_to.as_ref().map_or(0, String::len)
    }
}

/// Read one exact byte span from an already-opened regular ledger file.
pub(super) fn read_line_span(file: &File, at: u64, len: u32) -> Option<Vec<u8>> {
    if len == 0 || u64::from(len) > MAX_SPAN_READ_BYTES {
        return None;
    }
    let mut buf = vec![0u8; len as usize];
    #[cfg(unix)]
    file.read_exact_at(&mut buf, at).ok()?;
    #[cfg(not(unix))]
    {
        use std::io::Read as _;
        let mut f = file;
        f.seek(SeekFrom::Start(at)).ok()?;
        f.read_exact(&mut buf).ok()?;
    }
    Some(buf)
}

/// Parse `[old, new]` from a single cached line span on demand (used by `--json` history and large swings).
pub(super) fn read_change_pair_from_file(file: &File, at: u64, len: u32) -> Option<(Value, Value)> {
    let raw = read_line_span(file, at, len)?;
    let trimmed = std::str::from_utf8(&raw).ok()?.trim();
    let obj = val::loads_strict(trimmed).ok()?;
    match obj.get("change").and_then(val::as_list) {
        Some([old_v, new_v]) => Some((old_v.clone(), new_v.clone())),
        _ => None,
    }
}

/// Hydrate `(repr_py(old), repr_py(new))` from a single line span on disk for oversized swing values.
pub(super) fn read_repr_pair_at(path: &Path, at: u64, len: u32) -> Option<(String, String)> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    // fail-open-allow: swings display note is advisory; an unreadable ledger omits the repr pair without blocking writes
    let file = open_no_follow(path, &mut opts, true).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let (old_v, new_v) = read_change_pair_from_file(&file, at, len)?;
    Some((val::repr_py(&old_v), val::repr_py(&new_v)))
}

pub(super) fn short_change_of(from: &Value, to: &Value) -> String {
    match (from, to) {
        (Value::Array(xs), Value::Array(ys)) => {
            let (old_rows, new_rows) = (keyed_rows(xs), keyed_rows(ys));
            // Not a keyed list when no row on either side reads as one: a plain word list keeps its words.
            if old_rows.is_empty() && new_rows.is_empty() {
                return words_change(xs, ys);
            }
            let mut out = Vec::new();
            let mut names: Vec<String> = old_rows.iter().map(|(n, _)| n.clone()).collect();
            for (n, _) in &new_rows {
                if !names.contains(n) {
                    names.push(n.clone());
                }
            }
            let mut named = 0;
            for n in &names {
                let old = old_rows.iter().find(|(m, _)| m == n).map(|(_, v)| v);
                let new = new_rows.iter().find(|(m, _)| m == n).map(|(_, v)| v);
                match (old, new) {
                    (Some(ov), Some(nv)) => match object_change(ov, nv) {
                        // A project whose object stands the same says nothing: only what changed is named.
                        None => {}
                        Some(d) => {
                            out.push(format!("{n}: {d}"));
                            named += 1;
                        }
                    },
                    (Some(ov), None) => {
                        out.push(format!("-{n}: {}", field_names(ov)));
                        named += 1;
                    }
                    (None, Some(nv)) => {
                        out.push(format!("+{n}: {}", field_names(nv)));
                        named += 1;
                    }
                    (None, None) => {}
                }
            }
            // Rows that are not `<name>=<json object>` keep today's +/-: the words in and out among them.
            let plain = |rows: &[(String, Value)], all: &[Value]| -> Vec<String> {
                let named: std::collections::HashSet<&str> = rows.iter().map(|(n, _)| n.as_str()).collect();
                all.iter()
                    .filter_map(Value::as_str)
                    .filter(|w| w.split_once('=').is_none_or(|(n, _)| !named.contains(n.trim())))
                    .map(str::to_string)
                    .collect()
            };
            let old_plain = plain(&old_rows, xs);
            let new_plain = plain(&new_rows, ys);
            let had: std::collections::HashSet<&str> = old_plain.iter().map(String::as_str).collect();
            let has: std::collections::HashSet<&str> = new_plain.iter().map(String::as_str).collect();
            let in_words: Vec<&str> = new_plain.iter().map(String::as_str).filter(|w| !had.contains(w)).collect();
            let out_words: Vec<&str> = old_plain.iter().map(String::as_str).filter(|w| !has.contains(w)).collect();
            if !in_words.is_empty() {
                out.push(format!("+{}", list_of(in_words.iter().copied())));
            }
            if !out_words.is_empty() {
                out.push(format!("-{}", list_of(out_words.iter().copied())));
            }
            if out.is_empty() {
                format!("{named} projects, none changed")
            } else {
                out.join(" ")
            }
        }
        (Value::Object(_), Value::Object(_)) => object_change(from, to).unwrap_or_else(|| "same fields".to_string()),
        _ => format!("{} -> {}", val::repr_py(from), val::repr_py(to)),
    }
}

fn words_change(xs: &[Value], ys: &[Value]) -> String {
    let mut out = Vec::new();
    let had: std::collections::HashSet<&str> = xs.iter().filter_map(Value::as_str).collect();
    let has: std::collections::HashSet<&str> = ys.iter().filter_map(Value::as_str).collect();
    let in_words: Vec<&str> = ys.iter().filter_map(Value::as_str).filter(|w| !had.contains(w)).collect();
    let out_words: Vec<&str> = xs.iter().filter_map(Value::as_str).filter(|w| !has.contains(w)).collect();
    if !in_words.is_empty() {
        out.push(format!("+{}", list_of(in_words.iter().copied())));
    }
    if !out_words.is_empty() {
        out.push(format!("-{}", list_of(out_words.iter().copied())));
    }
    if out.is_empty() {
        format!("{} words, none changed", xs.len())
    } else {
        out.join(" ")
    }
}

fn keyed_rows(list: &[Value]) -> Vec<(String, Value)> {
    list.iter()
        .filter_map(Value::as_str)
        .filter_map(|w| w.split_once('='))
        .filter_map(|(name, rest)| {
            let name = name.trim();
            if name.is_empty() {
                return None;
            }
            let obj = val::loads_strict(rest.trim()).ok()?;
            if !matches!(obj, Value::Object(_)) {
                return None;
            }
            Some((name.to_string(), obj))
        })
        .collect()
}

fn object_change(old: &Value, new: &Value) -> Option<String> {
    let (x, y) = (val::as_map(old)?, val::as_map(new)?);
    let mut out = Vec::new();
    let mut added = Vec::new();
    let mut dropped = Vec::new();
    let mut changed = Vec::new();
    for (k, xv) in x.iter() {
        match y.iter().find(|(yk, _)| yk == k) {
            Some((_, yv)) if !val::py_eq(xv, yv) => changed.push(format!("{}: {} -> {}", repr(k), val::dumps_compact(xv), val::dumps_compact(yv))),
            Some((_, _)) => {}
            None => dropped.push(repr(k).to_string()),
        }
    }
    for (k, yv) in y.iter() {
        if !x.iter().any(|(kx, _)| kx == k) {
            added.push(format!("{}: {}", repr(k), val::dumps_compact(yv)));
        }
    }
    if !added.is_empty() {
        out.push(format!("+{}", added.join(", ")));
    }
    if !dropped.is_empty() {
        out.push(format!("-{}", dropped.join(", ")));
    }
    if !changed.is_empty() {
        out.push(changed.join(", "));
    }
    if out.is_empty() {
        None
    } else {
        Some(out.join(" "))
    }
}

fn field_names(obj: &Value) -> String {
    val::as_map(obj)
        .map(|pairs| pairs.iter().map(|(k, _)| repr(k).to_string()).collect::<Vec<_>>().join(", "))
        .unwrap_or_default()
}

/// `['a', 'b']`: Python's repr of a list of strings.
fn list_of<'a, I: Iterator<Item = &'a str>>(xs: I) -> String {
    format!("[{}]", xs.map(repr).collect::<Vec<_>>().join(", "))
}

/// Extract words newly added between two list values (`new \ was`), matching `words::word_writers`.
pub(super) fn words_added(was: &Value, new: &Value) -> Vec<String> {
    let Some(new_list) = val::as_list(new) else {
        return Vec::new();
    };
    let had: std::collections::HashSet<&str> = val::as_list(was)
        .unwrap_or_default()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    new_list
        .iter()
        .filter_map(Value::as_str)
        .filter(|w| !had.contains(*w))
        .map(str::to_owned)
        .collect()
}

#[derive(Clone)]
pub(super) struct CachedSwingRow {
    pub history_idx: usize,
    pub op: String,
    pub project: Option<String>,
    pub who: Option<String>,
    pub was_fp: [u8; 32],
    pub new_fp: [u8; 32],
    pub words_added: Vec<String>,
    pub paused_end: bool,
    pub changes_of_eligible: bool,
}

#[derive(Clone)]
pub(super) struct CachedReadback {
    pub ts: String,
    pub phase: String,
    pub was: Value,
    pub new: Value,
    pub credited: bool,
}

#[derive(Clone, Default)]
pub(super) struct CachedChanges {
    cursor: FileCursor,
    approx_bytes: usize,
    pub latest_writes: HashMap<String, LatestWrite>,
    pub history: Vec<HistoryItem>,
    pub change_rows_by_key: HashMap<String, Vec<CachedSwingRow>>,
    pub readbacks_by_key: HashMap<String, Vec<CachedReadback>>,
}

impl CachedChanges {
    fn fold_trimmed_line(&mut self, trimmed: &str, line_at: u64, line_len: u32) {
        if trimmed.is_empty() {
            return;
        }
        let Ok(obj) = val::loads_strict(trimmed) else {
            return;
        };
        let str_of = |a: &str, b: &str| {
            obj.get(a)
                .and_then(Value::as_str)
                .or_else(|| obj.get(b).and_then(Value::as_str))
        };
        let rkey = obj.get("key").and_then(Value::as_str).unwrap_or("");
        let ts = obj.get("ts").and_then(Value::as_str).unwrap_or("");
        let phase_raw = obj.get("phase").and_then(Value::as_str);
        let op_raw = str_of("op", "action");
        let readback = op_raw == Some("readback");
        let refused = if phase_raw == Some("refused") { " REFUSED" } else { "" };
        let phase_suffix = phase_raw
            .filter(|p| readback && !p.is_empty())
            .map(|p| format!(" {p}"))
            .unwrap_or_default();
        let op = format!("{}{phase_suffix}{refused}", op_raw.unwrap_or("set"));
        let who = str_of("who", "by").unwrap_or("unknown");
        let why = str_of("why", "because").unwrap_or("");
        let until = format_until(obj.get("until"));
        let change_pair = obj.get("change").and_then(val::as_list);
        let (has_change, short_change, change_from, change_to) = match change_pair {
            Some([old_v, new_v]) => {
                let short = short_change_of(old_v, new_v);
                let cf = val::repr_py(old_v);
                let ct = val::repr_py(new_v);
                if cf.len() + ct.len() <= INLINE_REPR_MAX {
                    (true, short, Some(cf), Some(ct))
                } else {
                    (true, short, None, None)
                }
            }
            _ => (false, String::new(), None, None),
        };

        let history_idx = self.history.len();
        let item = HistoryItem {
            key: rkey.to_string(),
            ts: ts.to_string(),
            product: obj.get("product").and_then(Value::as_str).map(str::to_string),
            op,
            readback,
            who: who.to_string(),
            why: why.to_string(),
            until,
            has_change,
            short_change,
            change_from,
            change_to,
            project: obj.get("project").and_then(Value::as_str).filter(|p| !p.is_empty()).map(str::to_string),
            line_at,
            line_len,
        };
        self.approx_bytes = self.approx_bytes.saturating_add(item.approx_bytes());
        self.history.push(item);

        if !rkey.is_empty() && phase_raw != Some("refused") && obj.get("op").and_then(Value::as_str) != Some("readback")
            && obj.get("op").and_then(Value::as_str) != Some("lapse")
        {
            if let Some(at) = UtcTimestamp::parse_rfc3339(ts)
                .or_else(|| UtcTimestamp::parse_iso_utc(ts))
                .map(UtcTimestamp::as_unix_f64)
            {
                let wrote = LatestWrite {
                    at,
                    ts: ts.to_string(),
                    who: str_of("who", "by").unwrap_or("").to_string(),
                    why: str_of("why", "because").unwrap_or("").to_string(),
                };
                if !self.latest_writes.contains_key(rkey) {
                    self.approx_bytes = self
                        .approx_bytes
                        .saturating_add(96 + rkey.len() + wrote.ts.len() + wrote.who.len() + wrote.why.len());
                }
                self.latest_writes.insert(rkey.to_string(), wrote);
            }
        }

        // `swings::read_rows` & `swings::changes_of`: compact per-key index referencing `history[history_idx]`.
        if !rkey.is_empty() {
            if let Some([was, new]) = change_pair {
                let raw_op = op_raw.unwrap_or("");
                let raw_who = str_of("who", "by").map(str::to_string);
                let project = obj.get("project").and_then(Value::as_str).map(str::to_string);
                let added = words_added(was, new);
                let added_bytes: usize = added.iter().map(|w| 24 + w.len()).sum();
                let changes_of_eligible = matches!(phase_raw, None | Some("") | Some("intent"))
                    && obj.get("op").and_then(Value::as_str) != Some("readback")
                    && obj.get("action").and_then(Value::as_str) != Some("readback");
                self.approx_bytes = self.approx_bytes.saturating_add(
                    136 + raw_op.len()
                        + raw_who.as_ref().map_or(0, String::len)
                        + project.as_ref().map_or(0, String::len)
                        + added_bytes,
                );
                self.change_rows_by_key
                    .entry(rkey.to_string())
                    .or_default()
                    .push(CachedSwingRow {
                        history_idx,
                        op: raw_op.to_string(),
                        project,
                        who: raw_who,
                        was_fp: py_eq_fingerprint(was),
                        new_fp: py_eq_fingerprint(new),
                        words_added: added,
                        paused_end: super::swings::paused_end(raw_op, obj.get("ended_until").is_some()),
                        changes_of_eligible,
                    });
            }
        }

        // `products_write::read_readback_rows`: readback rows carrying `phase` and `[was, new]`.
        if readback && !rkey.is_empty() {
            if let (Some(phase), Some([was, new])) = (phase_raw, change_pair) {
                let credited = readback_credited(phase, &obj);
                self.approx_bytes = self.approx_bytes.saturating_add(128 + ts.len() + phase.len());
                self.readbacks_by_key
                    .entry(rkey.to_string())
                    .or_default()
                    .push(CachedReadback {
                        ts: ts.to_string(),
                        phase: phase.to_string(),
                        was: was.clone(),
                        new: new.clone(),
                        credited,
                    });
            }
        }
    }
}

pub(super) enum LedgerErr {
    NotRegular,
    Io(std::io::Error),
}

pub(super) enum LedgerRead {
    Absent,
    Cached(Arc<CachedChanges>),
    TooLarge,
}

#[derive(Default)]
struct CacheState {
    tick: u64,
    total_bytes: usize,
    entries: HashMap<PathBuf, (u64, Arc<CachedChanges>)>,
}

fn cache() -> &'static Mutex<CacheState> {
    static CACHE: OnceLock<Mutex<CacheState>> = OnceLock::new();
    CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| {
            let r = fleetd_infra::heap::Reading::new(
                "store.settings.changes_cache",
                "settings/changes_cache.rs:CACHE",
                "CHANGES_CACHE_CAP",
            )
            .bound(CHANGES_CACHE_CAP)
            .bound_bytes(CHANGES_CACHE_MAX_BYTES as u64);
            let Some(m) = CACHE.get() else {
                return Some(vec![r.entries(0).bytes(0)]);
            };
            match fleetd_infra::heap::peek(m) {
                Ok(g) => Some(vec![r.entries(g.entries.len()).bytes(g.total_bytes as u64).estimate()]),
                Err(why) => Some(vec![r.skipped(why)]),
            }
        });
        Mutex::new(CacheState::default())
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CursorMatch {
    Unchanged,
    Append,
    Reset,
}

fn read_probes(file: &File, read_to: u64) -> std::io::Result<(Vec<u8>, Vec<u8>)> {
    let take = (read_to as usize).min(PROBE_BYTES);
    if take == 0 {
        return Ok((Vec::new(), Vec::new()));
    }
    let mut head = vec![0u8; take];
    #[cfg(unix)]
    file.read_exact_at(&mut head, 0)?;
    if read_to <= PROBE_BYTES as u64 {
        return Ok((head.clone(), head));
    }
    let mut tail = vec![0u8; take];
    #[cfg(unix)]
    file.read_exact_at(&mut tail, read_to - take as u64)?;
    Ok((head, tail))
}

fn match_cursor(file: &File, cur: &FileCursor, post_stamp: FileStamp) -> CursorMatch {
    if cur.read_to == 0 || cur.stamp.dev != post_stamp.dev || cur.stamp.ino != post_stamp.ino {
        return CursorMatch::Reset;
    }
    if post_stamp.len < cur.read_to {
        return CursorMatch::Reset;
    }
    if post_stamp.len == cur.read_to && post_stamp != cur.stamp {
        return CursorMatch::Reset;
    }
    let ok = read_probes(file, cur.read_to)
        .ok()
        .is_some_and(|(h, t)| h == cur.head_probe && t == cur.tail_probe);
    if !ok {
        return CursorMatch::Reset;
    }
    if post_stamp.len == cur.read_to {
        CursorMatch::Unchanged
    } else {
        CursorMatch::Append
    }
}

fn store_entry(path: PathBuf, entry: Arc<CachedChanges>) {
    let bytes = entry.approx_bytes;
    let mut g = cache().lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, old)) = g.entries.remove(&path) {
        g.total_bytes = g.total_bytes.saturating_sub(old.approx_bytes);
    }
    while g.entries.len() >= CHANGES_CACHE_CAP || g.total_bytes.saturating_add(bytes) > CHANGES_CACHE_MAX_BYTES {
        let Some(oldest) = g
            .entries
            .iter()
            .min_by_key(|(_, (t, _))| *t)
            .map(|(k, _)| k.clone())
        else {
            break;
        };
        if let Some((_, old)) = g.entries.remove(&oldest) {
            g.total_bytes = g.total_bytes.saturating_sub(old.approx_bytes);
        }
    }
    g.tick = g.tick.wrapping_add(1);
    let tick = g.tick;
    g.total_bytes = g.total_bytes.saturating_add(bytes);
    g.entries.insert(path, (tick, entry));
}

fn evict_entry(path: &Path) {
    let mut g = cache().lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, old)) = g.entries.remove(path) {
        g.total_bytes = g.total_bytes.saturating_sub(old.approx_bytes);
    }
}

/// Load `path`'s incrementally cached `settings-changes.jsonl` state.
///
/// Always fails closed on symlinks and non-regular files (`open_no_follow` + `is_file()`).
/// Returns `LedgerRead::TooLarge` if valid parsed rows exceed `CHANGES_CACHE_MAX_FILE_BYTES`,
/// letting callers stream directly without breaching heap bounds.
pub(super) fn load(path: &Path) -> Result<LedgerRead, LedgerErr> {
    let (pre_stamp, pre_settled) = match std::fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_file() => {
            let (s, settled) = meta_stamp(&m);
            (Some(s), settled)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            evict_entry(path);
            return Ok(LedgerRead::Absent);
        }
        _ => (None, false),
    };

    let existing = {
        let mut g = cache().lock().unwrap_or_else(|e| e.into_inner());
        g.tick = g.tick.wrapping_add(1);
        let tick = g.tick;
        g.entries.get_mut(path).map(|(t, e)| {
            *t = tick;
            Arc::clone(e)
        })
    };

    if let (Some(stamp), true, Some(cached)) = (pre_stamp, pre_settled, existing.as_ref()) {
        if cached.cursor.stamp == stamp {
            return Ok(LedgerRead::Cached(Arc::clone(cached)));
        }
    }

    let mut opts = OpenOptions::new();
    opts.read(true);
    let mut file = match open_no_follow(path, &mut opts, true) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            evict_entry(path);
            return Ok(LedgerRead::Absent);
        }
        Err(e) => {
            evict_entry(path);
            return Err(LedgerErr::Io(e));
        }
    };
    let meta = file.metadata().map_err(LedgerErr::Io)?;
    if !meta.is_file() {
        evict_entry(path);
        return Err(LedgerErr::NotRegular);
    }
    let (post_stamp, _) = meta_stamp(&meta);

    let (mut entry, start_off) = match existing.as_ref() {
        Some(cached) => match match_cursor(&file, &cached.cursor, post_stamp) {
            CursorMatch::Unchanged => return Ok(LedgerRead::Cached(Arc::clone(cached))),
            CursorMatch::Append => {
                let off = cached.cursor.read_to;
                ((**cached).clone(), off)
            }
            CursorMatch::Reset => (CachedChanges::default(), 0),
        },
        None => (CachedChanges::default(), 0),
    };

    file.seek(SeekFrom::Start(start_off)).map_err(LedgerErr::Io)?;
    let mut too_large = false;
    let mut tail_unterminated: Option<(u64, u32, String)> = None;
    let mut lines = fleetd_infra::lines::Lines::new(&file, start_off);
    loop {
        match lines.next_line() {
            Ok(Some(line)) => {
                let end_off = line.at.saturating_add(line.len);
                let span_len = u32::try_from(line.bytes().len()).unwrap_or(0);
                let text = String::from_utf8_lossy(line.bytes());
                let trimmed = text.trim();
                if line.terminated {
                    entry.cursor.read_to = end_off;
                    entry.fold_trimmed_line(trimmed, line.at, span_len);
                    if entry.approx_bytes > CHANGES_CACHE_MAX_FILE_BYTES {
                        too_large = true;
                        break;
                    }
                } else if !trimmed.is_empty() {
                    tail_unterminated = Some((line.at, span_len, trimmed.to_string()));
                }
            }
            Ok(None) => break,
            Err(e) => {
                evict_entry(path);
                return Err(LedgerErr::Io(e));
            }
        }
    }
    if too_large {
        evict_entry(path);
        return Ok(LedgerRead::TooLarge);
    }

    let (head_probe, tail_probe) = read_probes(&file, entry.cursor.read_to).map_err(LedgerErr::Io)?;
    entry.cursor.stamp = post_stamp;
    entry.cursor.head_probe = head_probe;
    entry.cursor.tail_probe = tail_probe;

    let cached = Arc::new(entry);
    store_entry(path.to_path_buf(), Arc::clone(&cached));

    if let Some((at, len, last)) = tail_unterminated {
        let mut with_tail = (*cached).clone();
        with_tail.fold_trimmed_line(&last, at, len);
        return Ok(LedgerRead::Cached(Arc::new(with_tail)));
    }
    Ok(LedgerRead::Cached(cached))
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::io::Write as _;
    use crate::settings::catalog::Catalog;
    use crate::settings::products::Product;
    use crate::settings::swings;

    fn append_row(f: &mut std::fs::File, ts: &str, key: &str, old_v: i64, new_v: i64, why: &str) {
        let row = serde_json::json!({
            "ts": ts,
            "product": "fleet",
            "op": "set",
            "key": key,
            "change": [old_v, new_v],
            "who": "tester",
            "why": why,
        });
        writeln!(f, "{row}").unwrap();
    }

    #[test]
    fn changes_ledger_warm_and_incremental_reads_stay_bounded() {
        let dir = std::env::temp_dir().join(format!("g5-changes-cache-rchar-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("settings.json"),
            serde_json::json!({"console.chat_rooms_shown": 17}).to_string(),
        )
        .unwrap();

        let ledger = dir.join("settings-changes.jsonl");
        let pad = format!("pad-{}", "w".repeat(900));
        {
            let mut f = std::fs::File::create(&ledger).unwrap();
            for i in 0..3200i64 {
                let ts = format!("2026-12-01T10:{:02}:{:02}Z", (i / 60) % 60, i % 60);
                append_row(&mut f, &ts, &format!("other.key.{i}"), i, i + 1, &pad);
            }
            append_row(&mut f, "2026-12-01T12:00:00Z", "console.chat_rooms_shown", 10, 17, "trial temporary override");
            append_row(&mut f, "2026-12-01T12:01:00Z", "console.chat_rooms_shown", 17, 10, "back to 10");
            append_row(&mut f, "2026-12-01T12:02:00Z", "console.chat_rooms_shown", 10, 17, "trial temporary override again");
        }
        let file_len = std::fs::metadata(&ledger).unwrap().len();
        assert!(file_len > 3_000_000, "fixture must exceed 3 MiB (got {file_len})");

        let product = Product::fleet(&dir, None, Catalog::shipped_fleet());
        let now = 1_798_000_000.0;

        let cold_stale = product.stale_lines(None, now);
        let cold_hist = product.history_lines(Some("console.chat_rooms_shown"), None);
        let cold_swings = swings::returns(&product, "console.chat_rooms_shown");
        assert!(cold_stale.iter().any(|l| l.contains("console.chat_rooms_shown")), "{cold_stale:?}");
        assert_eq!(cold_hist.len(), 4, "{cold_hist:?}");
        assert_eq!(cold_swings.len(), 2, "{cold_swings:?}");

        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for _ in 0..4 {
            assert_eq!(product.stale_lines(None, now), cold_stale);
            assert_eq!(product.history_lines(Some("console.chat_rooms_shown"), None), cold_hist);
            assert_eq!(swings::returns(&product, "console.chat_rooms_shown").len(), 2);
        }
        let warm_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert!(
            warm_rchar < 128 * 1024,
            "12 warm settings ledger calls over {file_len}-byte file read {warm_rchar} B (must be < 128 KiB)"
        );

        {
            let mut f = std::fs::OpenOptions::new().append(true).open(&ledger).unwrap();
            append_row(&mut f, "2026-12-01T12:03:00Z", "console.chat_rooms_shown", 17, 10, "permanent setting");
        }
        let r1 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let after_hist = product.history_lines(Some("console.chat_rooms_shown"), None);
        let after_swings = swings::returns(&product, "console.chat_rooms_shown");
        let after_stale = product.stale_lines(None, now);
        let inc_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r1);
        assert_eq!(after_hist.len(), 5, "{after_hist:?}");
        assert_eq!(after_swings.len(), 3, "{after_swings:?}");
        assert!(!after_stale.iter().any(|l| l.contains("console.chat_rooms_shown")), "{after_stale:?}");
        assert!(inc_rchar < 64 * 1024, "incremental append read {inc_rchar} B (must be < 64 KiB)");

        std::fs::write(&ledger, "").unwrap();
        let after_trunc = product.history_lines(Some("console.chat_rooms_shown"), None);
        assert_eq!(after_trunc.len(), 1, "truncated ledger must show 0 rows: {after_trunc:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// danger: stuck: live 6 MB settings-changes.jsonl overflows 12 MiB changes_cache via duplicate raw JSON rows in change_rows_by_key, making every settings write and read stream the ledger twice
    #[test]
    fn large_six_mib_changes_ledger_stays_cached_and_preserves_py_eq_swings() {
        let dir = std::env::temp_dir().join(format!("g5-changes-cache-6mb-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("settings.json"), serde_json::json!({"console.chat_rooms_shown": 17}).to_string()).unwrap();

        let ledger = dir.join("settings-changes.jsonl");
        let big_a = format!("a-{}", "x".repeat(900));
        let big_b = format!("b-{}", "y".repeat(900));
        {
            let mut f = std::fs::File::create(&ledger).unwrap();
            for i in 0..3100i64 {
                let ts = format!("2026-12-01T10:{:02}:{:02}Z", (i / 60) % 60, i % 60);
                let row = serde_json::json!({
                    "ts": ts, "product": "fleet", "op": "set", "key": format!("other.key.{i}"),
                    "change": [&big_a, &big_b], "who": "tester", "why": "bulk change payload",
                });
                writeln!(f, "{row}").unwrap();
            }
            for (ts, old_v, new_v) in [
                ("2026-12-01T12:00:00Z", serde_json::json!(5), serde_json::json!(6)),
                ("2026-12-01T12:01:00Z", serde_json::json!(6), serde_json::json!(5.0)),
                ("2026-12-01T12:02:00Z", serde_json::json!({"a": 1, "b": 2}), serde_json::json!({"b": 2, "a": 1})),
                ("2026-12-01T12:03:00Z", serde_json::json!(true), serde_json::json!(1)),
                ("2026-12-01T12:04:00Z", serde_json::json!(1), serde_json::json!(true)),
            ] {
                let row = serde_json::json!({
                    "ts": ts, "product": "fleet", "op": "set", "key": "console.chat_rooms_shown",
                    "change": [old_v, new_v], "who": "tester", "why": "py_eq check",
                });
                writeln!(f, "{row}").unwrap();
            }
        }
        let file_len = std::fs::metadata(&ledger).unwrap().len();
        assert!(file_len > 6_000_000, "fixture must exceed 6 MiB (got {file_len})");

        let product = Product::fleet(&dir, None, Catalog::shipped_fleet());
        let cold_swings = swings::returns(&product, "console.chat_rooms_shown");
        // 5 -> 6 (no), 6 -> 5.0 (return #1: Int 5 == Float 5.0), {a:1,b:2} -> {b:2,a:1} (non-change py_eq),
        // true -> 1 (no: Bool != Int), 1 -> true (return #2: Bool true held).
        assert_eq!(cold_swings.len(), 2, "expected 2 py_eq returns: {cold_swings:?}");

        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for _ in 0..3 {
            assert_eq!(swings::returns(&product, "console.chat_rooms_shown").len(), 2);
            assert_eq!(product.history_lines(Some("console.chat_rooms_shown"), None).len(), 6);
        }
        let warm_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert!(
            warm_rchar < 128 * 1024,
            "6 warm calls over {file_len}-byte ledger read {warm_rchar} B (expected < 128 KiB)"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// danger: stuck: live 10+ MB settings-changes.jsonl overflows 12 MiB changes_cache and swings::changes_of streams the entire ledger from byte 0 on every settings write
    #[test]
    fn large_ten_mib_keyed_projects_ledger_stays_cached_with_lazy_json_and_swings() {
        let dir = std::env::temp_dir().join(format!("g5-changes-cache-10mb-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("settings.json"), serde_json::json!({"console.chat_rooms_shown": 17}).to_string()).unwrap();

        let ledger = dir.join("settings-changes.jsonl");
        let pad = "p".repeat(1600);
        let base_items: Vec<String> = (0..40)
            .map(|j| format!("proj-{j}={}", serde_json::json!({"pad": &pad, "n": j})))
            .collect();
        {
            let mut f = std::fs::File::create(&ledger).unwrap();
            for i in 0..105i64 {
                let mut old_l = base_items.clone();
                let mut new_l = base_items.clone();
                old_l[0] = format!("proj-0={}", serde_json::json!({"pad": &pad, "n": i}));
                new_l[0] = format!("proj-0={}", serde_json::json!({"pad": &pad, "n": i + 1}));
                let ts = format!("2026-12-25T10:{:02}:{:02}Z", i / 60, i % 60);
                let row = serde_json::json!({
                    "ts": ts, "product": "fleet", "op": "set", "key": "land.next.projects",
                    "change": [old_l, new_l], "who": "tester", "why": "project update",
                });
                writeln!(f, "{row}").unwrap();
            }
            for (ts, old_v, new_v) in [
                ("2026-12-25T12:00:00Z", 5, 6),
                ("2026-12-25T12:01:00Z", 6, 5),
            ] {
                let row = serde_json::json!({
                    "ts": ts, "product": "fleet", "op": "set", "key": "console.chat_rooms_shown",
                    "change": [old_v, new_v], "who": "tester", "why": "toggle",
                });
                writeln!(f, "{row}").unwrap();
            }
        }
        let file_len = std::fs::metadata(&ledger).unwrap().len();
        assert!(file_len > 13_500_000, "fixture must exceed 13.5 MB (got {file_len})");

        let product = Product::fleet(&dir, None, Catalog::shipped_fleet());
        assert_eq!(swings::returns(&product, "console.chat_rooms_shown").len(), 1);
        assert_eq!(swings::changes_of(&ledger, "fleet", "console.chat_rooms_shown", None).len(), 2);
        let hist_text = product.history_lines(Some("land.next.projects"), Some(1));
        assert!(hist_text.iter().any(|l| l.contains("proj-0:")), "{hist_text:?}");
        let hist_json = product.history_lines_json(Some("console.chat_rooms_shown"), Some(1));
        assert!(hist_json.join("\n").contains("\"change\":[6,5]"), "{hist_json:?}");

        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for _ in 0..4 {
            assert_eq!(swings::returns(&product, "console.chat_rooms_shown").len(), 1);
            assert_eq!(swings::changes_of(&ledger, "fleet", "console.chat_rooms_shown", None).len(), 2);
            assert_eq!(product.history_lines(Some("land.next.projects"), Some(2)).len(), 3);
        }
        let warm_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            warm_rchar < 128 * 1024,
            "12 warm calls over {file_len}-byte keyed ledger read {warm_rchar} B (expected < 128 KiB)"
        );
    }
}
