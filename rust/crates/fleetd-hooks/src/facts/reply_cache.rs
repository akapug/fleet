//! The stat-cached reader of stop-reply's optional on-disk cache (`prompt-census.json`), kept separate from `stop.reply_data`'s response builder so an absent file (an empty census) stays distinct from any `"status": "ok"` response envelope.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use fleetd_infra::filecache::{FileStamp, StatCache};
use fleetd_infra::time::UtcTimestamp;
use serde_json::{Map, Value};

use super::read_json_opt;

const CENSUS_CACHE_CAP: usize = 8;

pub(crate) enum ParsedCensus {
    /// Valid JSON object with an object `df`; `base` preserves all other top-level keys verbatim.
    Projected {
        base: Map<String, Value>,
        df: HashMap<String, Value>,
    },
    /// Exact parent passthrough value (absent/invalid/non-object -> `{turns:0,df:{}}`, or raw object whose `df` is missing/non-object).
    Raw(Value),
}

pub(crate) fn empty_census_value() -> Value {
    let mut map = Map::with_capacity(2);
    map.insert("turns".into(), Value::from(0));
    map.insert("df".into(), Value::Object(Map::new()));
    Value::Object(map)
}

fn path_stamp(path: &Path) -> Option<FileStamp> {
    fs::metadata(path).ok().map(|m| FileStamp::from_meta(&m))
}

pub(crate) fn cached_prompt_census(global_dir: &Path, now_epoch: f64) -> Arc<ParsedCensus> {
    static CACHE: OnceLock<Mutex<StatCache<PathBuf, Arc<ParsedCensus>>>> = OnceLock::new();
    let path = global_dir.join(".state/prompt-census.json");
    let Some(stamp) = path_stamp(&path) else {
        return Arc::new(ParsedCensus::Raw(empty_census_value()));
    };
    let cache = CACHE.get_or_init(|| Mutex::new(StatCache::new(CENSUS_CACHE_CAP)));
    if let Some(val) = cache.lock().unwrap_or_else(|e| e.into_inner()).get_matching(&path, &stamp) {
        return Arc::clone(val);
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
    let racy = fleetd_store::store_jit::RACY_S;
    if wall - (stamp.mtime_ns() as f64 * 1e-9) >= racy && path_stamp(&path) == Some(stamp) {
        cache.lock().unwrap_or_else(|e| e.into_inner()).put(path, stamp, Arc::clone(&val), 0);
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
