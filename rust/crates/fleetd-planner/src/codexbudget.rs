//! Writes `.state/codex-pool-budget.json`, appends `.state/codex-budget-history.jsonl`, and writes
//! `.state/codex-runway.json` + `.state/seat-burn.json` under `<global>/.state` for `publisher::Facts::codex_facts`,
//! `burn::accounts::codex_account_block`, `burn::runway`, and `fleetd-console`'s reset inventory reader.
//!
//! Reuses `codexstore::Store::legacy_census`, `credhomes`, `orcaread`, and `publisher::{Cfg, policy, bind_plan,
//! measured_key, round, kernel::{segment, same_reset, forecast}, adapters::{window_rate, plan_actionable, pool_member}}`.
//! Runs probes on a dedicated background worker thread off the Bones clock (`Worker`), using `curl -q --config -` so
//! access tokens never enter argv, logs, or persisted records.

use crate::burn::fmt_hours;
use crate::codexstore::Store as CodexStore;
use crate::credhomes::{self, PoolMemberInput};
use crate::orcaread::{self, mask_identity, num, write_record};
use crate::publisher::adapters::{plan_actionable, pool_member, window_rate};
use crate::publisher::kernel::{forecast, same_reset, segment, Row as WalkRow, HOUR};
use crate::publisher::{bind_plan, measured_key, policy, round, Cfg as PaceCfg, Point};
use crate::settings::Settings;
use fleetd_infra::child;
use fleetd_infra::fs::{open_no_follow, read_no_follow, replace_atomic, LockGuard, ReplaceOptions};
use fleetd_infra::json::{decode, encode, truthy, truthy_opt};
use fleetd_infra::ledger_resume::{self, bits_json, bits_of, checkpoint_path, fold_kept_since, pace_this_thread, window_start_with, Checkpoint, LedgerCursor};
use fleetd_infra::time::{civil_from_days, UtcTimestamp, Zone};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, ErrorKind, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const FAMILY: &str = "codex";
const V: i64 = 1;
pub(crate) const BUDGET_NAME: &str = "codex-pool-budget.json";
const RUNWAY_NAME: &str = "codex-runway.json";
const HISTORY_NAME: &str = "codex-budget-history.jsonl";
pub(crate) const SEAT_BURN_NAME: &str = "seat-burn.json";
const CENSUS_MEASURED: &str = "measured";
const CENSUS_EMPTY: &str = "known-empty";
const CENSUS_UNREAD: &str = "unread";
const RUNWAY_UNKNOWN: &str = "unknown";
pub(crate) const CODEX_GATE_MAX_AGE_S: f64 = 3600.0;
const PANE: &str = "pane host";
const PANE_UNSIZED: &str = "size UNKNOWN: no fleet home holds this login, so its tokens never pass the proxy and no tokens-per-percent weight is measured, and the pane host names no plan for it";
const CREDITS_DEPLETED_TYPES: [&str; 2] = ["workspace_member_credits_depleted", "workspace_owner_credits_depleted"];
const WALL_UNRECOGNISED: &str = "unrecognised";
const RECORD_MAX_BYTES: u64 = 16 << 20;
const MAX_PROBE_BODY: usize = 1 << 20;
const USAGE_CKPT_NAME: &str = "codex-budget-usage";
const MAX_CREDITS_PER_ACCOUNT: i64 = 256;
const MAX_WORKER_DELAY_S: f64 = 86_400.0;
const KEEP_KEYS: [&str; 15] = [
    "account_id", "user_id", "email", "plan", "tier", "file", "state", "status", "allowed",
    "reached_type", "note", "windows", "binding", "longest_pct", "reset_credits",
];
const CURL_BASE_ARGS: [&str; 10] = [
    "-q", "--silent", "--show-error", "--globoff",
    "--proto", "=http,https", "--proto-redir", "=http,https",
    "--write-out", "\n%{http_code}",
];

/// Outcome of one vendor `wham/usage` GET probe.
#[derive(Clone, Debug, PartialEq)]
pub enum FetchReply {
    Ok(Value),
    HttpError(u16),
    NetworkError,
}

/// Probe transport: `(url, access_token, account_id, timeout_s) -> FetchReply`.
pub type Fetch = Arc<dyn Fn(&str, &str, Option<&str>, f64) -> FetchReply + Send + Sync>;

fn valid_http_url(url: &str) -> bool {
    (url.starts_with("http://") || url.starts_with("https://")) && !url.bytes().any(|b| b <= 0x20 || b == 0x7f)
}

fn valid_header_token(value: &str) -> bool {
    !value.is_empty() && !value.bytes().any(|b| b < 0x20 || b == 0x7f)
}

fn curl_quote(out: &mut Vec<u8>, bytes: &[u8]) {
    out.push(b'"');
    for &b in bytes {
        match b {
            b'\\' => out.extend_from_slice(b"\\\\"),
            b'"' => out.extend_from_slice(b"\\\""),
            b'\n' => out.extend_from_slice(b"\\n"),
            b'\r' => out.extend_from_slice(b"\\r"),
            b'\t' => out.extend_from_slice(b"\\t"),
            0x0b => out.extend_from_slice(b"\\v"),
            _ => out.push(b),
        }
    }
    out.push(b'"');
}

fn build_curl_config(url: &str, token: &str, account_id: Option<&str>) -> Option<Vec<u8>> {
    if !valid_http_url(url) || !valid_header_token(token) { return None; }
    let mut cfg = Vec::new();
    let mut push_kv = |k: &[u8], v: &[u8]| { cfg.extend_from_slice(k); curl_quote(&mut cfg, v); cfg.push(b'\n'); };
    push_kv(b"url = ", url.as_bytes());
    let mut auth = b"Authorization: Bearer ".to_vec();
    auth.extend_from_slice(token.as_bytes());
    push_kv(b"header = ", &auth);
    if let Some(acct) = account_id.filter(|s| !s.is_empty()) {
        if !valid_header_token(acct) { return None; }
        let mut hdr = b"chatgpt-account-id: ".to_vec();
        hdr.extend_from_slice(acct.as_bytes());
        push_kv(b"header = ", &hdr);
    }
    Some(cfg)
}

fn safe_duration_secs(val: f64, default_s: f64, min_s: f64, max_s: f64) -> Duration {
    let secs = if val.is_finite() { val } else { default_s };
    fleetd_infra::time::safe_duration_secs(secs.clamp(min_s, max_s))
}

/// Production `curl -q` probe with URL and Authorization header sent only on stdin config.
pub fn fetch_curl(url: &str, token: &str, account_id: Option<&str>, timeout_s: f64) -> FetchReply {
    let Some(config) = build_curl_config(url, token, account_id) else { return FetchReply::NetworkError };
    let timeout = safe_duration_secs(timeout_s, 15.0, 1.0, 120.0);
    let max_time = format!("{:.1}", timeout.as_secs_f64());
    let mut cmd = Command::new("curl");
    cmd.args(CURL_BASE_ARGS).args(["--max-time", max_time.as_str(), "--config", "-"]);
    let Ok(got) = child::capped(&mut cmd, Some(&config), timeout + Duration::from_secs(4), MAX_PROBE_BODY) else {
        return FetchReply::NetworkError;
    };
    if !got.finished() || !got.ok() { return FetchReply::NetworkError; }
    let Some(split) = got.out.iter().rposition(|&b| b == b'\n') else { return FetchReply::NetworkError };
    let Ok(code) = String::from_utf8_lossy(&got.out[split + 1..]).trim().parse::<u16>() else { return FetchReply::NetworkError };
    if code == 0 { return FetchReply::NetworkError; }
    if !(200..300).contains(&code) { return FetchReply::HttpError(code); }
    FetchReply::Ok(decode::<Value>(&got.out[..split]).unwrap_or(Value::Null))
}

// -- vendor body parsing & validation ----------------------------------------------------------------

fn non_neg_int(v: Option<&Value>) -> Option<i64> {
    v.filter(|v| v.is_i64() || v.is_u64()).and_then(Value::as_i64).filter(|n| *n >= 0)
}

fn non_empty_str(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned)
}

fn account_plan(row: &Value, field: &str) -> Option<String> {
    row.get(field).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned)
}

fn label_of(row: &Value) -> String {
    non_empty_str(row.get("email"))
        .or_else(|| non_empty_str(row.get("account_id")).map(|id| credhomes::short(Some(&id))))
        .or_else(|| non_empty_str(row.get("file")))
        .unwrap_or_else(|| "?".to_owned())
}

fn wall_kind(reached: Option<&str>) -> Option<&'static str> {
    match reached? {
        r if CREDITS_DEPLETED_TYPES.contains(&r) => Some("credit-balance"),
        "rate_limit_reached" => Some("rate-limit"),
        _ => Some(WALL_UNRECOGNISED),
    }
}

fn reached_type(data: &Value) -> Option<String> {
    match data.get("rate_limit_reached_type") {
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        Some(Value::Object(m)) => non_empty_str(m.get("type")),
        _ => None,
    }
}

fn balance_from_str(raw: &str) -> Option<i64> {
    let (whole_s, frac_s) = match raw.split_once('.') {
        Some((w, f)) if !f.is_empty() && f.bytes().all(|b| b.is_ascii_digit()) => (w, f),
        Some(_) => return None,
        None => (raw, ""),
    };
    if whole_s.is_empty() || !whole_s.bytes().all(|b| b.is_ascii_digit()) { return None; }
    let count: i64 = whole_s.parse().ok()?;
    (count > 0 || frac_s.bytes().all(|b| b == b'0')).then_some(count)
}

fn parse_bonus(v: Option<&Value>) -> Option<i64> {
    let block = v?.as_object()?;
    match block.get("has_credits") {
        Some(Value::Bool(false)) => return Some(0),
        Some(Value::Bool(true)) => {}
        _ => return None,
    }
    let raw = block.get("balance")?;
    if let Some(s) = raw.as_str() { return balance_from_str(s.trim()); }
    if let Some(n) = non_neg_int(Some(raw)) { return Some(n); }
    raw.as_f64().filter(|f| f.is_finite() && *f >= 0.0 && (*f == 0.0 || *f >= 1.0)).map(|f| f as i64)
}

fn usage_balance(data: &Value) -> Option<Value> {
    let obj = data.as_object()?;
    let block = obj.get("rate_limit_reset_credits").and_then(Value::as_object);
    let available = block.and_then(|b| non_neg_int(b.get("available_count")));
    let applicable = block.and_then(|b| non_neg_int(b.get("applicable_available_count")));
    let bonus = parse_bonus(obj.get("credits"));
    if available.is_none() && bonus.is_none() { return None; }
    Some(json!({"available": available, "applicable": applicable, "bonus": bonus}))
}

fn held_balance(value: Option<&Value>) -> Option<Value> {
    let obj = value?.as_object()?;
    let (held, bonus) = (non_neg_int(obj.get("available")), non_neg_int(obj.get("bonus")));
    if held.is_none() && bonus.is_none() { return None; }
    Some(json!({"available": held, "applicable": non_neg_int(obj.get("applicable")), "bonus": bonus}))
}

fn sanitize_scoped(name: &str) -> String {
    let (mut out, mut dash) = (String::new(), false);
    for ch in name.to_ascii_lowercase().chars() {
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '.' {
            if dash && !out.is_empty() { out.push('-'); }
            dash = false;
            out.push(ch);
        } else {
            dash = true;
        }
    }
    format!("-{out}")
}

fn push_rate_limit_gauges(out: &mut Vec<Value>, rl: Option<&Value>, suffix: &str) {
    let Some(obj) = rl.and_then(Value::as_object) else { return };
    for (wkey, fallback) in [("primary_window", "5h"), ("secondary_window", "7d")] {
        let Some(w) = obj.get(wkey).and_then(Value::as_object) else { continue };
        let secs = w.get("limit_window_seconds").and_then(Value::as_i64).unwrap_or(0);
        let base = if secs > 0 && secs % 86_400 == 0 { format!("{}d", secs / 86_400) }
            else if secs > 0 && secs % 3600 == 0 { format!("{}h", secs / 3600) }
            else { fallback.to_owned() };
        let util = num(w.get("used_percent")).map(|p| round(p / 100.0, 4));
        out.push(json!({"label": format!("{base}{suffix}"), "kind": if secs < 86_400 { "session" } else { "period" },
                        "utilization": util, "reset": w.get("reset_at").cloned().unwrap_or(Value::Null),
                        "limit": null, "remaining": null}));
    }
}

fn codex_gauges(data: &Value) -> Vec<Value> {
    let mut gauges = Vec::new();
    push_rate_limit_gauges(&mut gauges, data.get("rate_limit"), "");
    for extra in data.get("additional_rate_limits").and_then(Value::as_array).into_iter().flatten() {
        let Some(eobj) = extra.as_object() else { continue };
        let name = non_empty_str(eobj.get("limit_name")).or_else(|| non_empty_str(eobj.get("metered_feature")))
            .unwrap_or_else(|| "scoped".to_owned());
        push_rate_limit_gauges(&mut gauges, eobj.get("rate_limit"), &sanitize_scoped(&name));
    }
    gauges
}

fn label_seconds(label: &str) -> i64 {
    if let Some(n) = label.strip_suffix('d').and_then(|s| s.parse::<i64>().ok()).filter(|&n| n >= 0) { return n.saturating_mul(86_400); }
    if let Some(n) = label.strip_suffix('h').and_then(|s| s.parse::<i64>().ok()).filter(|&n| n >= 0) { return n.saturating_mul(3600); }
    0
}

fn windows_of(gauges: &[Value], now: f64) -> Vec<Value> {
    let mut out: Vec<Value> = gauges.iter().filter_map(|g| {
        let lbl = g["label"].as_str().unwrap_or_default();
        if lbl.contains('-') { return None; }
        let (util, reset) = (num(g.get("utilization")), num(g.get("reset")));
        Some(json!({"label": lbl, "seconds": label_seconds(lbl), "used_percent": util.map(|u| round(u * 100.0, 1)),
                    "reset_at": g.get("reset").cloned().unwrap_or(Value::Null),
                    "reset_after_seconds": reset.map(|r| (r - now).floor().max(0.0) as i64)}))
    }).collect();
    out.sort_by(|a, b| b["seconds"].as_i64().unwrap_or(0).cmp(&a["seconds"].as_i64().unwrap_or(0)));
    out
}

fn binding_gauge_of(gauges: &[Value]) -> Value {
    let wide: Vec<&Value> = gauges.iter().filter(|g| !g["label"].as_str().unwrap_or_default().contains('-')).collect();
    if let Some(unread) = wide.iter().find(|g| num(g.get("utilization")).is_none()) { return (*unread).clone(); }
    wide.into_iter().max_by(|a, b| {
        num(a.get("utilization")).unwrap_or(0.0).total_cmp(&num(b.get("utilization")).unwrap_or(0.0))
            .then_with(|| label_seconds(a["label"].as_str().unwrap_or_default()).cmp(&label_seconds(b["label"].as_str().unwrap_or_default())))
    }).cloned().unwrap_or(Value::Null)
}

fn validate_windows(data: &Value) -> Result<(), String> {
    let Some(rl_val) = data.get("rate_limit").filter(|v| !v.is_null()) else { return Ok(()) };
    let rl = rl_val.as_object().ok_or_else(|| "rate_limit is not an object".to_owned())?;
    for key in ["primary_window", "secondary_window"] {
        let Some(w_val) = rl.get(key).filter(|v| !v.is_null()) else { continue };
        let w = w_val.as_object().ok_or_else(|| format!("{key} is not an object"))?;
        if num(w.get("used_percent")).is_none() { return Err(format!("{key} carries no numeric used_percent")); }
        for field in ["limit_window_seconds", "reset_at"] {
            if w.get(field).is_some_and(|fv| !fv.is_null() && num(Some(fv)).is_none()) {
                return Err(format!("{key} carries a non-numeric {field}"));
            }
        }
    }
    Ok(())
}

/// How much of its week a usage answer says is used; None when the answer does not read or names no account-wide week.
pub(crate) fn weekly_used(data: &Value, now: f64) -> Option<f64> {
    validate_windows(data).ok()?;
    let row = json!({"windows": windows_of(&codex_gauges(data), now)});
    num(fleetd_infra::codexreset::weekly_window(&row)?.get("used_percent"))
}

/// One pooled budget row re-read from a fresh `wham/usage` answer: the same fields `probe` derives,
/// over the standing row's identity (the auto-reset pass's near-member re-read). None when the answer
/// does not read as a usage body — the caller keeps the standing row.
pub(crate) fn refresh_row(row: &Value, data: &Value, now: f64, ceiling: f64) -> Option<Value> {
    let obj = data.as_object()?;
    validate_windows(data).ok()?;
    let keep = |k: &str| row.get(k).cloned().unwrap_or(Value::Null);
    let plan = if obj.contains_key("plan_type") { account_plan(data, "plan_type") }
        else { row.get("plan").and_then(Value::as_str).map(str::trim).filter(|p| !p.is_empty()).map(str::to_owned) };
    let email = non_empty_str(obj.get("email")).or_else(|| row.get("email").and_then(Value::as_str).map(str::to_owned));
    let reached = reached_type(data);
    let balance = usage_balance(data);
    let (rl, gauges) = (obj.get("rate_limit").and_then(Value::as_object), codex_gauges(data));
    let windows = windows_of(&gauges, now);
    let binding = windows.iter().max_by(|a, b| {
        num(a.get("used_percent")).unwrap_or(0.0).total_cmp(&num(b.get("used_percent")).unwrap_or(0.0))
            .then_with(|| a["seconds"].as_i64().unwrap_or(0).cmp(&b["seconds"].as_i64().unwrap_or(0)))
    }).cloned();
    let allowed = rl.and_then(|r| r.get("allowed")).cloned().unwrap_or(Value::Null);
    let exhausted = rl.is_some_and(|r| truthy_opt(r.get("limit_reached"))) || allowed == Value::Bool(false)
        || windows.iter().any(|w| num(w.get("used_percent")).unwrap_or(0.0) >= 100.0);
    let longest_pct = windows.first().and_then(|w| num(w.get("used_percent")));
    let state = if exhausted { "exhausted" } else if longest_pct.is_some_and(|p| p >= ceiling) { "near" } else { "ok" };
    Some(json!({"account_id": keep("account_id"), "user_id": keep("user_id"), "email": email,
               "plan": plan, "tier": keep("tier"), "file": keep("file"), "state": state,
               "status": if exhausted { "blocked" } else { "allowed" }, "allowed": allowed,
               "reached_type": reached, "note": null, "windows": windows, "binding": binding,
               "longest_pct": longest_pct, "reset_credits": balance}))
}

fn longest_window(windows: Option<&Value>) -> Option<&Value> {
    let best = windows?.as_array()?.iter().filter(|w| w.is_object())
        .max_by(|a, b| num(a.get("seconds")).unwrap_or(0.0).total_cmp(&num(b.get("seconds")).unwrap_or(0.0)))?;
    num(best.get("used_percent")).map(|_| best)
}

// -- incremental history & proxy-usage folds ---------------------------------------------------------

type FileKey = (u64, u64, u64, i64, i64);

fn file_key(meta: &std::fs::Metadata) -> FileKey {
    (meta.dev(), meta.ino(), meta.size(), meta.mtime(), meta.mtime_nsec())
}

#[derive(Default)]
struct HistoryFold {
    key: Option<FileKey>,
    tail: Vec<u8>,
    rows: Vec<Value>,
}

impl HistoryFold {
    fn read(&mut self, path: &Path, now: f64, span_s: f64) -> Result<Vec<Value>, String> {
        let mut file = match open_no_follow(path, OpenOptions::new().read(true), true) {
            Ok(f) => f,
            Err(e) if e.kind() == ErrorKind::NotFound => { *self = Self::default(); return Ok(Vec::new()); }
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        let meta = file.metadata().map_err(|e| format!("{}: {e}", path.display()))?;
        let key = file_key(&meta);
        let reset = self.key.is_none_or(|old| (key.0, key.1) != (old.0, old.1) || key.2 < old.2 || (key.2 == old.2 && key != old));
        let (start, mut raw) = if reset { self.rows.clear(); (0u64, Vec::new()) }
            else { (self.key.map_or(0, |k| k.2), std::mem::take(&mut self.tail)) };
        file.seek(SeekFrom::Start(start)).map_err(|e| format!("{}: {e}", path.display()))?;
        let mut reader = BufReader::with_capacity(256 << 10, Read::by_ref(&mut file).take(key.2.saturating_sub(start)));
        loop {
            match reader.read_until(b'\n', &mut raw) {
                Ok(0) => break,
                Ok(_) if !raw.ends_with(b"\n") => break,
                Ok(_) => {
                    if let Ok(row) = decode::<Value>(&raw[..raw.len() - 1]) {
                        if row["v"].as_i64() == Some(V) && num(row.get("ts")).is_some() { self.rows.push(row); }
                    }
                    raw.clear();
                }
                Err(e) => return Err(format!("{}: {e}", path.display())),
            }
        }
        (self.tail, self.key) = (raw, Some(key));
        self.rows.retain(|r| num(r.get("ts")).is_some_and(|t| t >= now - span_s));
        let mut kept: Vec<Value> = self.rows.iter().filter(|r| num(r.get("ts")).is_some_and(|t| t <= now + 1.0)).cloned().collect();
        kept.sort_by(|a, b| num(a.get("ts")).unwrap_or(0.0).total_cmp(&num(b.get("ts")).unwrap_or(0.0)));
        Ok(kept)
    }
}

type BucketKey = (String, String, String);
type BucketTokens = BTreeMap<BucketKey, f64>;
type BucketFails = BTreeMap<BucketKey, (u64, f64, f64)>;

#[derive(Default)]
struct UsageState {
    key: FileKey,
    bucket_s: i64,
    floor: f64,
    buckets: BTreeMap<i64, (u64, BucketTokens)>,
    fail: BTreeMap<i64, (u64, BucketFails)>,
}

#[derive(Default)]
struct UsageFold {
    slot: Option<(LedgerCursor, UsageState)>,
}

struct PaceGuard;
impl Drop for PaceGuard {
    fn drop(&mut self) { pace_this_thread(0.0); }
}

fn ts_of_line(raw: &[u8]) -> Option<f64> { decode::<Value>(raw).ok().and_then(|r| num(r.get("ts"))) }
fn tok_count(v: Option<&Value>) -> f64 { num(v).unwrap_or(0.0).trunc().max(0.0) }

fn event_tokens(ev: &Value) -> (f64, f64) {
    let Some(tb) = ev.get("token_breakdown").and_then(Value::as_object) else { return (0.0, 0.0) };
    let inp = tb.get("input").and_then(Value::as_object).map_or(0.0, |io| {
        let subset = ev.get("base_url").and_then(Value::as_str).is_some_and(|u| u.contains("morphllm.com"));
        let indep = ev.get("token_accounting").and_then(Value::as_str).is_none_or(|s| s == "independent");
        tok_count(io.get(if subset && indep { "uncached_tokens" } else { "total_tokens" }))
    });
    let out = tb.get("output").and_then(Value::as_object).map_or(0.0, |o| tok_count(o.get("total_tokens")));
    (inp, out)
}

impl UsageState {
    fn rewritten(&self, key: FileKey) -> bool {
        // A same-size edit between ledger_resume's head and tail hashes was not an append.
        // An inode change, on the other hand, may be a receipted trim.
        let old = self.key;
        (old.0, old.1, old.2) == (key.0, key.1, key.2) && old != key
    }

    fn cutoff(floor: f64, bucket_s: i64) -> i64 {
        (floor.floor() as i64).saturating_sub(bucket_s)
    }

    fn prune(&mut self, floor: f64) {
        let cutoff = Self::cutoff(floor, self.bucket_s);
        self.buckets.retain(|&b, _| b >= cutoff);
        self.fail.retain(|&b, _| b >= cutoff);
        self.floor = floor;
    }

    fn fold_line(&mut self, offset: u64, line: &str) {
        if !line.contains("request") { return; }
        let Ok(ev) = decode::<Value>(line.as_bytes()) else { return };
        let at = num(ev.get("at")).or_else(|| num(ev.get("ts"))).filter(|t| *t > 0.0);
        if let (Some(at), true) = (at, ev["kind"].as_str() == Some("request") && ev["v"].as_i64() == Some(V)) {
            let bstart = (at.floor() as i64).div_euclid(self.bucket_s).saturating_mul(self.bucket_s);
            if bstart < Self::cutoff(self.floor, self.bucket_s) { return; }
            let k = (ev["family"].as_str().unwrap_or_default().to_owned(),
                     ev["source"].as_str().unwrap_or_default().trim().to_lowercase(),
                     non_empty_str(ev.get("seat")).unwrap_or_else(|| "?".to_owned()));
            let (inp, out) = event_tokens(&ev);
            let slot = self.buckets.entry(bstart).or_insert_with(|| (offset, BTreeMap::new()));
            slot.0 = slot.0.min(offset);
            *slot.1.entry(k.clone()).or_insert(0.0) += inp + out;
            if truthy_opt(ev.get("failed")) {
                let fslot = self.fail.entry(bstart).or_insert_with(|| (offset, BTreeMap::new()));
                fslot.0 = fslot.0.min(offset);
                let entry = fslot.1.entry(k).or_insert((0, 0.0, 0.0));
                entry.0 = entry.0.saturating_add(1);
                entry.1 += inp + out;
                entry.2 += inp;
            }
        }
    }
}

impl Checkpoint for UsageState {
    const KIND: &'static str = USAGE_CKPT_NAME;

    fn save(&self) -> Value {
        let buckets: Vec<Value> = self.buckets.iter().map(|(&b, (off, rows))| {
            let entries: Vec<Value> = rows.iter().map(|((fam, src, seat), &tok)| {
                json!([fam, src, seat, bits_json(tok)])
            }).collect();
            json!([b, off, entries])
        }).collect();
        let fail: Vec<Value> = self.fail.iter().map(|(&b, (off, rows))| {
            let entries: Vec<Value> = rows.iter().map(|((fam, src, seat), &(n, tok, inp))| {
                json!([fam, src, seat, n, bits_json(tok), bits_json(inp)])
            }).collect();
            json!([b, off, entries])
        }).collect();
        json!({"key": self.key, "bucket_s": self.bucket_s, "floor": bits_json(self.floor), "buckets": buckets, "fail": fail})
    }

    fn load(doc: &Value) -> Option<Self> {
        let o = doc.as_object()?;
        let key = serde_json::from_value(o.get("key")?.clone()).ok()?;
        let bucket_s = o.get("bucket_s")?.as_i64().filter(|&b| b >= 1)?;
        let floor = bits_of(o.get("floor")?).filter(|f| f.is_finite())?;
        let mut buckets = BTreeMap::new();
        for item in o.get("buckets")?.as_array()? {
            let a = item.as_array()?;
            let mut rows = BTreeMap::new();
            for r in a.get(2)?.as_array()? {
                let r = r.as_array()?;
                let tok = bits_of(r.get(3)?).filter(|f| f.is_finite())?;
                rows.insert((r.first()?.as_str()?.to_owned(), r.get(1)?.as_str()?.to_owned(), r.get(2)?.as_str()?.to_owned()), tok);
            }
            buckets.insert(a.first()?.as_i64()?, (a.get(1)?.as_u64()?, rows));
        }
        let mut fail = BTreeMap::new();
        for item in o.get("fail")?.as_array()? {
            let a = item.as_array()?;
            let mut rows = BTreeMap::new();
            for r in a.get(2)?.as_array()? {
                let r = r.as_array()?;
                let tok = bits_of(r.get(4)?).filter(|f| f.is_finite())?;
                let inp = bits_of(r.get(5)?).filter(|f| f.is_finite())?;
                rows.insert((r.first()?.as_str()?.to_owned(), r.get(1)?.as_str()?.to_owned(), r.get(2)?.as_str()?.to_owned()), (r.get(3)?.as_u64()?, tok, inp));
            }
            fail.insert(a.first()?.as_i64()?, (a.get(1)?.as_u64()?, rows));
        }
        Some(Self { key, bucket_s, floor, buckets, fail })
    }

    fn rebase(&mut self, dropped: u64) -> bool {
        if self.buckets.values().any(|(o, _)| *o < dropped)
            || self.fail.values().any(|(o, _)| *o < dropped)
        {
            return false;
        }
        for (o, _) in self.buckets.values_mut() { *o -= dropped; }
        for (o, _) in self.fail.values_mut() { *o -= dropped; }
        true
    }
}

impl UsageFold {
    fn read(&mut self, path: &Path, now: f64, bucket_s: i64, retain_s: f64, slack_s: f64, pace_mb_s: f64) -> Result<u64, String> {
        let bucket_s = bucket_s.max(1);
        let since = now - retain_s;
        let ckpt = checkpoint_path(path, USAGE_CKPT_NAME);
        let segs = ledger_resume::segments(path).map_err(|e| {
            self.slot = None;
            format!("{}: {e}", path.display())
        })?;
        let Some(active) = segs.last() else {
            self.slot = None;
            return Err(format!("{}: No such file or directory", path.display()));
        };
        let meta = std::fs::symlink_metadata(&active.path).map_err(|e| {
            self.slot = None;
            format!("{}: {e}", active.path.display())
        })?;
        let key = file_key(&meta);
        if self.slot.is_none() {
            self.slot = ledger_resume::load(&ckpt);
        }
        if let Some((_, f)) = self.slot.as_mut() {
            if f.rewritten(key) || f.bucket_s != bucket_s || !since.is_finite() || !f.floor.is_finite() || since < f.floor {
                self.slot = None;
            } else {
                f.prune(since);
            }
        }
        pace_this_thread(pace_mb_s);
        let _pace = PaceGuard;
        let seek_at = since - slack_s;
        fold_kept_since(
            path,
            &ckpt,
            &mut self.slot,
            window_start_with(seek_at, ts_of_line),
            || UsageState { key, bucket_s, floor: since, ..UsageState::default() },
            |f, off, line| f.fold_line(off, line),
            |f| { f.key = key; f.prune(since); },
        ).map_err(|e| format!("{}: {e}", path.display()))
    }

    /// The requests this fold counted of `family`, seat by seat, over the hours the loop test reads (looptest.rs).
    fn spent(&self, family: &str, now: f64) -> Option<crate::looptest::Spent> {
        let (_, state) = self.slot.as_ref()?;
        let from = (now - crate::looptest::TRAIL_S).max(state.floor);
        let slots = state.buckets.range(from.floor() as i64..).flat_map(|(at, (_, rows))| {
            rows.iter().filter(|(k, _)| k.0 == family).map(|(k, n)| (*at as f64, state.bucket_s as f64, k.2.clone(), *n))
        }).collect();
        Some(crate::looptest::Spent { from, upto: now, slots })
    }

    fn view<'a>(&'a self, family: Option<&'a str>, drop_accounts: &'a BTreeSet<String>) -> LedgerView<'a> {
        LedgerView { state: self.slot.as_ref().map(|(_, s)| s), family, drop_accounts }
    }
}

struct LedgerView<'a> {
    state: Option<&'a UsageState>,
    family: Option<&'a str>,
    drop_accounts: &'a BTreeSet<String>,
}

impl<'a> LedgerView<'a> {
    fn keep(&self, k: &BucketKey) -> bool { self.family.is_none_or(|f| k.0 == f) && !self.drop_accounts.contains(&k.1) }

    fn bucket_starts(&self, t0: f64, t1: f64) -> impl Iterator<Item = i64> + '_ {
        let bs = self.state.map_or(0, |s| s.bucket_s);
        let valid = bs > 0 && t0.is_finite() && t1.is_finite();
        let (lo, hi) = if valid { ((t0.floor() as i64).saturating_sub(bs), t1.floor() as i64) } else { (1, 0) };
        (valid && lo <= hi).then(|| self.state.map(|s| s.buckets.range(lo..=hi))).flatten().into_iter().flatten()
            .filter(move |(&s, _)| (s.saturating_add(bs) as f64) > t0).map(|(&s, _)| s)
    }

    fn rows(&self, t0: f64, t1: f64) -> impl Iterator<Item = (&'a BucketKey, f64)> + '_ {
        self.bucket_starts(t0, t1).filter_map(move |s| self.state?.buckets.get(&s))
            .flat_map(|(_, m)| m.iter()).filter(move |(k, _)| self.keep(k)).map(|(k, &n)| (k, n))
    }

    fn fail_rows(&self, t0: f64, t1: f64) -> impl Iterator<Item = (&'a BucketKey, (u64, f64, f64))> + '_ {
        self.bucket_starts(t0, t1).filter_map(move |s| self.state?.fail.get(&s))
            .flat_map(|(_, m)| m.iter()).filter(move |(k, _)| self.keep(k)).map(|(k, &v)| (k, v))
    }

    fn on(&self, label: &str, t0: f64, t1: f64) -> f64 {
        let want = label.trim().to_lowercase();
        if !want.contains('@') { return 0.0; }
        self.rows(t0, t1).filter(|(k, _)| k.1 == want).map(|(_, n)| n).sum()
    }

    fn on_failed(&self, label: &str, t0: f64, t1: f64) -> (u64, f64) {
        let want = label.trim().to_lowercase();
        if want.is_empty() { return (0, 0.0); }
        self.fail_rows(t0, t1).filter(|(k, _)| k.1 == want).fold((0, 0.0), |(c, t), (_, (n, tok, _))| (c.saturating_add(n), t + tok))
    }

    fn per_hour(&self, t0: f64, t1: f64) -> Option<f64> {
        let span = (t1 - t0) / HOUR;
        (span > 0.0).then(|| self.rows(t0, t1).map(|(_, n)| n).sum::<f64>() / span)
    }

    fn seats(&self, t0: f64, t1: f64, top: usize, min_share: f64) -> Vec<Value> {
        let mut by: BTreeMap<&str, f64> = BTreeMap::new();
        for (k, n) in self.rows(t0, t1) { *by.entry(k.2.as_str()).or_insert(0.0) += n; }
        let total: f64 = by.values().sum();
        if total <= 0.0 { return Vec::new(); }
        let mut ranked: Vec<(&str, f64)> = by.into_iter().collect();
        ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(b.0)));
        ranked.into_iter().filter(|(_, n)| *n / total >= min_share).take(top)
            .map(|(seat, n)| json!([seat, round(n / total, 3)])).collect()
    }

    fn burn(&self, t0: f64, t1: f64) -> BTreeMap<String, BTreeMap<String, f64>> {
        let mut out: BTreeMap<String, BTreeMap<String, f64>> = BTreeMap::new();
        for (k, n) in self.rows(t0, t1) { *out.entry(k.0.clone()).or_default().entry(k.2.clone()).or_insert(0.0) += n; }
        out
    }

    fn failed(&self, t0: f64, t1: f64) -> BTreeMap<String, BTreeMap<String, Value>> {
        let spent = self.burn(t0, t1);
        let mut tail: BTreeMap<String, BTreeMap<String, (u64, f64, f64)>> = BTreeMap::new();
        for (k, (n, tok, inp)) in self.fail_rows(t0, t1) {
            let slot = tail.entry(k.0.clone()).or_default().entry(k.2.clone()).or_insert((0, 0.0, 0.0));
            slot.0 = slot.0.saturating_add(n);
            slot.1 += tok;
            slot.2 += inp;
        }
        let mut out: BTreeMap<String, BTreeMap<String, Value>> = BTreeMap::new();
        for (fam, seats) in tail {
            for (seat, (n, tok, inp)) in seats {
                let total = spent.get(&fam).and_then(|s| s.get(&seat)).copied().unwrap_or(0.0);
                out.entry(fam.clone()).or_default().insert(seat, json!({"n": n, "tokens": tok, "input": inp,
                    "share": (total > 0.0).then(|| round(tok / total, 4))}));
            }
        }
        out
    }
}

// -- runway & seat-burn valuation --------------------------------------------------------------------

fn fmt_tokens(n: Option<f64>) -> String {
    match n {
        None => "?".into(),
        Some(v) if v >= 1e9 => format!("{:.1}B", v / 1e9),
        Some(v) if v >= 1e6 => format!("{:.0}M", v / 1e6),
        Some(v) => format!("{:.0}k", v / 1e3),
    }
}

fn fmt_commas(n: i64) -> String {
    let s = n.unsigned_abs().to_string();
    let bytes = s.as_bytes();
    let mut out = if n < 0 { "-".to_owned() } else { String::new() };
    for (i, &b) in bytes.iter().enumerate() {
        if i > 0 && (bytes.len() - i).is_multiple_of(3) { out.push(','); }
        out.push(b as char);
    }
    out
}

fn fmt_worth(tokens: Option<f64>, rate: Option<f64>) -> String {
    let Some(t) = tokens else { return "an unknown amount".to_owned() };
    match rate.filter(|r| *r > 0.0) {
        Some(r) => format!("~{}", fmt_hours(Some(t / r))),
        None => format!("~{} tokens", fmt_tokens(Some(t))),
    }
}

fn fmt_owner_weekday(zone: &Zone, at: f64) -> &'static str {
    const NAMES: [&str; 7] = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];
    let t = at.floor() as i64;
    NAMES[(t.saturating_add(zone.offset_at(t)).div_euclid(86_400) + 4).rem_euclid(7) as usize]
}

fn fmt_owner_short(zone: &Zone, at: f64) -> String {
    const ABBR: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    let t = at.floor() as i64;
    let local = t.saturating_add(zone.offset_at(t));
    let (days, rem) = (local.div_euclid(86_400), local.rem_euclid(86_400));
    let (_, m, d) = civil_from_days(days);
    format!("{} {m:02}-{d:02} {:02}:{:02} {}", ABBR[(days + 4).rem_euclid(7) as usize], rem / 3600, (rem % 3600) / 60, zone.abbr_at(t))
}

fn plan_valid_at(rec: &Value, at: f64) -> bool {
    let st = rec["effective_plan"]["state"].as_str().unwrap_or_default();
    !matches!(st, "unknown" | "excluded") && rec["plan_proven"] != false && num(rec["effective_plan"].get("confidence_until")).is_none_or(|e| at < e)
}

fn plan_reason(row: &Value) -> String {
    if row["plan_proven"] != true { return "canonical member unproven".to_owned(); }
    non_empty_str(row["effective_plan"].get("why")).unwrap_or_else(|| "account class UNKNOWN".to_owned())
}

fn codex_points(series: &[(f64, Value)], label: &str) -> Vec<Point> {
    series.iter().filter_map(|(ts, entry)| {
        let w = entry["windows"].as_array()?.iter().find(|w| w["label"].as_str() == Some(label))?;
        Some((*ts, num(w.get("used_percent"))?, num(w.get("reset_at"))))
    }).collect()
}

fn bind_row(row: &Value, policies: &Result<(), String>, now: f64) -> Value {
    let files: Vec<String> = row["files"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect();
    let plan = account_plan(row, "plan");
    let (member, proven) = credhomes::pool_member_key(&PoolMemberInput {
        account_id: row["account_id"].as_str(), user_id: row["user_id"].as_str(), plan: plan.as_deref(),
        file: row["file"].as_str(), files: &files,
    });
    bind_plan(row, member.map_or(Value::Null, |m| json!(format!("{FAMILY}:{m}"))), proven, policies, now, json!({"class": plan}))
}

fn runway_account(
    pace_cfg: &PaceCfg, (weight_min_delta, carry_max_s): (f64, f64), entry: &Value, series: &[(f64, Value)],
    ledger: Option<&LedgerView<'_>>, now: f64, policies: &Result<(), String>,
) -> Value {
    let (label, member, proven) = (entry["label"].as_str().unwrap_or_default(), entry["member"].as_str().unwrap_or_default(), entry["proven"] == true);
    let plan = account_plan(entry, "plan");
    let bound = bind_plan(&json!({}), json!(format!("{FAMILY}:{member}")), proven, policies, now, json!({"class": plan}));
    let balance = held_balance(entry.get("reset_credits"));
    let reached = non_empty_str(entry.get("reached_type"));
    let mut rec = json!({
        "account": if label.is_empty() { "?".to_owned() } else { mask_identity(label) },
        // The login's one-way digest (label_of: the email, else the short account id, else the file): the name an
        // owner writes in capacity.promised_resets, hashed the same way by the pool's member_logins; the raw login
        // is private and is never published.
        "login_digest": if label.is_empty() { Value::Null } else { json!(credhomes::login_digest(label)) },
        "effective_plan": bound["effective_plan"], "plan_member": bound["plan_member"], "plan_proven": proven,
        "member": member, "proven": proven, "plan": plan, "state": "unread", "why": null, "window": null,
        "used_pct": null, "pct_per_hour": null, "pace_window": pace_cfg.dry_window.0, "points": 0, "reset_at": null,
        "hours_to_reset": null, "hours_to_wall": null, "walls_before_reset": null, "strand_pct": null,
        "tokens_per_pct": null, "weight_source": null,
        "credits_held": balance.as_ref().and_then(|b| b.get("available")).cloned().unwrap_or(Value::Null),
        "bonus_held": balance.as_ref().and_then(|b| b.get("bonus")).cloned().unwrap_or(Value::Null),
        "reached_type": reached, "wall_kind": wall_kind(reached.as_deref()),
    });
    if entry["source"].as_str() == Some(PANE) {
        rec["source"] = json!(PANE);
        rec["size_why"] = json!(PANE_UNSIZED);
    }
    let Some(newest) = longest_window(entry.get("windows")) else {
        let why_part = non_empty_str(entry.get("why")).or_else(|| non_empty_str(entry.get("state"))).unwrap_or_else(|| "no window".to_owned());
        rec["why"] = json!(format!("the newest pass could not read this account ({why_part})"));
        return rec;
    };
    let (wlabel, used, reset) = (newest["label"].as_str().unwrap_or_default(), num(newest.get("used_percent")).unwrap_or(0.0), num(newest.get("reset_at")));
    rec["window"] = json!(wlabel);
    rec["used_pct"] = json!(used);
    rec["reset_at"] = json!(reset);
    rec["hours_to_reset"] = json!(reset.map(|r| ((r - now) / HOUR).max(0.0)));
    let epoch_series: Vec<(f64, Value)> = if rec["effective_plan"]["state"] == "active" {
        series.iter().filter(|(at, row)| row["plan_epoch"] == rec["effective_plan"]["epoch"]
            && num(rec["effective_plan"].get("effective_from")).is_none_or(|f| *at >= f)).cloned().collect()
    } else { series.to_vec() };
    let points = codex_points(&epoch_series, wlabel);
    let breaks = crate::modes::multiplier_ends(
        &pace_cfg.settings, "codex", Some(member), Some(label), rec["login_digest"].as_str(),
    );
    let (rate, rate_why) = window_rate(pace_cfg, &points, now, &breaks);
    rec["points"] = json!(points.len());
    match rate {
        None => rec["why"] = json!(format!("no {} pace: {}", pace_cfg.dry_window.0, rate_why.unwrap_or_default())),
        Some(r) => rec["pct_per_hour"] = json!(round(r, 3)),
    }
    let walled = used >= 100.0;
    rec["state"] = json!(if walled { "walled" } else if rate.is_some() { "measured" } else { "unknown" });
    if walled {
        rec["hours_to_wall"] = json!(0.0);
        rec["strand_pct"] = json!(0.0);
        rec["walls_before_reset"] = json!(reset.is_some());
    } else if let Some(r) = rate {
        let hours = (r > 0.0).then(|| (100.0 - used).max(0.0) / r);
        let ahead = reset.filter(|t| *t > now).map(|t| (t - now) / HOUR);
        rec["hours_to_wall"] = json!(hours.map(|h| round(h, 2)));
        rec["walls_before_reset"] = json!(ahead.map(|ah| hours.is_some_and(|h| h < ah)));
        rec["strand_pct"] = json!(ahead.map(|ah| round((100.0 - used - r.max(0.0) * ah).max(0.0), 1)));
    }
    if !plan_actionable(&bound, now) {
        let pfx = if rec["effective_plan"]["state"] == "excluded" { "plan capacity excluded: " } else { "plan capacity UNKNOWN: " };
        rec["why"] = json!(format!("{pfx}{}", plan_reason(&bound)));
        return rec;
    }
    let cal_series: Vec<(f64, Value)> = series.iter().filter(|(at, row)| row["plan_epoch"] == rec["effective_plan"]["epoch"]
        && num(rec["effective_plan"].get("effective_from")).is_none_or(|f| *at >= f)).cloned().collect();
    // A reset ends the segment, so the week's first readings move under weight_min_delta and measure nothing; the member's last
    // measured weight is carried across the reset (same plan epoch only, at most carry_max_s old) until its new segment measures it.
    let cal_points = codex_points(&cal_series, wlabel);
    let mut seg = segment(pace_cfg, &cal_points);
    let mut before = cal_points.len() - seg.len();
    if let Some(lg) = ledger {
        loop {
            if let (Some(first), Some(last)) = (seg.first(), seg.last()) {
                let carried = before + seg.len() < cal_points.len();
                if carried && now - last.0 > carry_max_s { break; }
                let (delta, spent) = (last.1 - first.1, lg.on(label, first.0, last.0));
                if delta >= weight_min_delta && spent > 0.0 {
                    rec["tokens_per_pct"] = json!(spent / delta);
                    rec["weight_source"] = json!(if carried { "carried" } else { "measured" });
                    if carried { rec["weight_carried_age_s"] = json!(round(now - last.0, 0)); }
                    let (failed_n, failed_tokens) = lg.on_failed(label, first.0, last.0);
                    if failed_n > 0 {
                        rec["tokens_per_pct_kept"] = json!((spent - failed_tokens) / delta);
                        rec["failed_share_of_spend"] = json!(round(failed_tokens / spent, 4));
                    }
                    break;
                }
            }
            if before == 0 || carry_max_s <= 0.0 { break; }
            seg = segment(pace_cfg, &cal_points[..before]);
            before -= seg.len();
        }
    }
    rec
}

/// A weight this account's own spend measured: this epoch's segment, or the last one carried across a reset.
pub(crate) fn own_weight(a: &Value) -> bool { matches!(a["weight_source"].as_str(), Some("measured" | "carried")) }

fn borrow_weights(accounts: &mut [Value], now: f64) {
    let mut by_plan: BTreeMap<String, Vec<f64>> = BTreeMap::new();
    for a in accounts.iter() {
        if let (Some(plan), Some(tpp)) = (a["plan"].as_str(), num(a.get("tokens_per_pct"))) {
            if a["weight_source"] == "measured" && plan_actionable(a, now) && a["effective_plan"]["state"].as_str().unwrap_or("baseline") == "baseline" {
                by_plan.entry(plan.to_owned()).or_default().push(tpp);
            }
        }
    }
    for v in by_plan.values_mut() { v.sort_by(f64::total_cmp); }
    for a in accounts.iter_mut() {
        if num(a.get("tokens_per_pct")).is_none() && a["state"] != "unread" && plan_actionable(a, now)
            && a["effective_plan"]["state"].as_str().unwrap_or("baseline") == "baseline"
        {
            if let Some(mates) = a["plan"].as_str().and_then(|p| by_plan.get(p)).filter(|m| !m.is_empty()) {
                a["tokens_per_pct"] = json!(mates[mates.len() / 2]);
                a["weight_source"] = json!("same-plan");
            }
        }
    }
}

fn pool_walk(pace_cfg: &PaceCfg, accounts: &[Value], rate: Option<f64>, now: f64, credit: f64) -> (Value, Vec<(Value, &'static str)>, f64) {
    let mut rows: Vec<WalkRow> = Vec::new();
    let mut sizes: BTreeMap<String, f64> = BTreeMap::new();
    let mut left: Vec<(Value, &'static str)> = Vec::new();
    let mut supply = 0.0;
    for a in accounts {
        let label = a["account"].as_str().unwrap_or("?");
        let key = non_empty_str(a.get("member")).unwrap_or_else(|| label.to_owned());
        let (weight, used) = (num(a.get("tokens_per_pct")).filter(|w| *w > 0.0), num(a.get("used_pct")));
        if pool_member(pace_cfg, a).is_none() { left.push((a.clone(), "original account class unread")); }
        else if a["proven"] != true { left.push((a.clone(), "member not proven")); }
        else if a["state"] == "unread" { left.push((a.clone(), "unread")); }
        else if used.is_some_and(|u| u < 100.0) && weight.is_none() { left.push((a.clone(), "no tokens-per-percent weight")); }
        else if let (Some(u), Some(w)) = (used, weight) {
            if u >= 100.0 {
                let Some(reset) = num(a.get("reset_at")).filter(|r| *r > now && plan_valid_at(a, *r) && plan_actionable(a, now)) else { continue };
                rows.push((json!({"key": key, "label": label}), json!({"used_pct": 100.0, "reset_at": reset, "banked": null})));
                sizes.insert(key, w);
            } else {
                rows.push((json!({"key": key, "label": label}), json!({"used_pct": u, "reset_at": num(a.get("reset_at")), "banked": null})));
                sizes.insert(key, w);
                supply += (100.0 - u) * w;
            }
        }
    }
    let gap_names: Vec<String> = left.iter().map(|(a, _)| a["account"].as_str().unwrap_or("?").to_owned()).collect();
    (forecast(&rows, &sizes, rate, now, pace_cfg.window_h(FAMILY), 0.0, credit, None, None, &[], &gap_names), left, supply)
}

fn dry_hours(walk: &Value, now: f64) -> Option<f64> {
    (walk["known"] == true).then(|| num(walk.get("dry_at")).map(|dry| round((dry - now).max(0.0) / HOUR, 2))).flatten()
}

fn credit_usable(a: &Value) -> (Option<bool>, Option<String>) {
    if a["proven"] != true { return (None, Some("not counted: its member is not proven, so it may be a sibling's credit read twice".into())); }
    let kind = a["wall_kind"].as_str();
    if kind == Some(WALL_UNRECOGNISED) { return (None, Some(format!("value unknown: the vendor calls its wall {:?}, which fleet does not recognise", a["reached_type"]))); }
    if kind.is_none() && num(a.get("used_pct")).unwrap_or(0.0) >= 100.0 {
        return (None, Some("value unknown: its week is spent and the vendor names no reason, so a reset may not lift it".into()));
    }
    (Some(true), None)
}

fn build_credits(pace_cfg: &PaceCfg, zone: &Zone, accounts: &[Value], fleet: &Value, now: f64) -> Value {
    let (bonus_weight, rate, horizon, horizon_h) = (
        pace_cfg.bonus_calibration, num(fleet.get("tokens_per_hour")).filter(|r| *r > 0.0),
        num(fleet.get("horizon_at")), num(fleet.get("horizon_h")),
    );
    let hname = match (fleet["horizon_kind"].as_str(), horizon) {
        (Some("pro-reset"), Some(at)) => format!("{}'s reset", fmt_owner_weekday(zone, at)),
        _ => "the horizon".to_owned(),
    };
    let (mut per, mut unread, mut unread_plans, mut bonus_unread, mut bonus_unread_plans, mut unknown) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new(), 0usize);
    for a in accounts {
        let authority = plan_actionable(a, now) && pool_member(pace_cfg, a) == Some(true);
        let acct = a["account"].as_str().unwrap_or("?");
        match non_neg_int(a.get("bonus_held")) {
            None => { bonus_unread.push(json!(acct)); bonus_unread_plans.push(a["plan"].clone()); unknown += 1; }
            Some(bonus) if bonus > 0 => {
                let value = (bonus_weight > 0.0 && authority).then_some((bonus as f64) * bonus_weight);
                if value.is_none() { unknown += 1; }
                let tail = value.map_or_else(
                    || "the vendor applies them to usage itself, and no worth of them in tokens is measured".to_owned(),
                    |v| format!("configured calibration {bonus_weight:.0} tokens/credit, {}", fmt_worth(Some(v), rate)),
                );
                per.push(json!({"account": acct, "plan": a["plan"], "kind": "bonus", "proven": a["proven"], "actionable": authority,
                    "usable": value.map(|_| true), "week_tokens": null, "value_tokens": value, "worth_h": value.zip(rate).map(|(v, r)| v / r),
                    "bonus": bonus, "why": format!("{} bonus credits held: {tail}", fmt_commas(bonus))}));
            }
            _ => {}
        }
        let Some(held) = non_neg_int(a.get("credits_held")) else {
            unread.push(json!(acct)); unread_plans.push(a["plan"].clone()); unknown += 1; continue;
        };
        if held <= 0 { continue; }
        let tpp = num(a.get("tokens_per_pct")).filter(|t| *t > 0.0);
        let week = (authority && own_weight(a)).then_some(tpp).flatten().map(|t| 100.0 * t);
        let (usable, uwhy) = if authority { credit_usable(a) } else { (None, Some(format!("value unknown: {}", plan_reason(a)))) };
        let first_h = if a["state"] == "walled" { Some(0.0) }
            else { week.zip(rate).zip(num(a.get("used_pct"))).zip(tpp).map(|(((_, r), u), t)| (100.0 - u) * t / r) };
        let (kind, value, why) = if !authority {
            ("unknown", None, format!("value unknown: {}", plan_reason(a)))
        } else if usable.is_none() {
            ("unknown", None, uwhy.unwrap_or_default())
        } else if let Some(wk) = week {
            if let (Some(hor), Some(_)) = (horizon, first_h) {
                let disp = if num(a.get("reset_at")).is_some_and(|r| r <= hor || same_reset(pace_cfg, Some(r), Some(hor))) {
                    "; redeeming displaces its natural refill"
                } else { "" };
                ("counted", Some(wk), format!("counted: spent once its account is empty it adds {} before {hname}{disp}", fmt_worth(Some(wk), rate)))
            } else if horizon.is_none() { ("unknown", None, "value before a horizon unknown: no pool reset is known".to_owned()) }
            else { ("unknown", None, "value before a horizon unknown: its redemption time is unread".to_owned()) }
        } else {
            ("unknown", None, "value unknown: its account has no tokens-per-percent weight of its own measured, so its week is not known in tokens; a same-plan estimate cannot value a credit".to_owned())
        };
        let worth_h = week.zip(rate).map(|(wk, r)| round(wk / r, 2));
        let capped = held.min(MAX_CREDITS_PER_ACCOUNT);
        if held > MAX_CREDITS_PER_ACCOUNT { unknown += 1; }
        for n in 0..capped {
            let (mut ik, mut iv, mut iw) = (kind, value, why.clone());
            if let (Some(_), Some(hh)) = (iv.filter(|v| *v > 0.0), horizon_h) {
                if n > 0 && worth_h.is_none() {
                    (ik, iv) = ("unknown", None);
                    iw = format!("value unknown: credit {} cannot be placed before the horizon without a measured fleet burn rate", n + 1);
                } else if let Some(fh) = first_h {
                    let redeem_h = fh + if n > 0 { (n as f64) * week.unwrap_or(0.0) / rate.unwrap_or(1.0) } else { 0.0 };
                    if redeem_h >= hh {
                        (ik, iv) = ("after-horizon", Some(0.0));
                        iw = format!("not counted: credit {} cannot be redeemed until ~{}, after the {} horizon", n + 1, fmt_hours(Some(redeem_h)), fmt_hours(Some(hh)));
                    }
                }
            }
            if iv.is_none() { unknown += 1; }
            per.push(json!({"account": acct, "plan": a["plan"], "kind": ik, "proven": a["proven"], "actionable": authority,
                "usable": usable, "week_tokens": week, "value_tokens": iv, "worth_h": worth_h, "why": iw}));
        }
    }
    let value_tokens: f64 = per.iter().filter_map(|p| num(p.get("value_tokens"))).sum();
    let supply = num(fleet.get("supply_tokens"));
    json!({
        "bonus_tokens_per_credit": bonus_weight, "held": per.iter().filter(|p| p["kind"] != "bonus").count(),
        "usable": per.iter().filter(|p| p["usable"] == true && p["kind"] != "bonus").count(),
        "value_tokens": value_tokens, "unknown": unknown,
        "bonus": per.iter().filter(|p| p["kind"] == "bonus").filter_map(|p| p["bonus"].as_i64()).fold(0i64, i64::saturating_add),
        "unread": unread, "unread_plans": unread_plans, "bonus_unread": bonus_unread, "bonus_unread_plans": bonus_unread_plans,
        "runway_h": rate.zip(supply).map(|(r, s)| round((s + value_tokens) / r, 2)), "per": per,
    })
}

fn cap_plan(plan: Option<&str>) -> String {
    let mut chars = plan.filter(|s| !s.is_empty()).unwrap_or("?").chars();
    chars.next().map_or_else(|| "?".to_owned(), |c| format!("{}{}", c.to_uppercase(), chars.as_str().to_lowercase()))
}

type CreditGroup = (String, String, String);

fn credits_text(credits: &Value) -> String {
    let mut groups: BTreeMap<CreditGroup, usize> = BTreeMap::new();
    let mut order: Vec<CreditGroup> = Vec::new();
    for p in credits["per"].as_array().into_iter().flatten() {
        let key = (p["plan"].as_str().unwrap_or_default().to_owned(), p["why"].as_str().unwrap_or_default().to_owned(),
                   p["kind"].as_str().unwrap_or_default().to_owned());
        if !groups.contains_key(&key) { order.push(key.clone()); }
        *groups.entry(key).or_insert(0) += 1;
    }
    let mut out: Vec<String> = order.into_iter().map(|key| {
        let (n, (plan, why, kind)) = (groups[&key], &key);
        let (pl, pname) = (if n == 1 { "" } else { "s" }, cap_plan((!plan.is_empty()).then_some(plan.as_str())));
        if kind == "bonus" { format!("{n} {pname} account{pl} hold{} bonus credits: {why}", if n == 1 { "s" } else { "" }) }
        else { format!("+{n} {pname} reset credit{pl} held{}: {why}", if n == 1 { "" } else { ", each" }) }
    }).collect();
    for (field, what) in [("unread_plans", "reset-credit"), ("bonus_unread_plans", "bonus-credit")] {
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        for p in credits[field].as_array().into_iter().flatten() { *counts.entry(p.as_str().unwrap_or_default().to_owned()).or_insert(0) += 1; }
        for (plan, n) in counts {
            out.push(format!("{what} balance unread on {n} {} account{}", cap_plan((!plan.is_empty()).then_some(plan.as_str())), if n == 1 { "" } else { "s" }));
        }
    }
    out.join(". ")
}

fn spend_by(s: &Settings, user_home: Option<&Path>, now: f64) -> Value {
    let (mut deadlines, mut problems): (Vec<(f64, String)>, BTreeSet<String>) = (Vec::new(), BTreeSet::new());
    let plan = s.text("codexpace.plan_change_at");
    if !plan.is_empty() {
        match UtcTimestamp::parse_rfc3339(plan.trim()).map(UtcTimestamp::as_unix_f64) {
            None => { problems.insert("plan-change horizon UNKNOWN (invalid instant)".into()); }
            Some(at) if at <= now => { problems.insert("plan-change horizon elapsed; refresh the configured plan".into()); }
            Some(at) => deadlines.push((at, "plan change".into())),
        }
    }
    let source = s.text("codexpace.credit_expiry_from");
    if !source.is_empty() {
        let path = user_home.map_or_else(|| PathBuf::from(&source), |h| credhomes::expand_user_root(&source, h));
        let doc = match fleetd_infra::filecache::read_bounded(&path, RECORD_MAX_BYTES) {
            Ok(bytes) => decode::<Value>(&bytes).ok(),
            Err(_) => None,
        };
        match doc.as_ref().and_then(|d| d.get("credits")).and_then(Value::as_array) {
            None => { problems.insert("credit-expiry horizon UNKNOWN (catalog unreadable)".into()); }
            Some(rows) => for row in rows {
                let Some(robj) = row.as_object() else { problems.insert("credit-expiry horizon UNKNOWN (invalid entry)".into()); continue; };
                if !matches!(robj.get("status").and_then(Value::as_str), None | Some("available")) || robj.get("supported") == Some(&Value::Bool(false)) { continue; }
                match robj.get("expires_at").and_then(Value::as_str).and_then(|t| UtcTimestamp::parse_rfc3339(t.trim())).map(UtcTimestamp::as_unix_f64) {
                    None => { problems.insert("credit-expiry horizon UNKNOWN (invalid instant)".into()); }
                    Some(at) if at > now => deadlines.push((at, "credit expiry".into())),
                    Some(_) => {}
                }
            },
        }
    }
    deadlines.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    deadlines.dedup();
    json!({"at": deadlines.first().map(|d| d.0), "kind": deadlines.first().map(|d| d.1.as_str()),
           "deadlines": deadlines.iter().map(|(at, kind)| json!({"at": at, "kind": kind})).collect::<Vec<_>>(),
           "problems": problems.into_iter().collect::<Vec<_>>()})
}

fn deadline_advice(zone: &Zone, record: &Value, credits: &Value) -> String {
    let mut out: Vec<String> = record["deadlines"].as_array().into_iter().flatten()
        .filter_map(|r| Some(format!("spend-by horizon {} ({})", fmt_owner_short(zone, num(r.get("at"))?), r["kind"].as_str()?)))
        .collect();
    out.extend(record["problems"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned));
    let mut text = out.join("; ");
    if num(record.get("at")).is_some() && credits["per"].as_array().into_iter().flatten().any(|p| p["actionable"] == true) {
        text.push_str("; USE IT before expiry/plan change (timing advice, not measured abundance)");
    }
    if text.is_empty() { text } else { format!(". {text}") }
}

fn read_runway(
    s: &Settings, user_home: Option<&Path>, lines: &[Value], usage: Option<&UsageFold>,
    now: f64, policies: &Result<(), String>, pool_policy: &Value,
) -> Value {
    let pace_cfg = PaceCfg::of(s);
    let zone = Zone::load(Path::new(&s.text("clock.zoneinfo_dir")), &s.text("clock.zone")).unwrap_or_else(|_| Zone::utc());
    let (window_h, weight_min_delta, top_seats_s, top_seats, top_seat_min_share, _restore_fraction) = (
        s.number("codexpace.window_h").unwrap_or(6.0).max(0.1), s.number("codexpace.weight_min_delta_pct").unwrap_or(3.0),
        s.number("codexpace.top_seats_s").unwrap_or(10_800.0).max(1.0), s.number("codexpace.top_seats").unwrap_or(3.0).max(0.0) as usize,
        s.number("codexpace.top_seat_min_share").unwrap_or(0.05), s.number("codexpace.restore_fraction").unwrap_or(0.5),
    );
    let carry_max_s = s.number("codexpace.weight_carry_max_age_s").unwrap_or(604_800.0).max(0.0);
    let mut ordered: Vec<&Value> = lines.iter().filter(|l| l.is_object() && num(l.get("ts")).is_some()).collect();
    ordered.sort_by(|a, b| num(a.get("ts")).unwrap_or(0.0).total_cmp(&num(b.get("ts")).unwrap_or(0.0)));
    let mut series: BTreeMap<String, Vec<(f64, Value)>> = BTreeMap::new();
    for line in &ordered {
        let ts = num(line.get("ts")).unwrap_or(0.0);
        for entry in line["accounts"].as_array().into_iter().flatten() {
            if let Some(m) = entry["member"].as_str().filter(|m| !m.is_empty()) {
                series.entry(m.to_owned()).or_default().push((ts, entry.clone()));
            }
        }
    }
    let newest = ordered.last().copied();
    let empty_drop = BTreeSet::new();
    let codex_ledger = usage.map(|u| u.view(Some(FAMILY), &empty_drop));
    let (mut entries, mut order): (BTreeMap<String, Value>, Vec<String>) = (BTreeMap::new(), Vec::new());
    for entry in newest.and_then(|n| n["accounts"].as_array()).into_iter().flatten() {
        if let Some(m) = entry["member"].as_str().filter(|m| !m.is_empty()) {
            if !entries.contains_key(m) { order.push(m.to_owned()); }
            entries.insert(m.to_owned(), entry.clone());
        }
    }
    let empty_s = Vec::new();
    let mut accounts: Vec<Value> = order.iter().filter_map(|m| entries.get(m).map(|e| (m, e)))
        .map(|(m, entry)| runway_account(&pace_cfg, (weight_min_delta, carry_max_s), entry, series.get(m).unwrap_or(&empty_s), codex_ledger.as_ref(), now, policies))
        .collect();
    borrow_weights(&mut accounts, now);

    let unsized_accounts: Vec<Value> = accounts.iter().filter(|a| a["source"] == PANE).cloned().collect();
    let pool: Vec<Value> = accounts.iter().filter(|a| pool_member(&pace_cfg, a) != Some(false) && a["source"] != PANE).cloned().collect();
    let detail_members: BTreeSet<String> = accounts.iter().filter(|a| pool_member(&pace_cfg, a) == Some(false))
        .filter_map(|a| a["member"].as_str().map(str::to_owned)).collect();
    let detail_labels: BTreeSet<String> = entries.values().filter(|e| e["member"].as_str().is_some_and(|m| detail_members.contains(m)))
        .map(|e| e["label"].as_str().unwrap_or_default().trim().to_lowercase()).collect();
    let pool_ledger = usage.map(|u| u.view(Some(FAMILY), &detail_labels));

    let newest_ts = newest.and_then(|n| num(n.get("ts")));
    let mut fleet = json!({
        "state": "unknown", "why": null, "tokens_per_hour": null, "supply_tokens": null, "runway_h": null,
        "supply_runway_h": null, "reset_walk": null, "idle": false, "horizon_at": null, "horizon_h": null,
        "horizon_kind": null, "top_seats": [], "left_out": [], "accounts": pool.len(), "unsized": [],
        "newest_pass_age_s": newest_ts.map(|t| (now - t).round() as i64),
    });
    if newest_ts.is_none() || pool.is_empty() {
        fleet["why"] = json!("no capacity-pool account measured yet; the posting watchdog pass records original account classes");
    } else if let Some(nts) = newest_ts.filter(|t| now - *t > CODEX_GATE_MAX_AGE_S) {
        fleet["why"] = json!(format!("the newest budget pass is {:.1}h old, past the {}h freshness bound", (now - nts) / HOUR, (CODEX_GATE_MAX_AGE_S as i64) / 3600));
    } else if let Some(lg) = pool_ledger {
        let window_s = window_h * HOUR;
        let rate = lg.per_hour(now - window_s, now);
        fleet["tokens_per_hour"] = json!(rate);
        let tail = lg.failed(now - window_s, now);
        fleet["failed_per_hour"] = json!(tail.values().flat_map(|s| s.values()).filter_map(|g| num(g.get("tokens"))).sum::<f64>() / window_h);
        fleet["failed_requests"] = json!(tail.values().flat_map(|s| s.values()).filter_map(|g| g["n"].as_u64()).fold(0u64, u64::saturating_add));
        fleet["top_seats"] = json!(lg.seats(now - top_seats_s, now, top_seats, top_seat_min_share));
        let (walk, left, supply) = pool_walk(&pace_cfg, &pool, rate, now, 0.0);
        fleet["reset_walk"] = walk.clone();
        fleet["supply_tokens"] = json!(supply);
        fleet["left_out"] = json!(left.iter().map(|(a, _)| a["account"].clone()).collect::<Vec<_>>());
        if rate.is_some_and(|r| r > 0.0) { fleet["supply_runway_h"] = json!(dry_hours(&walk, now)); } else { fleet["idle"] = json!(true); }
        let mut resets: Vec<(f64, &str)> = Vec::new();
        for a in pool.iter().filter(|a| pool_member(&pace_cfg, a) == Some(true)) {
            if let Some(r) = num(a.get("reset_at")).filter(|r| *r > now && plan_valid_at(a, *r)) { resets.push((r, "pro-reset")); }
            if let Some(e) = num(a["effective_plan"].get("confidence_until")).filter(|e| *e > now) { resets.push((e, "plan-end")); }
        }
        resets.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(b.1)));
        if let Some(&(at, kind)) = resets.first() {
            fleet["horizon_at"] = json!(at);
            fleet["horizon_h"] = json!(round((at - now) / HOUR, 2));
            fleet["horizon_kind"] = json!(kind);
        }
        fleet["state"] = json!(if left.is_empty() { "measured" } else { "floor" });
        if !left.is_empty() {
            let parts: Vec<String> = left.iter().map(|(a, w)| format!("a {} account ({w})", a["plan"].as_str().unwrap_or("?"))).collect();
            fleet["why"] = json!(format!("left out of the supply: {}", parts.join("; ")));
        }
    } else {
        fleet["why"] = json!("the proxy-usage ledger could not be read, so the fleet's token rate is unknown");
    }

    let unsized_rows: Vec<Value> = unsized_accounts.iter().map(|a| json!({
        "account": a["account"], "used_pct": a["used_pct"], "reset_at": a["reset_at"], "pct_per_hour": a["pct_per_hour"],
        "why": if truthy(&a["why"]) { a["why"].clone() } else { a["size_why"].clone() },
    })).collect();
    fleet["unsized"] = json!(unsized_rows);
    let mut credits = build_credits(&pace_cfg, &zone, &pool, &fleet, now);
    let sb = spend_by(s, user_home, now);
    let (unknown, rate) = (credits["unknown"].as_u64().unwrap_or(0), num(fleet.get("tokens_per_hour")).filter(|r| *r > 0.0));
    let cr_rw = rate.filter(|_| fleet["state"] == "measured" && unknown == 0)
        .and_then(|r| dry_hours(&pool_walk(&pace_cfg, &pool, Some(r), now, num(credits.get("value_tokens")).unwrap_or(0.0)).0, now));
    credits["runway_h"] = json!(cr_rw);
    credits["floor_runway_h"] = json!(cr_rw);
    fleet["runway_h"] = json!(cr_rw);
    fleet["credits"] = credits.clone();
    fleet["spend_by"] = sb.clone();

    let mut cause = "common pace authority is the evenpace cache; token/credit figures are factual valuation".to_owned();
    if unknown > 0 {
        cause.push_str(&format!("; runway UNKNOWN: the worth of {unknown} credit source{} is unmeasured; shortage is not proven", if unknown == 1 { "" } else { "s" }));
    }
    if let Some(srw) = num(fleet.get("supply_runway_h")) {
        cause.push_str(&format!("; current supply runway {}", fmt_hours(Some(srw))));
        let usable = credits["usable"].as_u64().unwrap_or(0);
        if let (true, Some(rw)) = (usable > 0, cr_rw) {
            cause.push_str(&format!(" ({} of supply + {} from {usable} reset credit{})",
                fmt_hours(Some(srw)), fmt_hours(Some((rw - srw).max(0.0))), if usable == 1 { "" } else { "s" }));
        }
    } else if fleet["state"] == "measured" && rate.is_some() {
        cause.push_str("; no dry time through the pool's last dated refill");
    }
    if fleet["state"] == "measured" && unknown == 0 && rate.is_some() && cr_rw.is_none() && num(fleet.get("supply_runway_h")).is_some() {
        cause.push_str("; runway NONE: the whole pool does not dry before its last dated refill, reset credits counted");
    }
    if !unsized_accounts.is_empty() {
        let parts: Vec<String> = unsized_rows.iter().map(|u| format!("{} {}", u["account"].as_str().unwrap_or("?"),
            num(u.get("used_pct")).map_or_else(|| "UNKNOWN".to_owned(), |p| format!("{}% used", crate::rooms::g(p))))).collect();
        cause.push_str(&format!("; beside the sum, {} unsized pane host login{}: {}", unsized_accounts.len(), if unsized_accounts.len() == 1 { "" } else { "s" }, parts.join(", ")));
    }
    let ct = credits_text(&credits);
    if !ct.is_empty() { cause.push_str(". "); cause.push_str(&ct); }
    let full_cause = format!("{cause}{}", deadline_advice(&zone, &sb, &credits));
    json!({
        "v": V, "ts": now, "window_h": window_h, "pace_window": pace_cfg.dry_window.0, "passes": ordered.len(),
        "pool_policy": pool_policy, "plan_revision": null, "bonus_tokens_per_credit": credits["bonus_tokens_per_credit"],
        "accounts": accounts, "fleet": fleet, "verdict": RUNWAY_UNKNOWN, "capacity_cause": cause, "cause": full_cause,
    })
}

fn build_seat_burn(s: &Settings, usage: Option<&UsageFold>, now: f64) -> Value {
    // The window the pace's burn is read over (modes.rs MainPace): the shares divide that burn, so they span the same hours.
    let window_s = s.number("pace.main_window_s").unwrap_or(7200.0).max(1.0);
    let Some(u) = usage else {
        return json!({"v": V, "ts": now, "window_s": window_s, "families": {}, "why": "the proxy-usage ledger could not be read"});
    };
    let (empty_drop, hours) = (BTreeSet::new(), window_s / HOUR);
    let lg = u.view(None, &empty_drop);
    let (burned, tail) = (lg.burn(now - window_s, now), lg.failed(now - window_s, now));
    let families: Map<String, Value> = burned.into_iter().map(|(fam, seats)| {
        let per_hour: f64 = seats.values().sum::<f64>() / hours;
        let seat_rates: Map<String, Value> = seats.into_iter().map(|(seat, n)| (seat, json!(n / hours))).collect();
        let failed_map: Map<String, Value> = tail.get(&fam).cloned().unwrap_or_default().into_iter().collect();
        (fam, json!({"per_hour": per_hour, "seats": seat_rates, "failed": failed_map}))
    }).collect();
    json!({"v": V, "ts": now, "window_s": window_s, "why": null, "families": families})
}

// -- the pass ----------------------------------------------------------------------------------------

type AccountKey = (String, Option<String>, usize);

struct CensusRow {
    account_id: Option<String>,
    user_id: Option<String>,
    email: Option<String>,
    plan: Option<String>,
    tier: Option<String>,
    file: String,
    files: Vec<String>,
    access_token: Option<String>,
    unread: bool,
}

/// Stateful Codex budget, history, runway and seat-burn pass for one fleet home.
pub struct Budget {
    root: PathBuf,
    user_home: Option<PathBuf>,
    fetch: Fetch,
    history: HistoryFold,
    usage: UsageFold,
}

impl Budget {
    pub fn new(root: &Path, user_home: Option<&Path>, fetch: Fetch) -> Self {
        Self { root: root.to_path_buf(), user_home: user_home.map(Path::to_path_buf), fetch,
               history: HistoryFold::default(), usage: UsageFold::default() }
    }

    fn state_path(&self, name: &str) -> PathBuf { self.root.join(".state").join(name) }

    fn census(&self, s: &Settings, policies: &Result<(), String>, now: f64) -> (Vec<CensusRow>, &'static str) {
        let p = credhomes::paths(s, &s.path(&self.root, "planner.seats_dir"), self.user_home.as_deref());
        let pool = CodexStore::new(&self.root).legacy_census(&p.codex_pool);
        if pool.unknown() { return (Vec::new(), CENSUS_UNREAD); }
        let mut out: Vec<CensusRow> = Vec::new();
        let mut by_key: Vec<AccountKey> = Vec::new();
        let mut by_plain: BTreeMap<String, usize> = BTreeMap::new();
        for (fname, rec_opt) in pool.records {
            let Some(rec) = rec_opt else {
                out.push(CensusRow { account_id: None, user_id: None, email: None, plan: None, tier: None,
                                     file: fname.clone(), files: vec![fname], access_token: None, unread: true });
                continue;
            };
            let Some(obj) = rec.as_object() else { continue };
            if obj.get("type").and_then(Value::as_str) != Some(FAMILY) || truthy_opt(obj.get("disabled")) { continue; }
            let wrapped = json!({"tokens": rec});
            let (id, uid) = (credhomes::identity(&wrapped), credhomes::user_id(&wrapped));
            let (email, acct_id) = (non_empty_str(obj.get("email")).or(id.email), non_empty_str(obj.get("account_id")).or(id.account_id));
            let twin = match &acct_id {
                Some(a) => by_key.iter().find_map(|(ka, ku, idx)| (ka == a && ku.is_some() && uid.is_some() && ku == &uid).then_some(*idx)),
                None => by_plain.get(email.as_deref().unwrap_or(&fname)).copied(),
            };
            if let Some(idx) = twin { out[idx].files.push(fname); continue; }
            let idx = out.len();
            if let Some(ref a) = acct_id { by_key.push((a.clone(), uid.clone(), idx)); }
            else { by_plain.insert(email.clone().unwrap_or_else(|| fname.clone()), idx); }
            let tier = id.plan.as_deref().map(|pl| credhomes::tier(Some(pl)).to_owned());
            out.push(CensusRow { account_id: acct_id, user_id: uid, email, plan: id.plan, tier, file: fname.clone(),
                                 files: vec![fname], access_token: non_empty_str(obj.get("access_token")), unread: false });
        }
        let (mut unique, mut members): (Vec<CensusRow>, BTreeMap<String, usize>) = (Vec::new(), BTreeMap::new());
        for row in out {
            let meta = json!({"account_id": row.account_id, "user_id": row.user_id, "plan": row.plan, "file": row.file, "files": row.files});
            let bound = bind_row(&meta, policies, now);
            let key = (bound["plan_proven"] == true).then(|| non_empty_str(bound.get("plan_member"))).flatten();
            if let Some(ref k) = key {
                if let Some(&idx) = members.get(k) {
                    for f in row.files { if !unique[idx].files.contains(&f) { unique[idx].files.push(f); } }
                    continue;
                }
                members.insert(k.clone(), unique.len());
            }
            unique.push(row);
        }
        let kind = if unique.is_empty() { CENSUS_EMPTY } else { CENSUS_MEASURED };
        (unique, kind)
    }

    fn unknown_row(acct: &CensusRow, status: &str, note: String, reset_credits: Option<Value>, reached: Option<String>) -> Value {
        json!({"account_id": acct.account_id, "user_id": acct.user_id, "email": acct.email,
               "plan": acct.plan.as_deref().map(str::trim).filter(|s| !s.is_empty()), "tier": acct.tier,
               "file": acct.file, "files": acct.files, "state": "unknown", "status": status, "allowed": null,
               "reached_type": reached, "note": note, "windows": [], "binding": null, "longest_pct": null,
               "gauges": [], "binding_gauge": null, "reset_credits": reset_credits})
    }

    fn probe(&self, s: &Settings, acct: &CensusRow, now: f64, ceiling: f64) -> Value {
        if acct.unread {
            return Self::unknown_row(acct, "unreadable-file",
                format!("pooled file {} could not be read or parsed, so the account it holds is UNKNOWN; this census is NOT a complete one", acct.file), None, None);
        }
        let Some(token) = acct.access_token.as_deref().filter(|t| !t.is_empty()) else {
            return Self::unknown_row(acct, "no-credentials", "pooled record carries no access token".into(), None, None);
        };
        let data = match (self.fetch)(&s.text("codexbudget.usage_url"), token, acct.account_id.as_deref(), s.number("codexbudget.probe_timeout_s").unwrap_or(15.0)) {
            FetchReply::HttpError(401 | 403) => return Self::unknown_row(acct, "needs_reauth",
                "pooled access token rejected; the proxy refreshes its own copy, codex refreshes the home's; re-pool with `fleet codex pool <name>`".into(), None, None),
            FetchReply::HttpError(code) => return Self::unknown_row(acct, &format!("http_{code}"), format!("usage endpoint answered http_{code}"), None, None),
            FetchReply::NetworkError => return Self::unknown_row(acct, "network-error", "usage endpoint unreachable".into(), None, None),
            FetchReply::Ok(d) => d,
        };
        let Some(obj) = data.as_object() else {
            return Self::unknown_row(acct, "malformed", "usage endpoint returned no object".into(), None, None);
        };
        let plan = if obj.contains_key("plan_type") { account_plan(&data, "plan_type") }
            else { acct.plan.as_deref().map(str::trim).filter(|p| !p.is_empty()).map(str::to_owned) };
        let (email, reached, balance) = (non_empty_str(obj.get("email")).or_else(|| acct.email.clone()), reached_type(&data), usage_balance(&data));
        if let Err(err) = validate_windows(&data) {
            let mut row = Self::unknown_row(acct, "malformed", format!("usage body is unreadable: {err}"), balance, reached);
            row["plan"] = json!(plan);
            row["email"] = json!(email);
            return row;
        }
        let (rl, gauges) = (obj.get("rate_limit").and_then(Value::as_object), codex_gauges(&data));
        let windows = windows_of(&gauges, now);
        let binding = windows.iter().max_by(|a, b| {
            num(a.get("used_percent")).unwrap_or(0.0).total_cmp(&num(b.get("used_percent")).unwrap_or(0.0))
                .then_with(|| a["seconds"].as_i64().unwrap_or(0).cmp(&b["seconds"].as_i64().unwrap_or(0)))
        }).cloned();
        let allowed = rl.and_then(|r| r.get("allowed")).cloned().unwrap_or(Value::Null);
        let exhausted = rl.is_some_and(|r| truthy_opt(r.get("limit_reached"))) || allowed == Value::Bool(false)
            || windows.iter().any(|w| num(w.get("used_percent")).unwrap_or(0.0) >= 100.0);
        let longest_pct = windows.first().and_then(|w| num(w.get("used_percent")));
        let state = if exhausted { "exhausted" } else if longest_pct.is_some_and(|p| p >= ceiling) { "near" } else { "ok" };
        json!({"account_id": acct.account_id, "user_id": acct.user_id, "email": email, "plan": plan, "tier": acct.tier,
               "file": acct.file, "files": acct.files, "state": state, "status": if exhausted { "blocked" } else { "allowed" },
               "allowed": allowed, "reached_type": reached, "note": null, "windows": windows, "binding": binding,
               "longest_pct": longest_pct, "gauges": gauges, "binding_gauge": binding_gauge_of(&gauges), "reset_credits": balance})
    }

    fn write_budget(&self, rows: &[Value], ceiling: f64, now: f64, census: &str) -> Result<(), String> {
        let mut member_plans: Map<String, Value> = Map::new();
        for row in rows {
            let member = credhomes::member_id(row["account_id"].as_str(), row["user_id"].as_str(), row["file"].as_str());
            let Some(plan) = account_plan(row, "plan") else { member_plans.clear(); break; };
            if member_plans.insert(member, Value::String(plan.to_lowercase())).is_some() { member_plans.clear(); break; }
        }
        let kept_rows: Vec<Value> = rows.iter().map(|r| {
            Value::Object(KEEP_KEYS.iter().map(|k| ((*k).to_owned(), r.get(*k).cloned().unwrap_or(Value::Null))).collect())
        }).collect();
        write_record(&self.state_path(BUDGET_NAME), &json!({"ts": now, "ceiling": ceiling, "census": census,
                                                            "member_plans": member_plans, "rows": kept_rows}))
    }

    fn pane_logins(&self, s: &Settings, rows: &[Value], now: f64, ceiling: f64, policies: &Result<(), String>) -> Vec<Value> {
        let readings = orcaread::account_readings(orcaread::load(&self.root, s).as_ref(), s, now);
        let pooled: BTreeSet<String> = rows.iter().filter_map(|r| non_empty_str(r.get("email"))).map(|e| measured_key(&e)).collect();
        let mut out = Vec::new();
        for (key, reading) in readings {
            let Some((fam, label)) = key.split_once(':') else { continue };
            let Some(identity) = reading["identity_key"].as_str().filter(|i| !i.is_empty()) else { continue };
            if fam != FAMILY || pooled.contains(identity) { continue; }
            let mut windows: Vec<Value> = reading["windows"].as_array().into_iter().flatten().map(|w| {
                let secs = num(w.get("window_min")).map_or_else(|| label_seconds(w["label"].as_str().unwrap_or_default()), |m| (m * 60.0) as i64);
                json!({"label": w["label"], "seconds": secs, "used_percent": num(w.get("used_pct")), "reset_at": num(w.get("reset_at"))})
            }).collect();
            windows.sort_by(|a, b| b["seconds"].as_i64().unwrap_or(0).cmp(&a["seconds"].as_i64().unwrap_or(0)));
            let state = match windows.first().and_then(|w| num(w.get("used_percent"))) {
                None => "unknown",
                Some(_) if windows.iter().any(|w| num(w.get("used_percent")).unwrap_or(0.0) >= 100.0) => "exhausted",
                Some(p) if p >= ceiling => "near",
                Some(_) => "ok",
            };
            let bound = bind_plan(&json!({}), json!(format!("{FAMILY}:{identity}")), true, policies, now, json!({"class": null}));
            out.push(json!({"member": identity, "proven": true, "plan_epoch": bound["effective_plan"]["epoch"],
                            "label": label, "plan": null, "state": state, "reached_type": null, "reset_credits": null,
                            "windows": windows, "source": PANE, "why": reading["why"]}));
        }
        out
    }

    fn history_line(rows: &[Value], now: f64, policies: &Result<(), String>, pane: &[Value]) -> Value {
        let (mut accounts, mut index): (Vec<Value>, BTreeMap<String, usize>) = (Vec::new(), BTreeMap::new());
        for row in rows {
            let files: Vec<String> = row["files"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect();
            let plan = account_plan(row, "plan");
            let (Some(key), proven) = credhomes::pool_member_key(&PoolMemberInput {
                account_id: row["account_id"].as_str(), user_id: row["user_id"].as_str(), plan: plan.as_deref(),
                file: row["file"].as_str(), files: &files,
            }) else { continue };
            let bound = bind_plan(&json!({}), json!(format!("{FAMILY}:{key}")), proven, policies, now, json!({"class": plan}));
            let wins: Vec<Value> = row["windows"].as_array().into_iter().flatten().filter(|w| w.is_object())
                .map(|w| json!({"label": w["label"], "seconds": w["seconds"], "used_percent": w["used_percent"], "reset_at": w["reset_at"]})).collect();
            let entry = json!({"member": key, "proven": proven, "plan_epoch": bound["effective_plan"]["epoch"],
                "label": label_of(row), "plan": plan, "state": row["state"], "reached_type": row["reached_type"],
                "reset_credits": held_balance(row.get("reset_credits")), "windows": wins});
            if let Some(&idx) = index.get(&key) {
                if longest_window(accounts[idx].get("windows")).is_none() { accounts[idx] = entry; }
                continue;
            }
            index.insert(key, accounts.len());
            accounts.push(entry);
        }
        for e in pane { if e["member"].as_str().is_some_and(|m| !index.contains_key(m)) { accounts.push(e.clone()); } }
        json!({"v": V, "id": format!("codex-budget:{now:.3}"), "ts": now, "accounts": accounts})
    }

    // writes: fleet's own
    fn append_history(&self, s: &Settings, line: &Value) -> Result<(), String> {
        let path = self.state_path(HISTORY_NAME);
        if let Some(dir) = path.parent() { std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?; }
        let lock_path = PathBuf::from(format!("{}.lock", path.display()));
        let _guard = LockGuard::exclusive_until(&lock_path, Instant::now() + Duration::from_secs(10), Duration::from_millis(20))
            .map_err(|e| format!("{}: {e}", lock_path.display()))?;
        let max_bytes = s.number("codexpace.history_max_bytes").unwrap_or(4_194_304.0).max(1024.0) as u64;
        if std::fs::metadata(&path).is_ok_and(|m| m.len() > max_bytes) {
            let (keep_s, line_ts) = (s.number("codexpace.history_keep_s").unwrap_or(691_200.0), num(line.get("ts")).unwrap_or(0.0));
            let file = open_no_follow(&path, OpenOptions::new().read(true), true)
                .map_err(|e| format!("{}: {e}", path.display()))?;
            let meta = file.metadata().map_err(|e| format!("{}: {e}", path.display()))?;
            if !meta.is_file() {
                return Err(format!("{}: not a regular file", path.display()));
            }
            let mut kept = Vec::new();
            let read = fleetd_infra::lines::Lines::new(&file, 0).for_each(|line| {
                if line.over_long {
                    return;
                }
                let raw = line.bytes().strip_suffix(b"\r").unwrap_or(line.bytes());
                if raw.is_empty() {
                    return;
                }
                if let Ok(row) = decode::<Value>(raw) {
                    if row.is_object() && num(row.get("ts")).unwrap_or(0.0) >= line_ts - keep_s {
                        if let Ok(mut enc) = encode(&row) {
                            enc.push(b'\n');
                            kept.extend_from_slice(&enc);
                        }
                    }
                }
            });
            if meta.len() >= fleetd_infra::fs::COLD_FADVISE_BYTES {
                fleetd_infra::fs::fadvise_dontneed(&file);
            }
            read.map_err(|e| format!("{}: {e}", path.display()))?;
            replace_atomic(&path, &kept, ReplaceOptions { mode: 0o600 }).map_err(|e| format!("{}: {e}", path.display()))?;
        }
        let mut bytes = encode(line).map_err(|e| format!("encode history line: {e}"))?;
        bytes.push(b'\n');
        let mut f = open_no_follow(&path, OpenOptions::new().append(true).create(true).mode(0o600), false)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        f.write_all(&bytes).map_err(|e| format!("{}: {e}", path.display()))
    }

    /// Execute one budget, history, runway and seat-burn pass. Never panics.
    pub fn run(&mut self, now: f64) -> Value {
        let t0 = Instant::now();
        match self.run_inner(now, t0) {
            Ok(doc) => doc,
            Err(why) => json!({"written": false, "runway": false, "error": why, "ms": t0.elapsed().as_millis() as i64}),
        }
    }

    fn run_inner(&mut self, now: f64, t0: Instant) -> Result<Value, String> {
        let s = Settings::load(&self.root)?;
        let (policies, pool_policy) = match policy(&self.root, &s) {
            Ok(p) => (Ok(()), p),
            Err(why) => (Err(why), json!({"v": 1, "account_classes": s.get("capacity_pool.account_classes"),
                                          "wall_min_hours": s.get("capacity_pool.wall_min_hours")})),
        };
        let ceiling = s.number("codexbudget.soft_ceiling_pct").unwrap_or(90.0);
        let (accounts, census) = self.census(&s, &policies, now);
        if census == CENSUS_UNREAD {
            return Ok(json!({"census": census, "accounts": 0, "probes": 0, "written": false, "runway": false,
                "ms": t0.elapsed().as_millis() as i64, "why": "codex pool census UNREAD; the standing snapshot is kept"}));
        }
        let probes = accounts.iter().filter(|a| a.access_token.is_some()).count();
        let rows: Vec<Value> = accounts.iter().map(|a| self.probe(&s, a, now, ceiling)).collect();
        self.write_budget(&rows, ceiling, now, census)?;
        let bound: Vec<Value> = rows.iter().map(|r| bind_row(r, &policies, now)).collect();
        let pane = self.pane_logins(&s, &rows, now, ceiling, &policies);
        let appended = self.append_history(&s, &Self::history_line(&bound, now, &policies, &pane)).is_ok();
        let (lines, history_why) = match self.history.read(&self.state_path(HISTORY_NAME), now, s.number("codexpace.weight_span_s").unwrap_or(604_800.0)) {
            Ok(l) => (l, Value::Null),
            Err(why) => (Vec::new(), json!(why)),
        };
        let (usage_ok, ledger_bytes) = match self.usage.read(
            &self.root.join("proxy-usage.jsonl"), now, s.number("proxyusage.bucket_s").unwrap_or(60.0) as i64,
            s.number("proxyusage.retain_s").unwrap_or(691_200.0), s.number("proxyusage.seek_slack_s").unwrap_or(86_400.0),
            s.number("seats.facts_cold_fold_mb_s").unwrap_or(8.0),
        ) {
            Ok(n) => (true, n),
            Err(_) => (false, 0),
        };
        let usage_ref = usage_ok.then_some(&self.usage);
        if let Some(spent) = usage_ref.and_then(|u| u.spent("codex", now)) {
            crate::looptest::publish(&self.root, "codex", spent);
        }
        write_record(&self.state_path(RUNWAY_NAME), &read_runway(&s, self.user_home.as_deref(), &lines, usage_ref, now, &policies, &pool_policy))?;
        write_record(&self.state_path(SEAT_BURN_NAME), &build_seat_burn(&s, usage_ref, now))?;
        Ok(json!({"census": census, "accounts": rows.len(), "pane_logins": pane.len(), "probes": probes,
                  "written": true, "runway": true, "history": appended, "history_why": history_why,
                  "ledger_bytes": ledger_bytes, "ms": t0.elapsed().as_millis() as i64}))
    }
}

// -- dedicated background worker off the Bones clock -------------------------------------------------

fn pass_period_s(s: &Settings) -> f64 {
    let base = s.number("proxywatch.interval_s").unwrap_or(900.0);
    let (mut period, unit) = (safe_duration_secs(base, 900.0, 10.0, MAX_WORKER_DELAY_S).as_secs_f64(), s.text("burn.pass_unit"));
    for w in s.words("timerhealth.cadence") {
        if let Some((stem, span)) = w.split_once('=') {
            if stem.trim().strip_suffix(".timer").unwrap_or(stem.trim()) == unit {
                let raw = span.trim();
                let parsed = if let Some(v) = raw.strip_suffix("min") { v.trim().parse::<f64>().ok().map(|n| n * 60.0) }
                    else if let Some(v) = raw.strip_suffix('s') { v.trim().parse::<f64>().ok() }
                    else if let Some(v) = raw.strip_suffix('m') { v.trim().parse::<f64>().ok().map(|n| n * 60.0) }
                    else if let Some(v) = raw.strip_suffix('h') { v.trim().parse::<f64>().ok().map(|n| n * 3600.0) }
                    else { None };
                if let Some(p) = parsed.filter(|p| p.is_finite() && *p > 0.0) {
                    period = safe_duration_secs(p, 900.0, 10.0, MAX_WORKER_DELAY_S).as_secs_f64();
                    break;
                }
            }
        }
    }
    period
}

fn initial_delay(root: &Path, now: f64) -> Duration {
    let s = Settings::load(root).unwrap_or_else(|_| Settings::empty());
    let first_s = safe_duration_secs(s.number("proxywatch.first_delay_s").unwrap_or(30.0), 30.0, 1.0, MAX_WORKER_DELAY_S).as_secs_f64();
    let period_s = pass_period_s(&s);
    let prior_ts = match read_no_follow(&root.join(".state").join(BUDGET_NAME), RECORD_MAX_BYTES, false) {
        Ok((bytes, _)) => decode::<Value>(&bytes).ok().and_then(|d| num(d.get("ts"))),
        Err(_) => None,
    };
    let delay = prior_ts
        .filter(|&ts| now.is_finite() && ts.is_finite() && now >= ts)
        .map_or(first_s, |ts| {
            let rem = period_s - (now - ts);
            if rem.is_finite() { rem.max(first_s) } else { first_s }
        });
    safe_duration_secs(delay, first_s, 1.0, MAX_WORKER_DELAY_S)
}

fn wait_or_stop(gate: &(Mutex<bool>, Condvar), delay: Duration) -> bool {
    let guard = gate.0.lock().unwrap_or_else(|e| e.into_inner());
    let (guard, _) = gate.1.wait_timeout_while(guard, delay, |stopped| !*stopped).unwrap_or_else(|e| e.into_inner());
    *guard
}

/// Dedicated background worker thread running `Budget::run` off the Bones clock.
pub struct Worker {
    gate: Arc<(Mutex<bool>, Condvar)>,
    handle: Option<JoinHandle<()>>,
}

impl Worker {
    pub fn start(root: PathBuf, user_home: Option<PathBuf>, fetch: Fetch) -> Result<Self, String> {
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let bg_gate = Arc::clone(&gate);
        let handle = thread::Builder::new().name("fleetd-codexbudget".to_owned()).spawn(move || {
            let mut budget = Budget::new(&root, user_home.as_deref(), fetch);
            let mut delay = initial_delay(&root, UtcTimestamp::now().map_or(0.0, UtcTimestamp::as_unix_f64));
            while !wait_or_stop(&bg_gate, delay) {
                delay = fleetd_infra::dutyio::fold("fleetd-codexbudget", || {
                    let s = Settings::load(&root).unwrap_or_else(|_| Settings::empty());
                    if s.flag("proxywatch.pass_enabled") && s.own_proxy() {
                        let _ = budget.run(UtcTimestamp::now().map_or(0.0, UtcTimestamp::as_unix_f64));
                    }
                    safe_duration_secs(pass_period_s(&s), 900.0, 10.0, MAX_WORKER_DELAY_S)
                });
            }
        }).map_err(|e| format!("codexbudget worker did not start: {e}"))?;
        Ok(Self { gate, handle: Some(handle) })
    }

    pub fn stop(&mut self) {
        *self.gate.0.lock().unwrap_or_else(|e| e.into_inner()) = true;
        self.gate.1.notify_all();
        if let Some(h) = self.handle.take() { let _ = h.join(); }
    }
}

impl Drop for Worker {
    fn drop(&mut self) { self.stop(); }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn curl_config_carries_token_on_stdin_and_rejects_control_chars() {
        assert!(CURL_BASE_ARGS.contains(&"-q"));
        assert!(!CURL_BASE_ARGS.contains(&"--location"));
        let cfg = build_curl_config("https://chatgpt.com/backend-api/wham/usage", "tok-abc", Some("acct-1")).unwrap();
        let text = String::from_utf8(cfg).unwrap();
        assert!(text.contains("url = \"https://chatgpt.com/backend-api/wham/usage\""));
        assert!(text.contains("header = \"Authorization: Bearer tok-abc\""));
        assert!(text.contains("header = \"chatgpt-account-id: acct-1\""));
        assert!(build_curl_config("file:///etc/passwd", "tok-abc", None).is_none());
        assert!(build_curl_config("https://example.com/u", "tok\r\nEvil: 1", None).is_none());
        assert!(build_curl_config("https://example.com/u", "tok-abc", Some("acct\nX")).is_none());
    }

    #[test]
    fn usage_balance_and_codex_gauges_parse_correctly() {
        let data = json!({
            "rate_limit": {
                "primary_window": {"used_percent": 25.0, "limit_window_seconds": 18000, "reset_at": 2000.0},
                "secondary_window": {"used_percent": 60.0, "limit_window_seconds": 604800, "reset_at": 9000.0}
            },
            "additional_rate_limits": [
                {"limit_name": "GPT 5 Pro", "rate_limit": {"primary_window": {"used_percent": 10.0, "limit_window_seconds": 18000, "reset_at": 2000.0}}}
            ],
            "rate_limit_reset_credits": {"available_count": 2, "applicable_available_count": 1},
            "credits": {"has_credits": true, "balance": "1234.00"}
        });
        assert_eq!(usage_balance(&data).unwrap(), json!({"available": 2, "applicable": 1, "bonus": 1234}));
        let gs = codex_gauges(&data);
        assert_eq!(gs.len(), 3);
        assert_eq!(gs[2]["label"], json!("5h-gpt-5-pro"));
        let wins = windows_of(&gs, 1000.0);
        assert_eq!(wins.len(), 2);
        assert_eq!(wins[0]["label"], json!("7d"));
        assert_eq!(wins[0]["reset_after_seconds"], json!(8000));
        assert_eq!(fmt_commas(23864), "23,864");
    }

    #[test]
    fn spend_by_parses_rfc3339_plan_change() {
        let mut doc = Map::new();
        doc.insert("codexpace.plan_change_at".into(), json!("2027-01-01T00:00:00Z"));
        let sb = spend_by(&Settings::from_doc(doc), None, 1_796_870_000.0);
        assert!(sb["at"].as_f64().is_some());
        assert_eq!(sb["kind"], json!("plan change"));
        assert_eq!(sb["problems"], json!([]));
    }

    fn test_dir(tag: &str) -> PathBuf {
        static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "fleetd-codexbudget-unit-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst),
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn fetch_curl_rejects_nan_and_extreme_timeouts_without_panicking() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            for _ in 0..4 {
                let Ok((mut stream, _)) = listener.accept() else { break };
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                let body = r#"{"ok":true}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        let url = format!("http://{addr}/wham/usage");
        for timeout_s in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 1e308] {
            let reply = fetch_curl(&url, "tok-test", None, timeout_s);
            assert_eq!(reply, FetchReply::Ok(json!({"ok": true})), "timeout_s={timeout_s}");
        }
        server.join().unwrap();
    }

    #[test]
    fn worker_delays_bound_huge_and_non_finite_floats_without_panicking() {
        let mut doc = Map::new();
        doc.insert("proxywatch.interval_s".into(), json!(1e308));
        let period = pass_period_s(&Settings::from_doc(doc));
        assert!(period.is_finite() && (10.0..=86_400.0).contains(&period), "unbounded period={period}");

        let mut cadence_doc = Map::new();
        cadence_doc.insert("burn.pass_unit".into(), json!("fleet-proxywatch"));
        cadence_doc.insert("timerhealth.cadence".into(), json!(["fleet-proxywatch=1e300h"]));
        let cperiod = pass_period_s(&Settings::from_doc(cadence_doc));
        assert!(cperiod.is_finite() && (10.0..=86_400.0).contains(&cperiod), "unbounded cadence period={cperiod}");

        let root = test_dir("huge-delay");
        std::fs::write(
            root.join("settings.json"),
            r#"{"proxywatch.interval_s": 1e308, "proxywatch.first_delay_s": 1e308}"#,
        )
        .unwrap();
        let bounds = Duration::from_secs(1)..=Duration::from_secs(86_400);
        assert!(bounds.contains(&initial_delay(&root, 1_796_870_000.0)));
        assert!(bounds.contains(&initial_delay(&root, f64::NAN)));
        assert!(bounds.contains(&initial_delay(&root, f64::INFINITY)));
        let noop: Fetch = Arc::new(|_, _, _, _| FetchReply::NetworkError);
        let mut worker = Worker::start(root.clone(), None, noop).unwrap();
        worker.stop();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn build_credits_bounds_untrusted_available_count_and_bonus_sum() {
        let s = Settings::empty();
        let pace_cfg = PaceCfg::of(&s);
        let zone = Zone::utc();
        let now = 1_796_870_000.0;
        let fleet = json!({
            "tokens_per_hour": 1_000_000.0,
            "supply_tokens": 10_000_000.0,
            "horizon_at": now + 86_400.0,
            "horizon_h": 24.0,
            "horizon_kind": "pro-reset",
        });
        let acct = |name: &str, held: i64, bonus: i64| {
            json!({
                "account": name,
                "plan": "pro",
                "proven": true,
                "plan_proven": true,
                "effective_plan": {"state": "baseline"},
                "state": "measured",
                "used_pct": 50.0,
                "tokens_per_pct": 100_000.0,
                "weight_source": "measured",
                "credits_held": held,
                "bonus_held": bonus,
                "reset_at": now + 172_800.0,
                "reached_type": null,
                "wall_kind": null,
            })
        };

        let out_cap = build_credits(&pace_cfg, &zone, &[acct("acct-huge", 5_000, 0)], &fleet, now);
        assert!(out_cap["per"].as_array().unwrap().len() <= 256);
        assert!(out_cap["held"].as_u64().unwrap() <= 256);
        assert!(out_cap["unknown"].as_u64().unwrap() >= 1);

        let out_max = build_credits(&pace_cfg, &zone, &[acct("acct-max", i64::MAX, 0)], &fleet, now);
        assert_eq!(out_max["held"], json!(MAX_CREDITS_PER_ACCOUNT));
        assert!(out_max["unknown"].as_u64().unwrap() >= 1);

        let out_bonus = build_credits(
            &pace_cfg,
            &zone,
            &[acct("acct-b1", 0, i64::MAX), acct("acct-b2", 0, i64::MAX)],
            &fleet,
            now,
        );
        assert_eq!(out_bonus["bonus"], json!(i64::MAX));
    }

    #[test]
    fn integer_overflow_edges_in_fmt_commas_label_seconds_and_usage_fold() {
        assert_eq!(fmt_commas(i64::MIN), "-9,223,372,036,854,775,808");
        assert_eq!(fmt_commas(0), "0");
        assert_eq!(fmt_commas(-1_000), "-1,000");

        assert_eq!(label_seconds("9223372036854775807d"), i64::MAX);
        assert_eq!(label_seconds("9223372036854775807h"), i64::MAX);
        assert_eq!(label_seconds("-9223372036854775808d"), 0);
        assert_eq!(label_seconds("-5h"), 0);
        assert_eq!(label_seconds("7d"), 604_800);
        assert_eq!(label_seconds("5h"), 18_000);

        let empty_drop = BTreeSet::new();
        let mut fold = UsageState { bucket_s: 60, ..UsageState::default() };
        let near_max = i64::MAX - 7;
        fold.buckets.entry(near_max).or_default().1.insert(("codex".into(), "a".into(), "s".into()), 10.0);
        let view = LedgerView { state: Some(&fold), family: None, drop_accounts: &empty_drop };
        let hits: Vec<i64> = view.bucket_starts((i64::MAX - 10_000) as f64, i64::MAX as f64).collect();
        assert_eq!(hits, vec![near_max]);
        assert!(view.bucket_starts(f64::NAN, 100.0).next().is_none());
        assert!(view.bucket_starts(0.0, f64::INFINITY).next().is_none());

        for bad_bs in [0, -60] {
            let mut bad = UsageState { bucket_s: bad_bs, ..UsageState::default() };
            bad.buckets.entry(100).or_default().1.insert(("codex".into(), "a".into(), "s".into()), 10.0);
            let bad_view = LedgerView { state: Some(&bad), family: None, drop_accounts: &empty_drop };
            assert!(bad_view.bucket_starts(50.0, 200.0).next().is_none());
        }

        let dir = test_dir("usage-cutoff");
        let ledger = dir.join("proxy-usage.jsonl");
        std::fs::write(&ledger, "").unwrap();
        let mut rfold = UsageFold::default();
        assert!(rfold.read(&ledger, 0.0, 60, 1e30, 60.0, 0.0).is_ok());
        let _ = std::fs::remove_dir_all(&dir);

        if let Ok(z) = Zone::load(Path::new("/usr/share/zoneinfo"), "America/Los_Angeles") {
            let _ = fmt_owner_weekday(&z, -1e30);
            let _ = fmt_owner_short(&z, -1e30);
        }
    }

    fn usage_req_line(at: f64, fam: &str, src: &str, seat: &str, (inp, out): (u64, u64), failed: bool, pad: &str) -> String {
        format!(
            "{}\n",
            json!({
                "v": 1,
                "kind": "request",
                "ts": at,
                "at": at,
                "family": fam,
                "source": src,
                "seat": seat,
                "failed": failed,
                "pad": pad,
                "token_breakdown": {
                    "input": {"total_tokens": inp},
                    "output": {"total_tokens": out},
                }
            })
        )
    }

    fn trim_ledger_head(path: &Path, drop_bytes: u64) {
        let old_meta = std::fs::metadata(path).unwrap();
        let body = std::fs::read(path).unwrap();
        let tmp = path.with_extension("jsonl.trimtmp");
        std::fs::write(&tmp, &body[drop_bytes as usize..]).unwrap();
        std::fs::rename(&tmp, path).unwrap();
        let new_meta = std::fs::metadata(path).unwrap();
        assert_ne!((old_meta.dev(), old_meta.ino()), (new_meta.dev(), new_meta.ino()));
        let mut receipt = path.as_os_str().to_owned();
        receipt.push(".trim.json");
        std::fs::write(
            PathBuf::from(receipt),
            json!({
                "old": [old_meta.dev(), old_meta.ino()],
                "new": [new_meta.dev(), new_meta.ino()],
                "bytes_dropped": drop_bytes
            })
            .to_string(),
        )
        .unwrap();
    }

    fn bucket_snapshot(fold: &UsageFold) -> (BTreeMap<i64, BucketTokens>, BTreeMap<i64, BucketFails>) {
        let state = fold.slot.as_ref().map(|(_, s)| s).expect("loaded UsageState");
        let b = state.buckets.iter().map(|(&k, (_, v))| (k, v.clone())).collect();
        let f = state.fail.iter().map(|(&k, (_, v))| (k, v.clone())).collect();
        (b, f)
    }

    #[test]
    fn usage_fold_same_size_middle_rewrite_refreshes_failed_burn_warm_and_after_restart() {
        let now = 1_800_000_000.0;
        let row = |at, n, failed| usage_req_line(at, "codex", "fixture", "seat", (n, 0), failed, "");
        let head = row(now - 180.0, 10, false);
        let middle = row(now - 120.0, 100, true);
        let changed = row(now - 120.0, 900, true);
        let tail = row(now - 60.0, 20, false);
        assert!(head.len() > 64 && tail.len() > 64 && middle.len() == changed.len());
        for restart in [false, true] {
            let dir = test_dir("usage-middle-rewrite");
            let ledger = dir.join("proxy-usage.jsonl");
            let read = |fold: &mut UsageFold| fold.read(&ledger, now, 60, 3600.0, 0.0, 0.0).unwrap();
            let failed = |fold: &UsageFold| {
                let doc = build_seat_burn(&Settings::empty(), Some(fold), now);
                doc["families"]["codex"]["failed"]["seat"]["tokens"].as_f64()
            };
            std::fs::write(&ledger, format!("{head}{}", middle.trim_end())).unwrap();
            let mut fold = UsageFold::default();
            read(&mut fold);
            assert_eq!(failed(&fold), None, "unterminated failure is pending");
            OpenOptions::new().append(true).open(&ledger).unwrap().write_all(format!("\n{tail}").as_bytes()).unwrap();
            if restart { fold = UsageFold::default(); }
            read(&mut fold);
            assert_eq!(failed(&fold), Some(100.0));
            assert_eq!(read(&mut fold), 0);

            // Only the middle row changes; neither of ledger_resume's 64-byte windows can see it.
            let mut file = OpenOptions::new().write(true).open(&ledger).unwrap();
            file.seek(SeekFrom::Start(head.len() as u64)).unwrap();
            file.write_all(changed.as_bytes()).unwrap();
            file.set_modified(std::time::SystemTime::UNIX_EPOCH).unwrap();
            if restart { fold = UsageFold::default(); }
            read(&mut fold);
            assert_eq!(failed(&fold), Some(900.0), "restart={restart}");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn usage_fold_checkpoint_resumes_handles_trim_truncation_rewrite_corrupt_rollback_and_pacing() {
        let dir = test_dir("usage-ckpt-edges");
        let ledger = dir.join("proxy-usage.jsonl");
        let ckpt = checkpoint_path(&ledger, USAGE_CKPT_NAME);
        let now = 1_800_000_000.0;
        let retain_s = 3600.0;

        // 1. Cold fold writes checkpoint; fresh UsageFold resumes with O(delta) and exact parity.
        let expired = usage_req_line(now - 7200.0, "codex", "a@example.com", "seat-a", (100, 10), false, "")
            + &usage_req_line(now - 7100.0, "codex", "a@example.com", "seat-a", (200, 20), true, "");
        let contributor = usage_req_line(now - 1800.0, "codex", "a@example.com", "seat-a", (500, 50), false, "");
        let failed_row = usage_req_line(now - 1200.0, "codex", "a@example.com", "seat-a", (300, 0), true, "");
        let recent = usage_req_line(now - 120.0, "anthropic", "b@example.com", "seat-b", (400, 40), false, "");
        std::fs::write(&ledger, expired.clone() + &contributor + &failed_row + &recent).unwrap();

        let mut cold = UsageFold::default();
        let folded_cold = cold.read(&ledger, now, 60, retain_s, 0.0, 0.0).unwrap();
        assert!(folded_cold > 0);
        assert!(ckpt.is_file(), "checkpoint must be written at {}", ckpt.display());

        // Append delta and restart with a fresh UsageFold.
        let delta = usage_req_line(now - 60.0, "codex", "a@example.com", "seat-a", (700, 70), false, "");
        OpenOptions::new().append(true).open(&ledger).unwrap().write_all(delta.as_bytes()).unwrap();
        let mut restarted = UsageFold::default();
        let folded_delta = restarted.read(&ledger, now, 60, retain_s, 0.0, 0.0).unwrap();
        assert_eq!(folded_delta, delta.len() as u64, "restart must fold only appended delta");

        // Compare restarted snapshot against a fresh cold fold (no checkpoint).
        let fresh_dir = test_dir("usage-ckpt-fresh");
        let fresh_ledger = fresh_dir.join("proxy-usage.jsonl");
        std::fs::write(&fresh_ledger, std::fs::read(&ledger).unwrap()).unwrap();
        let mut fresh = UsageFold::default();
        fresh.read(&fresh_ledger, now, 60, retain_s, 0.0, 0.0).unwrap();
        assert_eq!(bucket_snapshot(&restarted), bucket_snapshot(&fresh));

        // 2. Safe receipted .trim.json dropping only expired rows + append -> rebases cursor cleanly!
        trim_ledger_head(&ledger, expired.len() as u64);
        let delta2 = usage_req_line(now - 30.0, "codex", "a@example.com", "seat-a", (900, 90), false, "");
        OpenOptions::new().append(true).open(&ledger).unwrap().write_all(delta2.as_bytes()).unwrap();
        let mut after_safe_trim = UsageFold::default();
        let folded_trim = after_safe_trim.read(&ledger, now, 60, retain_s, 0.0, 0.0).unwrap();
        assert_eq!(folded_trim, delta2.len() as u64, "safe .trim.json must rebase cursor and fold only delta");
        std::fs::write(&fresh_ledger, std::fs::read(&ledger).unwrap()).unwrap();
        let _ = std::fs::remove_file(checkpoint_path(&fresh_ledger, USAGE_CKPT_NAME));
        let mut fresh2 = UsageFold::default();
        fresh2.read(&fresh_ledger, now, 60, retain_s, 0.0, 0.0).unwrap();
        assert_eq!(bucket_snapshot(&after_safe_trim), bucket_snapshot(&fresh2));

        // 3. Unsafe receipted .trim.json cutting a contributing bucket -> rebase returns false and refolds cleanly!
        trim_ledger_head(&ledger, contributor.len() as u64);
        let mut after_cut_trim = UsageFold::default();
        let folded_cut = after_cut_trim.read(&ledger, now, 60, retain_s, 0.0, 0.0).unwrap();
        assert_eq!(folded_cut, std::fs::metadata(&ledger).unwrap().len(), "trim cutting contributor must refold");
        std::fs::write(&fresh_ledger, std::fs::read(&ledger).unwrap()).unwrap();
        let _ = std::fs::remove_file(checkpoint_path(&fresh_ledger, USAGE_CKPT_NAME));
        let mut fresh3 = UsageFold::default();
        fresh3.read(&fresh_ledger, now, 60, retain_s, 0.0, 0.0).unwrap();
        assert_eq!(bucket_snapshot(&after_cut_trim), bucket_snapshot(&fresh3));

        // 4. Truncation (no receipt) -> refolds cleanly.
        let truncated = usage_req_line(now - 90.0, "codex", "a@example.com", "seat-a", (123, 45), false, "");
        std::fs::write(&ledger, &truncated).unwrap();
        let mut after_trunc = UsageFold::default();
        let folded_trunc = after_trunc.read(&ledger, now, 60, retain_s, 0.0, 0.0).unwrap();
        assert_eq!(folded_trunc, truncated.len() as u64);
        assert_eq!(after_trunc.view(Some("codex"), &BTreeSet::new()).on("a@example.com", now - 300.0, now), 168.0);

        // 5. In-place rewrite (same inode, same or larger size, different head bytes) -> head hash mismatch refolds!
        let rewritten = usage_req_line(now - 90.0, "codex", "a@example.com", "seat-a", (999, 1), false, "rewritten-head");
        {
            let mut f = OpenOptions::new().write(true).open(&ledger).unwrap();
            f.seek(SeekFrom::Start(0)).unwrap();
            f.write_all(rewritten.as_bytes()).unwrap();
        }
        let mut after_rewrite = UsageFold::default();
        let folded_rw = after_rewrite.read(&ledger, now, 60, retain_s, 0.0, 0.0).unwrap();
        assert_eq!(folded_rw, rewritten.len() as u64);
        assert_eq!(after_rewrite.view(Some("codex"), &BTreeSet::new()).on("a@example.com", now - 300.0, now), 1000.0);

        // 6. Corrupt checkpoint (invalid JSON + bad bucket_s) -> fails closed and refolds without panic.
        for bad_ckpt in [
            "{not valid json".to_owned(),
            json!({"schema": 1, "kind": USAGE_CKPT_NAME, "cursor": {}, "state": {"bucket_s": 0, "floor": "0", "buckets": [], "fail": []}}).to_string(),
        ] {
            std::fs::write(&ckpt, bad_ckpt).unwrap();
            let mut after_corrupt = UsageFold::default();
            let folded_c = after_corrupt.read(&ledger, now, 60, retain_s, 0.0, 0.0).unwrap();
            assert_eq!(folded_c, rewritten.len() as u64);
            assert_eq!(after_corrupt.view(Some("codex"), &BTreeSet::new()).on("a@example.com", now - 300.0, now), 1000.0);
        }

        // 7. Forward-prune (since >= f.floor) resumes without refolding; rollback (since < f.floor) refolds!
        let mut fwd = UsageFold::default();
        let folded_fwd = fwd.read(&ledger, now + 60.0, 60, retain_s, 0.0, 0.0).unwrap();
        assert_eq!(folded_fwd, 0, "forward window move must resume without refolding");
        let mut back = UsageFold::default();
        let folded_back = back.read(&ledger, now - 600.0, 60, retain_s, 0.0, 0.0).unwrap();
        assert_eq!(folded_back, rewritten.len() as u64, "clock rollback / earlier floor must refold");

        // 8. Cold fold pacing at 2.0 MiB/s over ~600 KiB yields between 256 KiB chunks.
        let pace_dir = test_dir("usage-ckpt-pace");
        let pace_ledger = pace_dir.join("proxy-usage.jsonl");
        let pad = "p".repeat(220);
        let big_body: String = (0..1800)
            .map(|_| usage_req_line(now - 60.0, "codex", "a@example.com", "seat-a", (10, 5), false, &pad))
            .collect();
        assert!(big_body.len() > 550_000, "big ledger must span multiple 256 KiB pacing chunks");
        std::fs::write(&pace_ledger, &big_body).unwrap();
        let mut paced = UsageFold::default();
        let t0 = Instant::now();
        let folded_paced = paced.read(&pace_ledger, now, 60, retain_s, 0.0, 2.0).unwrap();
        let elapsed = t0.elapsed();
        assert_eq!(folded_paced, big_body.len() as u64);
        assert!(
            elapsed >= Duration::from_millis(120),
            "cold fold at 2.0 MiB/s over {} B must pace between chunks (took {elapsed:?})",
            big_body.len()
        );

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&fresh_dir);
        let _ = std::fs::remove_dir_all(&pace_dir);
    }

    #[test]
    fn append_history_streams_and_trims_over_16_mib_cap() {
        let dir = std::env::temp_dir().join(format!("t13639-codexbudget-hist-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".state")).unwrap();
        let history = dir.join(".state").join(HISTORY_NAME);
        let mut f = std::fs::File::create(&history).unwrap();
        f.set_len((16 << 20) + 1024).unwrap();
        f.seek(SeekFrom::End(0)).unwrap();
        let fresh = json!({"v": V, "id": "codex-budget:fresh", "ts": 1_800_000_000.0, "accounts": []});
        writeln!(f, "\n{fresh}").unwrap();
        drop(f);

        let budget = Budget::new(&dir, None, Arc::new(|_, _, _, _| unreachable!()));
        let new_line = json!({"v": V, "id": "codex-budget:new", "ts": 1_800_000_060.0, "accounts": []});
        let res = budget.append_history(&Settings::empty(), &new_line);
        let trimmed = fleetd_infra::fs::read_regular(&history).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&dir);

        assert!(res.is_ok(), "append_history over 16 MiB must stream and trim, not fail: {res:?}");
        let body = String::from_utf8_lossy(&trimmed);
        assert!(trimmed.len() < 4096, "history should trim down from >16 MiB, got {} B", trimmed.len());
        assert!(body.contains("codex-budget:fresh"), "kept recent row missing: {body}");
        assert!(body.contains("codex-budget:new"), "appended row missing: {body}");
    }

    #[test]
    fn a_weekly_reset_carries_the_last_measured_weight_so_a_mixed_pool_stays_sized() {
        let (t0, hour, reset1, reset2) = (1_000_000.0_f64, 3600.0, 1_000_000.0 + 60.0 * 3600.0, 1_000_000.0 + 60.0 * 3600.0 + 604_800.0);
        let mut fold = UsageState { bucket_s: 60, ..UsageState::default() };
        for (who, tokens) in [("team@example.com", 6_000_000.0), ("pro@example.com", 60_000_000.0)] {
            fold.buckets.entry(t0 as i64 + 30 * 3600).or_default().1.insert(("codex".into(), who.into(), "s".into()), tokens);
        }
        let none = BTreeSet::new();
        let view = LedgerView { state: Some(&fold), family: None, drop_accounts: &none };
        let entry = |who: &str, plan: &str| json!({"label": who, "member": format!("{:0>16x}", who.len() * 7 + who.as_bytes()[0] as usize), "proven": true, "plan": plan, "state": "ok",
            "windows": [{"label": "7d", "seconds": 604_800, "used_percent": 1.0, "reset_at": reset2}]});
        let pt = |at: f64, used: f64, reset: f64| (at, json!({"windows": [{"label": "7d", "used_percent": used, "reset_at": reset}]}));
        let mut series: Vec<(f64, Value)> = (0..60).map(|i| pt(t0 + i as f64 * hour, i as f64, reset1)).collect();
        series.push(pt(reset1 + 60.0, 0.0, reset2));
        series.push(pt(reset1 + 3600.0, 1.0, reset2));
        let now = reset1 + 3700.0;
        let cfg = PaceCfg::of(&Settings::from_doc(serde_json::Map::new()));
        let rows = |carry: f64| -> Vec<Value> {
            [("team@example.com", "team"), ("pro@example.com", "pro")].iter()
                .map(|(w, p)| runway_account(&cfg, (3.0, carry), &entry(w, p), &series, Some(&view), now, &Ok(()))).collect()
        };
        let members = |recs: &[Value]| -> Vec<Value> {
            recs.iter().map(|r| json!({"key": r["account"], "plan": r["plan"], "effective_plan": r["effective_plan"],
                "capacity_weight": r["tokens_per_pct"], "weight_source": r["weight_source"]})).collect()
        };
        let weights = BTreeMap::new();
        // today's behaviour (carry off): nothing measures, the pool refuses.
        let off = rows(0.0);
        assert!(off.iter().all(|r| r["tokens_per_pct"].is_null()), "{off:?}");
        let (sz, why) = crate::publisher::kernel::sizes(&members(&off), &weights);
        assert!(sz.is_empty() && why.as_deref().is_some_and(|w| w.contains("mixed plan sizes unproven")), "{why:?}");
        // the cure: each member carries its own last weight, marked carried with its age, and the pool is sized by them.
        let on = rows(604_800.0);
        assert!(on.iter().all(|r| r["weight_source"] == "carried" && r["weight_carried_age_s"].as_f64().unwrap() > 0.0), "{on:?}");
        let tpp = |i: usize| on[i]["tokens_per_pct"].as_f64().unwrap();
        assert!((tpp(0) - 6_000_000.0 / 59.0).abs() < 1.0 && (tpp(1) - 60_000_000.0 / 59.0).abs() < 1.0, "{on:?}");
        let (sz, why) = crate::publisher::kernel::sizes(&members(&on), &weights);
        assert!(why.is_none() && sz.len() == 2, "{why:?} {sz:?}");
        // too old to carry: the weight is dropped, never invented.
        assert!(rows(60.0).iter().all(|r| r["tokens_per_pct"].is_null()));
        // a member with no history never gets a weight.
        let fresh = runway_account(&cfg, (3.0, 604_800.0), &entry("new@example.com", "team"), &series[60..], Some(&view), now, &Ok(()));
        assert!(fresh["tokens_per_pct"].is_null() && fresh["weight_source"].is_null(), "{fresh:?}");
    }
}
