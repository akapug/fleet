//! Compact parsed cursor codec for [`super::CursorMemo`]: keeps standard v1/v2 cursor
//! fields (`dev`, `ino`, `off`, `base`, `ct`, `v`, `active`, `rid`, `row`, `at`, `skip`)
//! decoded in memory so settled cache hits avoid `serde_json::from_slice` and misses/writes
//! avoid `serde_json::to_vec`, while falling back to compact raw JSON bytes for any cursor
//! carrying unknown/extra fields so round-trip fidelity is 100% preserved.

use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};

const KC_DEV: u16 = 1 << 0;
const KC_INO: u16 = 1 << 1;
const KC_OFF: u16 = 1 << 2;
const KC_BASE: u16 = 1 << 3;
const KC_CT: u16 = 1 << 4;
const KC_V: u16 = 1 << 5;
const KC_ACTIVE: u16 = 1 << 6;
const KC_ACTIVE_TRUE: u16 = 1 << 7;
const KC_AT_MATCHES: u16 = 1 << 8;
const KC_RID_NULL: u16 = 1 << 9;
const KC_ROW_NULL: u16 = 1 << 10;
const KC_ROW_EQ_RID: u16 = 1 << 11;

pub(super) struct KnownCursor {
    dev: u64,
    ino: u64,
    off: i64,
    base: u64,
    ct: i64,
    v: i64,
    flags: u16,
    rid: Option<Box<str>>,
    row: Option<Box<str>>,
    skip: Option<Box<str>>,
}

impl KnownCursor {
    fn try_from_value(val: &Value) -> Option<Self> {
        let map = val.as_object()?;
        let (mut dev, mut ino, mut off, mut base, mut ct, mut v_num) = (0u64, 0u64, 0i64, 0u64, 0i64, 0i64);
        let mut flags = 0u16;
        let (mut rid_str, mut row_str, mut skip_str) = (None, None, None);
        let mut at_val = None;
        for (k, v) in map {
            match k.as_str() {
                "dev" => {
                    dev = v.as_u64()?;
                    flags |= KC_DEV;
                }
                "ino" => {
                    ino = v.as_u64()?;
                    flags |= KC_INO;
                }
                "off" => {
                    off = v.as_i64()?;
                    flags |= KC_OFF;
                }
                "base" => {
                    base = v.as_u64()?;
                    flags |= KC_BASE;
                }
                "ct" => {
                    ct = v.as_i64()?;
                    flags |= KC_CT;
                }
                "v" => {
                    v_num = v.as_i64()?;
                    flags |= KC_V;
                }
                "active" => {
                    flags |= KC_ACTIVE;
                    if v.as_bool()? {
                        flags |= KC_ACTIVE_TRUE;
                    }
                }
                "rid" => match v {
                    Value::Null => flags |= KC_RID_NULL,
                    Value::String(s) => rid_str = Some(s.as_str()),
                    _ => return None,
                },
                "row" => match v {
                    Value::Null => flags |= KC_ROW_NULL,
                    Value::String(s) => row_str = Some(s.as_str()),
                    _ => return None,
                },
                "skip" => skip_str = Some(v.as_str()?),
                "at" => at_val = Some(v),
                _ => return None,
            }
        }
        if let Some(at) = at_val {
            let arr = at.as_array()?;
            if arr.len() != 3
                || (flags & (KC_DEV | KC_INO | KC_OFF)) != (KC_DEV | KC_INO | KC_OFF)
                || arr[0].as_u64() != Some(dev)
                || arr[1].as_u64() != Some(ino)
                || arr[2].as_i64() != Some(off)
            {
                return None;
            }
            flags |= KC_AT_MATCHES;
        }
        let (rid, row) = match (rid_str, row_str) {
            (Some(r), Some(w)) if r == w => {
                flags |= KC_ROW_EQ_RID;
                (Some(Box::<str>::from(r)), None)
            }
            (r, w) => (r.map(Box::<str>::from), w.map(Box::<str>::from)),
        };
        Some(KnownCursor {
            dev,
            ino,
            off,
            base,
            ct,
            v: v_num,
            flags,
            rid,
            row,
            skip: skip_str.map(Box::<str>::from),
        })
    }

    fn to_value(&self) -> Value {
        let mut out = Map::new();
        let mut put = |bit: u16, k: &str, v: Value| {
            if self.flags & bit != 0 {
                out.insert(k.into(), v);
            }
        };
        put(KC_ACTIVE, "active", Value::Bool(self.flags & KC_ACTIVE_TRUE != 0));
        put(
            KC_AT_MATCHES,
            "at",
            Value::Array(vec![Value::from(self.dev), Value::from(self.ino), Value::from(self.off)]),
        );
        put(KC_BASE, "base", Value::from(self.base));
        put(KC_CT, "ct", Value::from(self.ct));
        put(KC_DEV, "dev", Value::from(self.dev));
        put(KC_INO, "ino", Value::from(self.ino));
        put(KC_OFF, "off", Value::from(self.off));
        put(KC_V, "v", Value::from(self.v));
        if self.flags & KC_RID_NULL != 0 {
            out.insert("rid".into(), Value::Null);
        } else if let Some(ref s) = self.rid {
            out.insert("rid".into(), Value::String(s.as_ref().to_owned()));
        }
        if self.flags & KC_ROW_NULL != 0 {
            out.insert("row".into(), Value::Null);
        } else if let Some(ref s) = if self.flags & KC_ROW_EQ_RID != 0 { &self.rid } else { &self.row } {
            out.insert("row".into(), Value::String(s.as_ref().to_owned()));
        }
        if let Some(ref s) = self.skip {
            out.insert("skip".into(), Value::String(s.as_ref().to_owned()));
        }
        Value::Object(out)
    }
}

/// Minimal cursor offset fields needed by `Pending::consume_state_meta` without materializing a JSON map.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CursorOffsets {
    pub(crate) dev: Option<u64>,
    pub(crate) ino: Option<u64>,
    pub(crate) base: u64,
    pub(crate) off: i64,
}

#[derive(Clone)]
pub(super) enum CachedCursor {
    Known(Arc<KnownCursor>),
    Raw(Box<[u8]>),
}

impl CachedCursor {
    pub(super) fn from_value(row: &Value) -> std::io::Result<Self> {
        if let Some(kc) = KnownCursor::try_from_value(row) {
            return Ok(Self::Known(Arc::new(kc)));
        }
        let compact = serde_json::to_vec(row)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        Ok(Self::Raw(compact.into_boxed_slice()))
    }

    pub(super) fn to_value(&self) -> std::io::Result<Value> {
        match self {
            Self::Known(kc) => Ok(kc.to_value()),
            Self::Raw(raw) => serde_json::from_slice(raw)
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e)),
        }
    }

    pub(super) fn offsets(&self) -> std::io::Result<Option<CursorOffsets>> {
        match self {
            Self::Known(kc) => {
                if kc.flags & KC_OFF == 0 {
                    return Ok(None);
                }
                Ok(Some(CursorOffsets {
                    dev: (kc.flags & KC_DEV != 0).then_some(kc.dev),
                    ino: (kc.flags & KC_INO != 0).then_some(kc.ino),
                    base: if kc.flags & KC_BASE != 0 { kc.base } else { 0 },
                    off: kc.off,
                }))
            }
            Self::Raw(raw) => {
                let row: Value = serde_json::from_slice(raw)
                    .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
                Ok(offsets_from_value(&row))
            }
        }
    }

    pub(super) fn heap_bytes(&self) -> usize {
        match self {
            Self::Known(kc) => {
                16 + std::mem::size_of::<KnownCursor>()
                    + kc.rid.as_ref().map_or(0, |s| s.len())
                    + kc.row.as_ref().map_or(0, |s| s.len())
                    + kc.skip.as_ref().map_or(0, |s| s.len())
            }
            Self::Raw(raw) => raw.len(),
        }
    }
}

pub(super) fn offsets_from_value(row: &Value) -> Option<CursorOffsets> {
    let map = row.as_object()?;
    let off = map.get("off").and_then(Value::as_i64)?;
    Some(CursorOffsets {
        dev: map.get("dev").and_then(Value::as_u64),
        ino: map.get("ino").and_then(Value::as_u64),
        base: map.get("base").and_then(Value::as_u64).unwrap_or(0),
        off,
    })
}

pub(super) const CURSOR_MEMO_MAX: usize = 65_536;
pub(super) const CURSOR_MEMO_MAX_BYTES: usize = 32 << 20;
const CURSOR_MEMO_CONTAINER_OVERHEAD: usize = 320;
pub(super) type MemoStamp = crate::statkey::Stamp;

pub(super) type MemoEntry = (MemoStamp, CachedCursor, u64, bool);

pub(super) struct CursorMemo {
    pub(super) entries: HashMap<Arc<Path>, MemoEntry>,
    pub(super) order: BTreeMap<u64, Arc<Path>>,
    seq: u64,
    pub(super) bytes: usize,
    max_entries: usize,
    max_bytes: usize,
}

impl Default for CursorMemo {
    fn default() -> Self {
        Self::with_caps(CURSOR_MEMO_MAX, CURSOR_MEMO_MAX_BYTES)
    }
}

impl CursorMemo {
    pub(super) fn with_caps(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            entries: HashMap::new(),
            order: BTreeMap::new(),
            seq: 0,
            bytes: 0,
            max_entries,
            max_bytes,
        }
    }

    fn cost(path: &Path, cached: &CachedCursor) -> usize { path.as_os_str().len().saturating_add(cached.heap_bytes()) }

    fn projected_total_bytes(&self, extra_entries: usize, extra_bytes: usize) -> usize {
        self.bytes
            .saturating_add(extra_bytes)
            .saturating_add(self.entries.len().saturating_add(extra_entries).saturating_mul(CURSOR_MEMO_CONTAINER_OVERHEAD))
    }

    pub(super) fn get(&mut self, path: &Path, stamp: MemoStamp, settled: bool) -> Option<CachedCursor> {
        let entry = self.entries.get_mut(path)?;
        if entry.0 != stamp || !(entry.3 || settled) { return None; }
        let old = entry.2;
        self.seq = self.seq.wrapping_add(1);
        entry.2 = self.seq;
        if let Some(k) = self.order.remove(&old) { self.order.insert(self.seq, k); }
        Some(entry.1.clone())
    }

    pub(super) fn insert(&mut self, path: &Path, stamp: MemoStamp, cached: CachedCursor, wt: bool) {
        self.remove(path);
        let cost = Self::cost(path, &cached);
        if cost.saturating_add(CURSOR_MEMO_CONTAINER_OVERHEAD) > self.max_bytes { return; }
        while self.entries.len() >= self.max_entries || self.projected_total_bytes(1, cost) > self.max_bytes {
            let Some((_, oldest)) = self.order.pop_first() else { break; };
            if let Some((_, old_cached, _, _)) = self.entries.remove(&oldest) {
                self.bytes = self.bytes.saturating_sub(Self::cost(&oldest, &old_cached));
            }
        }
        let key: Arc<Path> = Arc::from(path);
        self.seq = self.seq.wrapping_add(1);
        self.bytes = self.bytes.saturating_add(cost);
        self.order.insert(self.seq, Arc::clone(&key));
        self.entries.insert(key, (stamp, cached, self.seq, wt));
    }

    pub(super) fn remove(&mut self, path: &Path) {
        if let Some((_, old_cached, old_seq, _)) = self.entries.remove(path) {
            self.order.remove(&old_seq);
            self.bytes = self.bytes.saturating_sub(Self::cost(path, &old_cached));
        }
    }
}

pub(super) type Memo = Mutex<CursorMemo>;

pub(super) fn memo() -> &'static Memo {
    static MEMO: OnceLock<Memo> = OnceLock::new();
    MEMO.get_or_init(Default::default)
}

pub(super) fn read_through_memo_in(target: &Memo, path: &Path) -> std::io::Result<Value> {
    let st = fs::symlink_metadata(path)?;
    if !st.file_type().is_file() {
        return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput));
    }
    let stamp = crate::statkey::stamp_of(&st);
    let settled = crate::statkey::is_settled(stamp);
    let invalid = |e| std::io::Error::new(std::io::ErrorKind::InvalidData, e);
    if let Ok(mut held) = target.lock() {
        if let Some(cached) = held.get(path, stamp, settled) {
            drop(held);
            return cached.to_value();
        }
    }
    let bytes = fleetd_infra::fs::read_regular(path)?;
    let row: Value = serde_json::from_slice(&bytes).map_err(invalid)?;
    if settled {
        let cached = CachedCursor::from_value(&row)?;
        if let Ok(mut held) = target.lock() { held.insert(path, stamp, cached, false); }
    }
    Ok(row)
}

pub(super) fn read_through_memo(path: &Path) -> std::io::Result<Value> {
    read_through_memo_in(memo(), path)
}

/// Read a cursor JSON object through the stat-validated memo (used by `wake::furthest`).
pub(crate) fn read_cached_object(path: &Path) -> Option<Map<String, Value>> {
    if let Ok(Value::Object(map)) = read_through_memo(path) { Some(map) } else { None }
}

/// Result of reading a cursor file through `chat.cursor.memo` with `Pending::cursor`'s exact fault classification.
pub(crate) enum PendingCursorRead<T> {
    Missing,
    Valid(T),
    Malformed,
    Undecodable,
    Io(std::io::Error),
}

fn read_pending_raw<T>(
    path: &Path,
    from_cached: impl FnOnce(&CachedCursor) -> std::io::Result<Option<T>>,
    from_value: impl FnOnce(Value) -> Option<T>,
) -> PendingCursorRead<T> {
    let pre = match fs::symlink_metadata(path) {
        Ok(st) if st.file_type().is_file() => {
            let stamp = crate::statkey::stamp_of(&st);
            let settled = crate::statkey::is_settled(stamp);
            if let Ok(mut held) = memo().lock() {
                if let Some(cached) = held.get(path, stamp, settled) {
                    drop(held);
                    return match from_cached(&cached) {
                        Ok(Some(v)) => PendingCursorRead::Valid(v),
                        Ok(None) => PendingCursorRead::Malformed,
                        Err(_) => PendingCursorRead::Undecodable,
                    };
                }
            }
            Some((stamp, settled))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return PendingCursorRead::Missing,
        _ => None,
    };
    let bytes = match fleetd_infra::fs::read_regular(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return PendingCursorRead::Missing,
        Err(e) => return PendingCursorRead::Io(e),
    };
    let row: Value = match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(_) => return PendingCursorRead::Undecodable,
    };
    if let Some((stamp, true)) = pre {
        if fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_file() && crate::statkey::stamp_of(&m) == stamp) {
            if let Ok(cached) = CachedCursor::from_value(&row) {
                if let Ok(mut held) = memo().lock() {
                    held.insert(path, stamp, cached, false);
                }
            }
        }
    }
    match from_value(row) {
        Some(v) => PendingCursorRead::Valid(v),
        None => PendingCursorRead::Malformed,
    }
}

/// Zero-map-allocation stat-cached cursor offsets read for `Pending::cursor`.
pub(crate) fn read_pending_offsets(path: &Path) -> PendingCursorRead<CursorOffsets> {
    read_pending_raw(path, CachedCursor::offsets, |val| offsets_from_value(&val))
}

pub(super) fn forget_in(target: &Memo, path: &Path) {
    if let Ok(mut held) = target.lock() { held.remove(path); }
}

pub(super) fn forget(path: &Path) {
    forget_in(memo(), path);
}
