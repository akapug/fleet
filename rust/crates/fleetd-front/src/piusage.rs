//! The meter's reading of a pi seat that calls its vendor on its own key. Such a seat has no proxy to pop, so its
//! spend was in no ledger row and its budget read $0.00 whatever it spent. Its harness writes every reply with its
//! tokens to `<run dir>/pi-local-ledger.jsonl`; each becomes one request row of the proxy-usage ledger, which every
//! reader of spend folds. A seat whose calls go through a loopback address is left out: the proxy or engine behind
//! it is metered on its own, and its rows would count twice.
//!
//! Each is counted as an ESTIMATE: the whole cap out, and in as much as the seat's last summary that did come back
//! read.

use fleetd_infra::fs::{open_no_follow, read_no_follow, replace_atomic, ReplaceOptions};
use fleetd_infra::time::UtcTimestamp;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// The most of one ledger a pass reads; the rest is the next pass's.
const READ_MAX: u64 = 16 * 1024 * 1024;
/// How far back the first look at a ledger counts. Older replies belong to no budget that runs now.
const FIRST_LOOK_S: f64 = 2.0 * 86_400.0;
/// The processes whose model is kept between passes: a request names its model, its reply does not.
const MODELS_MAX: usize = 64;

/// What one look found, and where the next one starts. The place is saved only once the rows are safe ([`Look::save`]):
/// a look repeated writes the same row ids, and the budget sums an id once.
pub(crate) struct Look {
    pub events: Vec<Value>,
    place: PathBuf,
    next: Value,
}

impl Look {
    pub(crate) fn save(&self) {
        if let Some(dir) = self.place.parent() { let _ = fs::create_dir_all(dir); }
        if let Err(e) = fleetd_infra::json::encode(&self.next).map_err(|e| e.to_string())
            .and_then(|b| replace_atomic(&self.place, &b, ReplaceOptions { mode: 0o600 }).map_err(|e| e.to_string()))
        {
            eprintln!("proxy-usage: {} was not written ({e}); its rows are read again", self.place.display());
        }
    }
}

/// The provider word and token contract of the vendor the seat calls itself, or None for a loopback address.
fn direct(run_dir: &Path) -> Result<Option<(String, &'static str, u64, String)>, String> {
    let path = run_dir.join("models.json");
    let (raw, _) = read_no_follow(&path, 1 << 20, false).map_err(|e| format!("{} did not read ({e})", path.display()))?;
    let doc: Value = fleetd_infra::json::decode(&raw).map_err(|_| format!("{} is not JSON", path.display()))?;
    let provider = doc["providers"].as_object().and_then(|p| p.values().find(|p| p["baseUrl"].is_string()));
    let Some((provider, url)) = provider.and_then(|p| Some((p, p["baseUrl"].as_str()?))) else {
        return Err(format!("{} names no baseUrl", path.display()));
    };
    let authority = url.split_once("://").map_or(url, |(_, rest)| rest).split(['/', '?', '#']).next().unwrap_or("");
    let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let host = if host.starts_with('[') { host } else { host.split(':').next().unwrap_or("") };
    if host == "localhost" || host.starts_with("127.") || host.starts_with("[::1]") { return Ok(None); }
    // pi counts cached input apart from the rest whatever the vendor, so either contract reads back as written.
    let contract = if provider["api"] == "anthropic-messages" { "independent" } else { "subset" };
    let own = &provider["models"][0];
    Ok(Some((host.to_owned(), contract, own["maxTokens"].as_u64().unwrap_or(0), own["id"].as_str().unwrap_or("").to_owned())))
}

/// One reply as the record a proxy would have handed over, or None when it spent nothing and failed nothing.
fn record(line: &Value, at: f64, model: &str, provider: &str, contract: &str) -> Option<Value> {
    let usage = &line["usage"];
    let n = |key: &str| usage[key].as_f64().filter(|v| v.is_finite() && *v > 0.0).unwrap_or(0.0).trunc() as u64;
    let (input, output, read, write) = (n("input"), n("output"), n("cacheRead"), n("cacheWrite"));
    let spent = input + output + read + write > 0;
    let error = line["error"].as_str().unwrap_or("");
    if !spent && error.is_empty() { return None; }
    let reasoning = n("reasoning").min(output);
    let stamp = UtcTimestamp::from_unix_parts(at.floor() as i64, 0)?.format_utc_seconds();
    let mut rec = json!({
        "request_id": format!("pi:{}:{}:{at}", line["proc"].as_str().unwrap_or(""), line["ev"].as_str().unwrap_or("")),
        "timestamp": stamp, "provider": provider, "model": model, "failed": !spent,
        "token_breakdown": {"schema_version": 2, "quality": "complete", "token_accounting": contract,
            "input": {"uncached_tokens": input, "cache_read_tokens": read, "cache_write_tokens": write,
                      "cache_write_1h_tokens": n("cacheWrite1h").min(write), "total_tokens": input + read + write},
            "output": {"non_reasoning_tokens": output - reasoning, "reasoning_tokens": reasoning, "total_tokens": output}},
    });
    if !spent {
        // pi writes `<status> <the vendor's body>`; a fault of its own (a timeout) has no status.
        let (status, body) = error.split_once(' ').and_then(|(s, body)| Some((Some(s.parse::<u16>().ok()?), body))).unwrap_or((None, error));
        rec["fail"] = json!({"status_code": status, "body": body, "origin": "upstream"});
    }
    Some(rec)
}

/// The replies `seat`'s ledger gained since the last look, as request rows. No ledger, or a proxied seat, is no rows.
pub(crate) fn look(global: &Path, family: &str, seat: &str, run_dir: &Path, ts: f64) -> Result<Look, String> {
    let ledger = run_dir.join("pi-local-ledger.jsonl");
    let place = global.join(".state/pi-usage").join(format!("{seat}.json"));
    let mut look = Look { events: Vec::new(), place, next: Value::Null };
    let failed = |e: std::io::Error| format!("{} did not read ({e})", ledger.display());
    let mut file = match open_no_follow(&ledger, OpenOptions::new().read(true), false) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(look),
        Err(e) => return Err(failed(e)),
    };
    let st = file.metadata().map_err(failed)?;
    let kept = read_no_follow(&look.place, 1 << 20, false).ok().and_then(|(b, _)| fleetd_infra::json::decode::<Value>(&b).ok())
        .filter(|k| k["ino"] == json!(st.ino()) && k["at"].as_u64().is_some_and(|at| at <= st.len()));
    // A place kept before summaries were counted reads the ledger from its start once, for the failed ones alone.
    let counted = kept.as_ref().map_or(0, |k| k["at"].as_u64().unwrap_or(0));
    let mut summed = kept.as_ref().and_then(|k| k["summed"].as_u64());
    let from = if summed.is_some() { counted } else { 0 };
    if from == st.len() { look.next = kept.unwrap_or(Value::Null); return Ok(look); }
    let floor = if kept.is_some() && summed.is_some() { f64::MIN } else { ts - FIRST_LOOK_S };
    let Some((provider, contract, cap, own_model)) = direct(run_dir)? else { return Ok(look) };
    let mut models: Map<String, Value> = kept.and_then(|k| k["models"].as_object().cloned()).unwrap_or_default();

    file.seek(SeekFrom::Start(from)).map_err(failed)?;
    let mut raw = Vec::new();
    file.take(READ_MAX).read_to_end(&mut raw).map_err(failed)?;
    // A line still being written is the next look's, unless it alone fills a whole read.
    let whole = match raw.iter().rposition(|b| *b == b'\n') {
        Some(i) => i + 1,
        None if raw.len() as u64 == READ_MAX => raw.len(),
        None => 0,
    };
    let mut next_line = from;
    for text in raw[..whole].split(|b| *b == b'\n') {
        let old = next_line < counted;
        next_line += text.len() as u64 + 1;
        let Ok(mut line) = fleetd_infra::json::decode::<Value>(text) else { continue };
        let proc = line["proc"].as_str().unwrap_or("").to_owned();
        let proc = proc.as_str();
        match line["ev"].as_str().map(str::to_owned).as_deref() {
            Some("request") => {
                if let Some(model) = line["sent"]["model"].as_str() {
                    if models.len() >= MODELS_MAX && !models.contains_key(proc) { models.clear(); }
                    models.insert(proc.to_owned(), json!(model));
                }
            }
            Some(ev @ ("response" | "compaction" | "compaction_failed")) => {
                if ev == "compaction" { summed = line["usage"]["input"].as_u64().or(summed); }
                if ev == "compaction_failed" {
                    if !line["error"].as_str().is_some_and(|e| e.contains("hit the token cap")) { continue; }
                    line["usage"] = json!({"input": summed.unwrap_or(0), "output": cap});
                } else if old { continue; }
                let Some(at) = line["t"].as_f64().filter(|at| *at >= floor) else { continue };
                // A process whose first call is a summary has named no model yet: it is the seat's own.
                let model = models.get(proc).and_then(Value::as_str).unwrap_or(&own_model);
                let Some(rec) = record(&line, at, model, &provider, contract) else { continue };
                look.events.extend(crate::proxyusage::request_event(family, seat, None, None, &rec, ts, &HashMap::new()));
            }
            _ => {}
        }
    }
    look.next = json!({"ino": st.ino(), "at": from + whole as u64, "models": models, "summed": summed.unwrap_or(0)});
    Ok(look)
}
