//! Stat-cached readers for stop-reply's optional on-disk caches (`stop-reply-index.json` and
//! `prompt-census.json`). Kept separate from `stop.reply_data`'s response builder so absent-file
//! answers (empty census, or `None` triggering live in-process index build) are clearly distinct
//! from any `"status": "ok"` response envelope.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use fleetd_infra::time::UtcTimestamp;
use fleetd_store::store_jit::FileSig;
use serde_json::{Map, Value};

use super::git::file_sig;
use super::read_json_opt;

const REPLY_FILE_CACHE_CAP: usize = 8;
const CENSUS_CACHE_CAP: usize = 8;

pub(crate) struct ParsedReplyFile {
    pub(crate) next_expiry: Option<f64>,
    pub(crate) entries: Vec<Value>,
    pub(crate) df: Map<String, Value>,
}

#[derive(PartialEq, Eq)]
struct ReplyFileSig {
    file: FileSig,
    #[cfg(unix)]
    dev_ctime: (u64, i64, i64),
}

impl ReplyFileSig {
    fn at(path: &Path) -> Option<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;

        let meta = fs::metadata(path).ok()?;
        Some(Self {
            file: FileSig::of(path.to_path_buf(), &meta),
            // Inodes are device-local, and chmod changes ctime without changing mtime.
            #[cfg(unix)]
            dev_ctime: (meta.dev(), meta.ctime(), meta.ctime_nsec()),
        })
    }
}

struct HeldReplyFile {
    sig: ReplyFileSig,
    doc: Option<Arc<ParsedReplyFile>>,
}

pub(crate) enum ParsedCensus {
    /// Valid JSON object with an object `df`; `base` preserves all other top-level keys verbatim.
    Projected {
        base: Map<String, Value>,
        df: HashMap<String, Value>,
    },
    /// Exact parent passthrough value (absent/invalid/non-object -> `{turns:0,df:{}}`, or raw object whose `df` is missing/non-object).
    Raw(Value),
}

struct HeldCensus {
    path: PathBuf,
    sig: FileSig,
    val: Arc<ParsedCensus>,
}

pub(crate) fn lru_touch<T>(held: &mut Vec<T>, pos: usize) {
    if pos + 1 < held.len() {
        let hit = held.remove(pos);
        held.push(hit);
    }
}

pub(crate) fn lru_push<T>(held: &mut Vec<T>, cap: usize, item: T) {
    while held.len() >= cap {
        held.remove(0);
    }
    held.push(item);
}

pub(crate) fn empty_census_value() -> Value {
    let mut map = Map::with_capacity(2);
    map.insert("turns".into(), Value::from(0));
    map.insert("df".into(), Value::Object(Map::new()));
    Value::Object(map)
}

pub(crate) fn cached_stop_reply_file(global_dir: &Path, now_epoch: f64) -> Option<Arc<ParsedReplyFile>> {
    static CACHE: OnceLock<Mutex<Vec<HeldReplyFile>>> = OnceLock::new();
    let path = global_dir.join(".state/rulehost/stop-reply-index.json");
    let sig = ReplyFileSig::at(&path)?;
    let cache = CACHE.get_or_init(|| Mutex::new(Vec::new()));
    {
        let mut held = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = held.iter().position(|h| h.sig == sig) {
            let doc = held[pos].doc.as_ref().map(Arc::clone);
            lru_touch(&mut held, pos);
            return doc.filter(|d| d.next_expiry.is_none_or(|exp| exp > now_epoch));
        }
    }
    let Ok(Some(doc)) = read_json_opt(&path) else {
        return None;
    };
    let parsed = (doc.get("v").and_then(Value::as_i64) == Some(2)).then(|| {
        Arc::new(ParsedReplyFile {
            next_expiry: doc.get("next_expiry_epoch").and_then(Value::as_f64),
            entries: doc.get("entries").and_then(Value::as_array).cloned().unwrap_or_default(),
            df: doc.get("df").and_then(Value::as_object).cloned().unwrap_or_default(),
        })
    });
    let wall = UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).unwrap_or(now_epoch);
    let racy = fleetd_store::store_jit::racy_s(global_dir);
    if wall - sig.file.changed_s() >= racy && ReplyFileSig::at(&path).as_ref() == Some(&sig) {
        let mut held = cache.lock().unwrap_or_else(|e| e.into_inner());
        held.retain(|h| h.sig.file.path() != path.as_path());
        lru_push(
            &mut held,
            REPLY_FILE_CACHE_CAP,
            HeldReplyFile { sig, doc: parsed.as_ref().map(Arc::clone) },
        );
    }
    parsed.filter(|d| d.next_expiry.is_none_or(|exp| exp > now_epoch))
}

pub(crate) fn cached_prompt_census(global_dir: &Path, now_epoch: f64) -> Arc<ParsedCensus> {
    static CACHE: OnceLock<Mutex<Vec<HeldCensus>>> = OnceLock::new();
    let path = global_dir.join(".state/prompt-census.json");
    let sig = match fs::metadata(&path) {
        Ok(m) => FileSig::of(path.clone(), &m),
        Err(_) => return Arc::new(ParsedCensus::Raw(empty_census_value())),
    };
    let cache = CACHE.get_or_init(|| Mutex::new(Vec::new()));
    {
        let mut held = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = held.iter().position(|h| h.path == path && h.sig == sig) {
            let val = Arc::clone(&held[pos].val);
            lru_touch(&mut held, pos);
            return val;
        }
    }
    let Ok(Some(doc)) = read_json_opt(&path) else {
        return Arc::new(ParsedCensus::Raw(empty_census_value()));
    };
    let val = Arc::new(match doc {
        Value::Object(mut obj) => match obj.remove("df") {
            Some(Value::Object(m)) => ParsedCensus::Projected { base: obj, df: m.into_iter().collect() },
            Some(other) => {
                obj.insert("df".into(), other);
                ParsedCensus::Raw(Value::Object(obj))
            }
            None => ParsedCensus::Raw(Value::Object(obj)),
        },
        _ => ParsedCensus::Raw(empty_census_value()),
    });
    let wall = UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).unwrap_or(now_epoch);
    let racy = fleetd_store::store_jit::racy_s(global_dir);
    if wall - sig.changed_s() >= racy && file_sig(path.clone()).as_ref() == Some(&sig) {
        let mut held = cache.lock().unwrap_or_else(|e| e.into_inner());
        held.retain(|h| h.path != path);
        lru_push(&mut held, CENSUS_CACHE_CAP, HeldCensus { path, sig, val: Arc::clone(&val) });
    }
    val
}

pub(crate) fn project_census_for_entries(census: &ParsedCensus, entries: &[Value]) -> Value {
    match census {
        ParsedCensus::Raw(v) => v.clone(),
        ParsedCensus::Projected { base, df: full_df } => {
            let mut df = Map::new();
            for entry in entries {
                if let Some(probes) = entry.get("probes").and_then(Value::as_array) {
                    for probe in probes {
                        if let Some(p) = probe.as_array().and_then(|pair| pair.first()).and_then(Value::as_str) {
                            let key = if p.bytes().all(|b| !b.is_ascii_uppercase() && b.is_ascii()) {
                                std::borrow::Cow::Borrowed(p)
                            } else {
                                std::borrow::Cow::Owned(p.to_lowercase())
                            };
                            if !df.contains_key(key.as_ref()) {
                                if let Some(count) = full_df.get(key.as_ref()) {
                                    df.insert(key.into_owned(), count.clone());
                                }
                            }
                        }
                    }
                }
            }
            let mut out = base.clone();
            out.insert("df".into(), Value::Object(df));
            Value::Object(out)
        }
    }
}
