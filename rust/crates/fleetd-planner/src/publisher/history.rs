//! A `Window` is one append-only history the producer paces from (the Codex budget history, the money history's Devin and
//! Kimi rows, the pane host's history, the native usage history). Duty 5's clock hands the body the whole lines appended
//! to it since its last run (`Input::Ledger`, `Ctx::deltas`), and the window keeps the rows newer than `retain_s` before
//! the newest row it read, each cut to the fields the producer reads, and each account's newest row whatever its age. A
//! replaced or cut file starts the window over.

use fleetd_infra::tail::Delta;
use serde::de::{Deserialize, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde_json::Value;
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fmt;
use std::io::{BufRead, Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

pub const SEEK_SLACK_S: f64 = 900.0;
const SEEK_GRAIN: u64 = 65536;
const SEEK_PROBE: usize = 64;
const CKPT_MAGIC: [u8; 4] = *b"FPRQ";
const CKPT_VERSION: u32 = 1;
const CKPT_MAX_BYTES: u64 = 16 << 20;
const CKPT_MAX_TAIL: usize = 1 << 20;
const CKPT_MAX_PROVIDERS: usize = 4096;
const CKPT_MAX_NAME: usize = 1024;
const CKPT_MAX_TIMESTAMPS: usize = 2_000_000;
const CKPT_SAVE_STEP_BYTES: u64 = 512 * 1024;
const SLEW_SLACK_S: f64 = 60.0;

/// A row's instant and account, or None for a row this window does not hold.
pub type Pick = fn(&Value) -> Option<(f64, String)>;
/// A held row cut to the fields the producer reads.
pub type Cut = fn(&Value) -> Value;

pub struct Window {
    pick: Pick,
    cut: Cut,
    prefilter: Option<fn(&[u8]) -> bool>,
    retain_s: f64,
    /// (sequence, instant, row), in file order; a row leaves the front when it is older than `retain_s` before `newest`.
    rows: VecDeque<(u64, f64, Value)>,
    newest: Option<f64>,
    /// Each account's newest row read, by sequence.
    last: BTreeMap<String, (u64, Value)>,
    seq: u64,
}

impl Window {
    pub fn new(pick: Pick, cut: Cut, retain_s: f64) -> Window {
        Window { pick, cut, prefilter: None, retain_s, rows: VecDeque::new(), newest: None, last: BTreeMap::new(), seq: 0 }
    }

    /// Cheap raw-byte prefilter applied before JSON decoding a line: must return true whenever `pick` could return Some.
    pub fn with_prefilter(mut self, prefilter: fn(&[u8]) -> bool) -> Window {
        self.prefilter = Some(prefilter);
        self
    }

    /// Fold the whole lines the clock handed this run; a reset starts the window over.
    pub fn feed(&mut self, delta: &Delta) {
        if delta.reset {
            let prefilter = self.prefilter;
            *self = Window::new(self.pick, self.cut, self.retain_s);
            self.prefilter = prefilter;
        }
        for line in delta.bytes.split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
            if self.prefilter.is_some_and(|f| !f(line)) {
                continue;
            }
            if let Ok(row) = fleetd_infra::json::decode::<Value>(line) {
                self.apply(&row);
            }
        }
    }

    /// Fold one decoded row (a caller that reads more than the window from each row hands it here).
    pub fn apply(&mut self, row: &Value) {
        let Some((at, account)) = (self.pick)(row) else { return };
        if !at.is_finite() {
            return;
        }
        let row = (self.cut)(row);
        self.seq += 1;
        if !account.is_empty() {
            self.last.insert(account, (self.seq, row.clone()));
        }
        self.rows.push_back((self.seq, at, row));
        let newest = self.newest.map_or(at, |n| n.max(at));
        self.newest = Some(newest);
        while self.rows.front().is_some_and(|r| r.1 < newest - self.retain_s) {
            self.rows.pop_front();
        }
    }

    pub fn rows(&self) -> Vec<Value> {
        let head = self.rows.front().map_or(u64::MAX, |r| r.0);
        let mut stale: Vec<&(u64, Value)> = self.last.values().filter(|(seq, _)| *seq < head).collect();
        stale.sort_by_key(|(seq, _)| *seq);
        stale.into_iter().map(|(_, r)| r.clone()).chain(self.rows.iter().map(|r| r.2.clone())).collect()
    }

    /// The retained rows alone, with their instants.
    pub fn kept(&self) -> impl Iterator<Item = (f64, &Value)> {
        self.rows.iter().map(|r| (r.1, &r.2))
    }
}

pub struct Native {
    window: Window,
    homes: BTreeMap<String, (f64, Option<String>)>,
}

impl Native {
    pub fn new(pick: Pick, cut: Cut, retain_s: f64) -> Native {
        Native { window: Window::new(pick, cut, retain_s), homes: BTreeMap::new() }
    }

    pub fn with_prefilter(mut self, prefilter: fn(&[u8]) -> bool) -> Native {
        self.window = self.window.with_prefilter(prefilter);
        self
    }

    /// Fold the whole lines the clock handed this run; a reset starts both over.
    pub fn feed(&mut self, delta: &Delta) {
        if delta.reset {
            let prefilter = self.window.prefilter;
            *self = Native::new(self.window.pick, self.window.cut, self.window.retain_s);
            self.window.prefilter = prefilter;
        }
        // Memoize `canonicalize` per feed batch: a 4 MiB startup chunk carries thousands of rows naming the same ~6 homes.
        let mut canon: HashMap<String, String> = HashMap::new();
        for line in delta.bytes.split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
            if self.window.prefilter.is_some_and(|f| !f(line)) {
                continue;
            }
            let Ok(row) = fleetd_infra::json::decode::<Value>(line) else { continue };
            let Some((at, _)) = (self.window.pick)(&row) else { continue };
            self.window.apply(&row);
            let Some(path) = row["read_home"].as_str().filter(|p| !p.is_empty()) else { continue };
            let real = if let Some(hit) = canon.get(path) {
                hit.clone()
            } else {
                let resolved = std::fs::canonicalize(path)
                    .map_or_else(|_| path.to_owned(), |p| p.to_string_lossy().into_owned());
                canon.insert(path.to_owned(), resolved.clone());
                resolved
            };
            let answer = row["answers_as"].as_str().filter(|a| a.contains('@')).map(|a| a.trim().to_lowercase());
            match self.homes.get(&real) {
                Some((held, _)) if at < *held => {}
                Some((held, said)) if at == *held => {
                    if *said != answer {
                        self.homes.insert(real, (at, None));
                    }
                }
                _ => {
                    self.homes.insert(real, (at, answer));
                }
            }
        }
    }

    pub fn rows(&self) -> Vec<Value> {
        self.window.rows()
    }

    pub fn homes(&self) -> BTreeMap<String, Option<String>> {
        self.homes.iter().map(|(k, (_, a))| (k.clone(), a.clone())).collect()
    }
}

/// Exact zero-DOM deserializers for `proxy-usage.jsonl` rows: skip the 30+ unused fields (`token_breakdown`, `tokens`,
/// etc.) via `IgnoredAny` without allocating a `serde_json::Value` DOM.
#[derive(Default)]
struct NumField(Option<f64>);

impl<'de> Deserialize<'de> for NumField {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = NumField;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result { f.write_str("any json value") }
            fn visit_i64<E>(self, v: i64) -> Result<NumField, E> { Ok(NumField(Some(v as f64))) }
            fn visit_u64<E>(self, v: u64) -> Result<NumField, E> { Ok(NumField(Some(v as f64))) }
            fn visit_f64<E>(self, v: f64) -> Result<NumField, E> { Ok(NumField(Some(v))) }
            fn visit_bool<E>(self, _: bool) -> Result<NumField, E> { Ok(NumField(None)) }
            fn visit_str<E>(self, _: &str) -> Result<NumField, E> { Ok(NumField(None)) }
            fn visit_unit<E>(self) -> Result<NumField, E> { Ok(NumField(None)) }
            fn visit_none<E>(self) -> Result<NumField, E> { Ok(NumField(None)) }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<NumField, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(NumField(None))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<NumField, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(NumField(None))
            }
        }
        d.deserialize_any(V)
    }
}

/// Matches `ev["v"] == 1` in `serde_json::Value` (integer 1 only, never float 1.0 or bool true).
#[derive(Default)]
struct VIsOne(bool);

impl<'de> Deserialize<'de> for VIsOne {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = VIsOne;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result { f.write_str("any json value") }
            fn visit_i64<E>(self, v: i64) -> Result<VIsOne, E> { Ok(VIsOne(v == 1)) }
            fn visit_u64<E>(self, v: u64) -> Result<VIsOne, E> { Ok(VIsOne(v == 1)) }
            fn visit_f64<E>(self, _: f64) -> Result<VIsOne, E> { Ok(VIsOne(false)) }
            fn visit_bool<E>(self, _: bool) -> Result<VIsOne, E> { Ok(VIsOne(false)) }
            fn visit_str<E>(self, _: &str) -> Result<VIsOne, E> { Ok(VIsOne(false)) }
            fn visit_unit<E>(self) -> Result<VIsOne, E> { Ok(VIsOne(false)) }
            fn visit_none<E>(self) -> Result<VIsOne, E> { Ok(VIsOne(false)) }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<VIsOne, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(VIsOne(false))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<VIsOne, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(VIsOne(false))
            }
        }
        d.deserialize_any(V)
    }
}

/// Exact zero-alloc match for `fleetd_infra::json::truthy(&Value)`.
#[derive(Default)]
struct TruthyField(bool);

impl<'de> Deserialize<'de> for TruthyField {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = TruthyField;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result { f.write_str("any json value") }
            fn visit_bool<E>(self, v: bool) -> Result<TruthyField, E> { Ok(TruthyField(v)) }
            fn visit_i64<E>(self, v: i64) -> Result<TruthyField, E> { Ok(TruthyField(v != 0)) }
            fn visit_u64<E>(self, v: u64) -> Result<TruthyField, E> { Ok(TruthyField(v != 0)) }
            fn visit_f64<E>(self, v: f64) -> Result<TruthyField, E> { Ok(TruthyField(v != 0.0)) }
            fn visit_str<E>(self, v: &str) -> Result<TruthyField, E> { Ok(TruthyField(!v.is_empty())) }
            fn visit_unit<E>(self) -> Result<TruthyField, E> { Ok(TruthyField(false)) }
            fn visit_none<E>(self) -> Result<TruthyField, E> { Ok(TruthyField(false)) }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<TruthyField, A::Error> {
                let mut any = false;
                while seq.next_element::<IgnoredAny>()?.is_some() {
                    any = true;
                }
                Ok(TruthyField(any))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<TruthyField, A::Error> {
                let mut any = false;
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {
                    any = true;
                }
                Ok(TruthyField(any))
            }
        }
        d.deserialize_any(V)
    }
}

#[derive(Default)]
struct StrField<'a>(Option<Cow<'a, str>>);

impl<'de: 'a, 'a> Deserialize<'de> for StrField<'a> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = StrField<'de>;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result { f.write_str("any json value") }
            fn visit_borrowed_str<E>(self, v: &'de str) -> Result<StrField<'de>, E> { Ok(StrField(Some(Cow::Borrowed(v)))) }
            fn visit_str<E>(self, v: &str) -> Result<StrField<'de>, E> { Ok(StrField(Some(Cow::Owned(v.to_owned())))) }
            fn visit_string<E>(self, v: String) -> Result<StrField<'de>, E> { Ok(StrField(Some(Cow::Owned(v)))) }
            fn visit_bool<E>(self, _: bool) -> Result<StrField<'de>, E> { Ok(StrField(None)) }
            fn visit_i64<E>(self, _: i64) -> Result<StrField<'de>, E> { Ok(StrField(None)) }
            fn visit_u64<E>(self, _: u64) -> Result<StrField<'de>, E> { Ok(StrField(None)) }
            fn visit_f64<E>(self, _: f64) -> Result<StrField<'de>, E> { Ok(StrField(None)) }
            fn visit_unit<E>(self) -> Result<StrField<'de>, E> { Ok(StrField(None)) }
            fn visit_none<E>(self) -> Result<StrField<'de>, E> { Ok(StrField(None)) }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<StrField<'de>, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(StrField(None))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<StrField<'de>, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(StrField(None))
            }
        }
        d.deserialize_any(V)
    }
}

#[derive(serde::Deserialize)]
struct RequestRow<'a> {
    #[serde(default)]
    v: VIsOne,
    #[serde(default, borrow)]
    kind: StrField<'a>,
    #[serde(default, borrow)]
    provider: StrField<'a>,
    #[serde(default)]
    at: NumField,
    #[serde(default)]
    ts: NumField,
    #[serde(default)]
    failed: TruthyField,
}

#[derive(serde::Deserialize)]
struct TsRow {
    #[serde(default)]
    ts: NumField,
}

/// Fast byte prefilter for `kind == "request"` lines: rejects `kind == "read"` rows that carry `"unattributed_requests":0`
/// (~92% of live `proxy-usage.jsonl`), while allowing any `\u` unicode escape through to the JSON parser.
fn maybe_request_line(raw: &[u8]) -> bool {
    let len = raw.len();
    let mut i = 0;
    while i < len {
        match raw[i] {
            b'q' if i >= 3 && i + 6 <= len && &raw[i - 3..i + 6] == b"\"request\"" => return true,
            b'\\' if i + 1 < len && raw[i + 1] == b'u' => return true,
            _ => {}
        }
        i += 1;
    }
    false
}

fn ts_of(raw: &[u8]) -> Option<f64> {
    let row: TsRow = serde_json::from_slice(raw).ok()?;
    row.ts.0
}

type RequestKey = (Option<i64>, u64, u64, u64, i128);
type CheckpointData = (RequestKey, f64, Vec<u8>, BTreeMap<String, Vec<f64>>);

#[derive(Default)]
pub struct Requests {
    /// (optional UTC day segment, dev, ino, size, mtime ns) when last read to `size`.
    key: Option<RequestKey>,
    since: f64,
    /// A torn last line, kept until an append completes it.
    tail: Vec<u8>,
    by_provider: BTreeMap<String, Vec<f64>>,
    /// Optional stat-validated binary checkpoint so a process restart resumes past the last
    /// persisted cursor instead of re-reading ~58 MB of 24h proxy-usage segments cold.
    checkpoint: Option<PathBuf>,
    /// `(seg_day, size)` last persisted to `checkpoint`.
    checkpoint_at: Option<(Option<i64>, u64)>,
}

impl Requests {
    pub fn with_checkpoint(mut self, path: PathBuf) -> Self {
        self.checkpoint = Some(path);
        self
    }

    fn forget(&mut self) {
        self.key = None;
        self.since = 0.0;
        self.tail.clear();
        self.by_provider.clear();
        self.checkpoint_at = None;
    }

    fn encode_checkpoint(
        key: RequestKey,
        since: f64,
        tail: &[u8],
        by_provider: &BTreeMap<String, Vec<f64>>,
    ) -> Option<Vec<u8>> {
        if tail.len() > CKPT_MAX_TAIL || by_provider.len() > CKPT_MAX_PROVIDERS || !since.is_finite() {
            return None;
        }
        let total_ts: usize = by_provider.values().map(Vec::len).sum();
        if total_ts > CKPT_MAX_TIMESTAMPS {
            return None;
        }
        let est = 64 + tail.len() + by_provider.len() * 24 + total_ts * 8;
        let mut out = Vec::with_capacity(est);
        out.extend_from_slice(&CKPT_MAGIC);
        out.extend_from_slice(&CKPT_VERSION.to_le_bytes());
        match key.0 {
            Some(day) => {
                out.push(1);
                out.extend_from_slice(&day.to_le_bytes());
            }
            None => {
                out.push(0);
                out.extend_from_slice(&0i64.to_le_bytes());
            }
        }
        out.extend_from_slice(&key.1.to_le_bytes());
        out.extend_from_slice(&key.2.to_le_bytes());
        out.extend_from_slice(&key.3.to_le_bytes());
        out.extend_from_slice(&key.4.to_le_bytes());
        out.extend_from_slice(&since.to_bits().to_le_bytes());
        out.extend_from_slice(&u32::try_from(tail.len()).ok()?.to_le_bytes());
        out.extend_from_slice(tail);
        out.extend_from_slice(&u32::try_from(by_provider.len()).ok()?.to_le_bytes());
        for (name, times) in by_provider {
            if name.len() > CKPT_MAX_NAME {
                return None;
            }
            out.extend_from_slice(&u32::try_from(name.len()).ok()?.to_le_bytes());
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(&u32::try_from(times.len()).ok()?.to_le_bytes());
            for &t in times {
                out.extend_from_slice(&t.to_bits().to_le_bytes());
            }
        }
        Some(out)
    }

    fn take_bytes<'a>(cur: &mut &'a [u8], n: usize) -> Option<&'a [u8]> {
        if cur.len() < n {
            return None;
        }
        let (head, rest) = cur.split_at(n);
        *cur = rest;
        Some(head)
    }

    fn decode_checkpoint(bytes: &[u8]) -> Option<CheckpointData> {
        let mut cur = bytes;
        if Self::take_bytes(&mut cur, 4)? != CKPT_MAGIC {
            return None;
        }
        let version = u32::from_le_bytes(Self::take_bytes(&mut cur, 4)?.try_into().ok()?);
        if version != CKPT_VERSION {
            return None;
        }
        let has_day = Self::take_bytes(&mut cur, 1)?[0];
        let raw_day = i64::from_le_bytes(Self::take_bytes(&mut cur, 8)?.try_into().ok()?);
        let seg_day = match has_day {
            0 => None,
            1 => Some(raw_day),
            _ => return None,
        };
        let dev = u64::from_le_bytes(Self::take_bytes(&mut cur, 8)?.try_into().ok()?);
        let ino = u64::from_le_bytes(Self::take_bytes(&mut cur, 8)?.try_into().ok()?);
        let size = u64::from_le_bytes(Self::take_bytes(&mut cur, 8)?.try_into().ok()?);
        let mtime_ns = i128::from_le_bytes(Self::take_bytes(&mut cur, 16)?.try_into().ok()?);
        let since = f64::from_bits(u64::from_le_bytes(Self::take_bytes(&mut cur, 8)?.try_into().ok()?));
        if !since.is_finite() {
            return None;
        }
        let tail_len = usize::try_from(u32::from_le_bytes(Self::take_bytes(&mut cur, 4)?.try_into().ok()?)).ok()?;
        if tail_len > CKPT_MAX_TAIL {
            return None;
        }
        let tail = Self::take_bytes(&mut cur, tail_len)?.to_vec();
        let prov_count = usize::try_from(u32::from_le_bytes(Self::take_bytes(&mut cur, 4)?.try_into().ok()?)).ok()?;
        if prov_count > CKPT_MAX_PROVIDERS {
            return None;
        }
        let mut by_provider = BTreeMap::new();
        let mut total_ts = 0usize;
        for _ in 0..prov_count {
            let name_len = usize::try_from(u32::from_le_bytes(Self::take_bytes(&mut cur, 4)?.try_into().ok()?)).ok()?;
            if name_len == 0 || name_len > CKPT_MAX_NAME {
                return None;
            }
            let name = std::str::from_utf8(Self::take_bytes(&mut cur, name_len)?).ok()?.to_owned();
            let ts_count = usize::try_from(u32::from_le_bytes(Self::take_bytes(&mut cur, 4)?.try_into().ok()?)).ok()?;
            total_ts = total_ts.checked_add(ts_count)?;
            if total_ts > CKPT_MAX_TIMESTAMPS {
                return None;
            }
            let raw_ts = Self::take_bytes(&mut cur, ts_count.checked_mul(8)?)?;
            let mut times = Vec::with_capacity(ts_count);
            for &chunk in raw_ts.as_chunks::<8>().0 {
                let t = f64::from_bits(u64::from_le_bytes(chunk));
                if !t.is_finite() {
                    return None;
                }
                times.push(t);
            }
            by_provider.insert(name, times);
        }
        if !cur.is_empty() {
            return None;
        }
        Some(((seg_day, dev, ino, size, mtime_ns), since, tail, by_provider))
    }

    fn load_checkpoint(path: &Path) -> Option<CheckpointData> {
        let (bytes, _) = fleetd_infra::fs::read_no_follow(path, CKPT_MAX_BYTES, false).ok()?;
        Self::decode_checkpoint(&bytes)
    }

    fn save_checkpoint(&mut self) {
        let (Some(path), Some(key)) = (self.checkpoint.as_ref(), self.key) else {
            return;
        };
        let Some(bytes) = Self::encode_checkpoint(key, self.since, &self.tail, &self.by_provider) else {
            return;
        };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if fleetd_infra::fs::replace_atomic(
            path,
            &bytes,
            fleetd_infra::fs::ReplaceOptions { mode: 0o600 },
        )
        .is_ok()
        {
            self.checkpoint_at = Some((key.0, key.3));
        }
    }

    fn read_open_segment(
        file: &mut std::fs::File,
        seg_path: &Path,
        seg_day: Option<i64>,
        since: f64,
        start: u64,
        mut pending: Vec<u8>,
        added: &mut BTreeMap<String, Vec<f64>>,
    ) -> std::io::Result<(RequestKey, Vec<u8>)> {
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "proxy-usage ledger is not a regular file"));
        }
        let mtime_ns = i128::from(meta.mtime()) * 1_000_000_000 + i128::from(meta.mtime_nsec());
        let key = (seg_day, meta.dev(), meta.ino(), meta.size(), mtime_ns);
        let remaining = key.3.saturating_sub(start);
        let tail = if remaining == 0 {
            pending
        } else {
            // Streamed a line at a time: a cold read after the seek covers the widest window (a day of a busy ledger).
            file.seek(SeekFrom::Start(start))?;
            let buf_cap = remaining.clamp(8192, 1 << 20) as usize;
            let mut lines = std::io::BufReader::with_capacity(buf_cap, file.by_ref().take(remaining));
            let mut raw = std::mem::take(&mut pending);
            loop {
                if lines.read_until(b'\n', &mut raw)? == 0 || !raw.ends_with(b"\n") {
                    break;
                }
                let line = &raw[..raw.len() - 1];
                if maybe_request_line(line) {
                    if let Ok(ev) = serde_json::from_slice::<RequestRow<'_>>(line) {
                        if ev.v.0 && ev.kind.0.as_deref() == Some("request") && !ev.failed.0 {
                            let at = ev.at.0.or(ev.ts.0).filter(|t| t.is_finite() && since < *t);
                            let provider = ev.provider.0.as_deref().unwrap_or_default().trim();
                            if let (Some(at), false) = (at, provider.is_empty()) {
                                let key_p = if provider.bytes().all(|b| !b.is_ascii_uppercase()) {
                                    provider.to_owned()
                                } else {
                                    provider.to_lowercase()
                                };
                                added.entry(key_p).or_default().push(at);
                            }
                        }
                    }
                }
                raw.clear();
            }
            raw
        };
        let now_meta = std::fs::symlink_metadata(seg_path)?;
        if !now_meta.file_type().is_file() || (now_meta.dev(), now_meta.ino()) != (key.1, key.2) || now_meta.size() < key.3 {
            return Err(std::io::Error::other("proxy-usage ledger changed during read"));
        }
        Ok((key, tail))
    }

    fn read_segment(
        seg_path: &Path,
        seg_day: Option<i64>,
        since: f64,
        start: u64,
        pending: Vec<u8>,
        added: &mut BTreeMap<String, Vec<f64>>,
    ) -> std::io::Result<(RequestKey, Vec<u8>)> {
        let mut file = fleetd_infra::fs::open_no_follow(seg_path, std::fs::OpenOptions::new().read(true), true)?;
        Self::read_open_segment(&mut file, seg_path, seg_day, since, start, pending, added)
    }

    fn update(&mut self, path: &Path, since: f64) -> std::io::Result<()> {
        if self.key.is_none() {
            if let Some(ckpt_path) = self.checkpoint.as_ref() {
                if let Some((key, ckpt_since, tail, by_provider)) = Self::load_checkpoint(ckpt_path) {
                    self.key = Some(key);
                    self.since = ckpt_since;
                    self.tail = tail;
                    self.by_provider = by_provider;
                    self.checkpoint_at = Some((key.0, key.3));
                }
            }
        }
        let segs = fleetd_infra::ledger_resume::segments(path)?;
        if segs.is_empty() {
            return Err(std::io::Error::new(std::io::ErrorKind::NotFound, "proxy-usage ledger absent"));
        }
        let mut added: BTreeMap<String, Vec<f64>> = BTreeMap::new();

        // Try warm incremental resume on the segment we last read, then advance through any newer daily segments.
        let mut resumed: Option<(RequestKey, Vec<u8>, f64)> = None;
        if let Some(old) = self.key {
            if since >= self.since {
                let keep_since = (since - SLEW_SLACK_S).max(self.since);
                if let Some(idx) = segs.iter().position(|s| s.day == old.0) {
                    let meta = std::fs::symlink_metadata(&segs[idx].path)?;
                    if !meta.file_type().is_file() {
                        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "proxy-usage ledger is not a regular file"));
                    }
                    let mtime_ns = i128::from(meta.mtime()) * 1_000_000_000 + i128::from(meta.mtime_nsec());
                    let cur_key = (segs[idx].day, meta.dev(), meta.ino(), meta.size(), mtime_ns);
                    let same_append = (cur_key.1, cur_key.2) == (old.1, old.2)
                        && cur_key.3 >= old.3
                        && (cur_key.3 > old.3 || cur_key == old);
                    if same_append {
                        let (mut key, mut tail) = if cur_key == old && idx + 1 == segs.len() {
                            (old, std::mem::take(&mut self.tail))
                        } else {
                            Self::read_segment(&segs[idx].path, segs[idx].day, keep_since, old.3, std::mem::take(&mut self.tail), &mut added)?
                        };
                        for seg in &segs[idx + 1..] {
                            let (next_key, next_tail) = Self::read_segment(&seg.path, seg.day, keep_since, 0, Vec::new(), &mut added)?;
                            key = next_key;
                            tail = next_tail;
                        }
                        resumed = Some((key, tail, keep_since));
                    }
                }
            }
        }

        let (reset, (key, tail, keep_since)) = if let Some(got) = resumed {
            (false, got)
        } else {
            let read_since = (since - SLEW_SLACK_S).max(0.0);
            let seek_floor = since - SEEK_SLACK_S;
            let floor_day = fleetd_infra::ledger_resume::utc_day(seek_floor);
            let mut candidates: Vec<_> = segs.iter().filter(|s| s.day.is_none_or(|d| d >= floor_day)).collect();
            if candidates.is_empty() {
                if let Some(last) = segs.last() {
                    candidates.push(last);
                }
            }
            let mut last_key = None;
            let mut last_tail = Vec::new();
            for (i, seg) in candidates.iter().enumerate() {
                let (k, t) = if i == 0 || seg.day.is_none() || seg.day == Some(floor_day) {
                    let mut file = fleetd_infra::fs::open_no_follow(&seg.path, std::fs::OpenOptions::new().read(true), true)?;
                    let meta = file.metadata()?;
                    if !meta.is_file() {
                        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "proxy-usage ledger is not a regular file"));
                    }
                    let start = fleetd_infra::tail::seek_since(&mut file, meta.size(), seek_floor, SEEK_GRAIN, SEEK_PROBE, ts_of)?;
                    Self::read_open_segment(&mut file, &seg.path, seg.day, read_since, start, Vec::new(), &mut added)?
                } else {
                    Self::read_segment(&seg.path, seg.day, read_since, 0, Vec::new(), &mut added)?
                };
                last_key = Some(k);
                last_tail = t;
            }
            let Some(k) = last_key else {
                return Err(std::io::Error::new(std::io::ErrorKind::NotFound, "proxy-usage ledger absent"));
            };
            (true, (k, last_tail, read_since))
        };

        if reset {
            self.by_provider = BTreeMap::new();
        }
        for (provider, mut times) in added {
            times.sort_by(f64::total_cmp);
            let held = self.by_provider.entry(provider).or_default();
            held.extend(times);
            held.sort_by(f64::total_cmp);
        }
        for times in self.by_provider.values_mut() {
            let expired = times.partition_point(|t| *t <= keep_since);
            times.drain(..expired);
        }
        self.by_provider.retain(|_, t| !t.is_empty());
        (self.key, self.since, self.tail) = (Some(key), keep_since, tail);
        let should_save = reset
            || self
                .checkpoint_at
                .is_none_or(|(d, sz)| d != key.0 || key.3.saturating_sub(sz) >= CKPT_SAVE_STEP_BYTES);
        if should_save {
            self.save_checkpoint();
        }
        Ok(())
    }

    pub fn windows(&mut self, path: &Path, now: f64, spans: &[u64]) -> Result<BTreeMap<u64, BTreeMap<String, usize>>, String> {
        let Some(widest) = spans.iter().copied().max() else { return Ok(BTreeMap::new()) };
        if let Err(e) = self.update(path, now - widest as f64) {
            self.forget();
            return Err(if e.kind() == std::io::ErrorKind::NotFound { "proxy-usage ledger absent".into() }
                       else { format!("proxy-usage ledger unreadable ({e})") });
        }
        Ok(spans.iter().map(|span| {
            let from = now - *span as f64;
            let counts = self.by_provider.iter().map(|(p, times)| {
                let end = times.partition_point(|t| *t <= now);
                (p.clone(), end - times[..end].partition_point(|t| *t <= from))
            }).filter(|(_, n)| *n > 0).collect();
            (*span, counts)
        }).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn pick(row: &Value) -> Option<(f64, String)> {
        Some((row["at"].as_f64()?, row["account"].as_str().unwrap_or_default().to_owned()))
    }

    fn feed(w: &mut Window, rows: &[Value], reset: bool) {
        let bytes = rows.iter().map(|r| format!("{r}\n")).collect::<String>().into_bytes();
        w.feed(&Delta { bytes, reset });
    }

    #[test]
    fn a_window_keeps_its_span_and_each_accounts_newest_row() {
        let mut w = Window::new(pick, Value::clone, 100.0);
        feed(&mut w, &[json!({"at": 0, "account": "a"}), json!({"at": 50, "account": "b"})], false);
        feed(&mut w, &[json!({"at": 160, "account": "b"})], false);
        let rows = w.rows();
        assert_eq!(rows, vec![json!({"at": 0, "account": "a"}), json!({"at": 160, "account": "b"})], "a's newest is stale, b's two: one kept");
        feed(&mut w, &[json!({"at": 10, "account": "c"})], true);
        assert_eq!(w.rows(), vec![json!({"at": 10, "account": "c"})], "a reset starts over");
    }

    #[test]
    fn requests_count_each_window_and_read_only_what_was_appended() {
        let dir = std::env::temp_dir().join(format!("g5-pace-req-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("proxy-usage.jsonl");
        let row = |at: f64, p: &str| format!("{}\n", json!({"v": 1, "kind": "request", "provider": p, "at": at, "ts": at}));
        std::fs::write(&path, [row(100.0, "Claude"), row(3000.0, "claude"), row(3500.0, "codex")].concat()).unwrap();
        let mut r = Requests::default();
        let got = r.windows(&path, 3600.0, &[600, 3600]).unwrap();
        assert_eq!(got[&600], BTreeMap::from([("codex".to_owned(), 1)]), "the window is open at its start: 3000 is not in (3000, 3600]");
        assert_eq!(got[&3600], BTreeMap::from([("claude".to_owned(), 2), ("codex".to_owned(), 1)]));
        use std::io::Write;
        std::fs::OpenOptions::new().append(true).open(&path).unwrap().write_all(row(3700.0, "codex").as_bytes()).unwrap();
        let got = r.windows(&path, 3800.0, &[600]).unwrap();
        assert_eq!(got[&600], BTreeMap::from([("codex".to_owned(), 2)]));
        std::fs::remove_file(&path).unwrap();
        assert_eq!(r.windows(&path, 3800.0, &[600]).unwrap_err(), "proxy-usage ledger absent");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn wave3_window_ignores_non_finite_timestamps() {
        fn pick_inf(row: &Value) -> Option<(f64, String)> {
            if row["inf"] == true {
                return Some((f64::INFINITY, "bad".to_owned()));
            }
            Some((row["at"].as_f64()?, row["account"].as_str().unwrap_or_default().to_owned()))
        }
        let mut w = Window::new(pick_inf, Value::clone, 100.0);
        w.apply(&json!({"at": 100.0, "account": "a"}));
        w.apply(&json!({"inf": true}));
        w.apply(&json!({"at": 120.0, "account": "b"}));
        assert_eq!(
            w.kept().count(),
            2,
            "non-finite timestamp must not poison newest or evict real rows"
        );
    }

    #[test]
    fn wave3_requests_handles_far_future_mtime_without_i64_overflow() {
        let dir = std::env::temp_dir().join(format!("g5-pace-req-mtime-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("proxy-usage.jsonl");
        let line = format!(
            "{}\n",
            json!({"v": 1, "kind": "request", "provider": "claude", "at": 3500.0, "ts": 3500.0})
        );
        std::fs::write(&path, line).unwrap();
        let future = std::time::UNIX_EPOCH + std::time::Duration::from_secs(10_000_000_000);
        if std::fs::File::options().write(true).open(&path).and_then(|f| f.set_modified(future)).is_ok() {
            let mut r = Requests::default();
            let got = r.windows(&path, 3600.0, &[600]).unwrap();
            assert_eq!(got[&600], BTreeMap::from([("claude".to_owned(), 1)]));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn requests_checkpoint_resumes_across_restart_and_invalidates_on_replace_or_corrupt() {
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!("g5-pace-req-ckpt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("proxy-usage.jsonl");
        let ckpt = dir.join("pace-requests-cursor.bin");
        let pad = "x".repeat(1024);
        let row = |at: f64, p: &str| {
            format!(
                "{}\n",
                json!({"v": 1, "kind": "request", "provider": p, "at": at, "ts": at, "pad": pad})
            )
        };
        let mut initial = String::new();
        for i in 0..800 {
            initial.push_str(&row(10_000.0 + i as f64, if i % 2 == 0 { "codex" } else { "claude" }));
        }
        std::fs::write(&path, &initial).unwrap();

        let mut cold = Requests::default().with_checkpoint(ckpt.clone());
        let first = cold.windows(&path, 11_000.0, &[600, 3600]).unwrap();
        assert_eq!(first[&3600]["codex"], 400);
        assert_eq!(first[&3600]["claude"], 400);
        assert!(ckpt.is_file(), "checkpoint must be persisted after cold read");

        // Append two new rows and open a brand-new `Requests` (process restart).
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(format!("{}{}", row(11_010.0, "codex"), row(11_020.0, "devin")).as_bytes())
            .unwrap();

        let read_rchar = || -> u64 {
            std::fs::read_to_string("/proc/thread-self/io")
                .ok()
                .and_then(|s| s.lines().find_map(|l| l.strip_prefix("rchar:")?.trim().parse().ok()))
                .unwrap_or(0)
        };
        let mut restarted = Requests::default().with_checkpoint(ckpt.clone());
        let r0 = read_rchar();
        let resumed = restarted.windows(&path, 11_050.0, &[600, 3600]).unwrap();
        let r1 = read_rchar();
        let oracle = Requests::default().windows(&path, 11_050.0, &[600, 3600]).unwrap();
        assert_eq!(resumed, oracle, "checkpoint resume must match cold read bit-for-bit");
        assert!(
            r1.saturating_sub(r0) < 128 * 1024,
            "checkpoint resume re-read the ~880 KiB ledger instead of only appended bytes: delta={} B",
            r1.saturating_sub(r0)
        );

        // Corrupt checkpoint and replaced ledger both fall back cleanly to cold read with exact parity.
        std::fs::write(&ckpt, b"corrupt-bytes").unwrap();
        std::fs::write(&path, row(11_040.0, "kimi")).unwrap();
        let mut recovered = Requests::default().with_checkpoint(ckpt);
        let got = recovered.windows(&path, 11_050.0, &[600]).unwrap();
        assert_eq!(got[&600], BTreeMap::from([("kimi".to_owned(), 1)]));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
