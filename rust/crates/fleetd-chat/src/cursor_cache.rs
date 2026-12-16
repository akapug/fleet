//! Compact parsed cursor codec for [`super::CursorMemo`]: keeps standard v1/v2 cursor
//! fields (`dev`, `ino`, `off`, `base`, `ct`, `v`, `active`, `rid`, `row`, `at`, `skip`)
//! decoded in memory so settled cache hits avoid `serde_json::from_slice` and misses/writes
//! avoid `serde_json::to_vec`, while falling back to compact raw JSON bytes for any cursor
//! carrying unknown/extra fields so round-trip fidelity is 100% preserved.

use serde_json::{Map, Value};
use std::sync::Arc;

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
