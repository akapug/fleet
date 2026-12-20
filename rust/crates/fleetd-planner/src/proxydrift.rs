//! WHAT A RUN JUDGES (proxydrift.*), from this rung's own fold of the proxy-usage day files (`proxy-usage-<UTC day>.jsonl`
//! in the fleet global dir, the appended bytes only after the first read): per seat and `proxydrift.bucket_s` bucket, the
//! calls, own 429s (a 429 whose body is no upstream overload), calls with input, input, cached input, overloads (a failed
//! body matching `proxydrift.overload_patterns`), hangs (latency past `proxydrift.hang_ms` or a `proxydrift.hang_statuses`
//! status) and slow first tokens (past `proxydrift.ttft_ms`, of the timed ones).
//!   - 429: a `proxydrift.window_s` of at least `proxydrift.min_calls` calls whose own-429 share is over
//!   max(`proxydrift.rate429_floor_pct`, its `proxydrift.baseline_s` baseline x `proxydrift.rate429_factor`) (rising) or
//!   over `proxydrift.err_share_ceiling` (steady high).
//!   - overload, hang, ttft over their short windows (`proxydrift.overload_window_s`, `proxydrift.hang_window_s`) with
//!   `proxydrift.short_min_calls` calls and `proxydrift.short_min_hits` hits, over max(floor, baseline x
//!   `proxydrift.short_factor`) or their ceiling; an alarm on holds while its share stays over its bar x
//!   `proxydrift.short_clear_ratio`.
//!   - cache: a window of `proxydrift.min_calls` calls with input whose hit rate is more than `proxydrift.cache_drop_points`
//!   under the baseline's.
//!   - collector: the newest ledger request of a `proxydrift.collector_providers` seat more than `proxydrift.collector_lag_s`
//!   ahead of the collector's newest row (`proxydrift.collector_dir`); when `proxydrift.remedy_enabled`, one
//!   `proxydrift.collector_unit` start, and a row if it did not hold.
//!
//! WHEN AND HOW IT SAYS SO. Every pass once `proxydrift.every_s` has passed since the rung last ran. One row per (seat, kind)
//! transition into alarm and one when it clears, to `proxydrift.room` through the pass's notice door when
//! `proxywatch.outbox_enabled`; a row the door did not take stays owed in the latch (`proxy_drift.alarms`). With
//! `proxydrift.enabled` off the sample says so (`off`), never an old reading.

use crate::settings::Settings;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

pub const KEY: &str = "proxy_drift";
const RATE: &str = "429";
const CACHE: &str = "cache";
const COLLECTOR: &str = "collector";
const COLLECTOR_SEAT: &str = "morph-eval-collect";
const RISING: &str = "rising";
const CEILING: &str = "ceiling";
const TAIL_BYTES: u64 = 65536;
const CALLS: usize = 0;
const OWN429: usize = 1;
const WITH_INPUT: usize = 2;
const INPUT: usize = 3;
const CACHED: usize = 4;
const OVERLOAD: usize = 5;
const HANG: usize = 6;
const TTFT_SLOW: usize = 7;
const TTFT_SEEN: usize = 8;
type Slots = [f64; 9];
/// The short-window rules: kind, counted slot, out-of slot, window, floor and ceiling settings, what a counted call did.
const SHORT: [(&str, usize, usize, &str, &str, &str, &str); 3] = [
    ("overload", OVERLOAD, CALLS, "proxydrift.overload_window_s", "proxydrift.overload_floor_pct", "proxydrift.overload_ceiling_pct",
     "were refused by an overloaded upstream"),
    ("hang", HANG, CALLS, "proxydrift.hang_window_s", "proxydrift.hang_floor_pct", "proxydrift.hang_ceiling_pct", "hung"),
    ("ttft", TTFT_SLOW, TTFT_SEEN, "proxydrift.hang_window_s", "proxydrift.ttft_floor_pct", "proxydrift.ttft_ceiling_pct",
     "waited too long for a first token"),
];

fn head(kind: &str) -> &'static str {
    match kind {
        RATE => "PROXY-429",
        CACHE => "PROXY-CACHE",
        COLLECTOR => "MORPH-COLLECTOR-STALE",
        "overload" => "PROXY-OVERLOAD",
        "hang" => "PROXY-HANG",
        _ => "PROXY-TTFT",
    }
}

fn why_words(w: &str) -> &'static str {
    if w == CEILING { "steady high (ceiling)" } else { "rising vs baseline" }
}

fn n(s: &Settings, key: &str, shipped: f64) -> f64 {
    s.number(key).filter(|x| x.is_finite()).unwrap_or(shipped)
}

fn on(s: &Settings, key: &str) -> bool {
    s.get(key) != Value::Bool(false)
}

fn iso(at: Option<f64>) -> String {
    at.map_or_else(|| "?".into(), crate::clock::utc_stamp)
}

fn pct(a: f64, b: f64) -> Option<f64> {
    (b > 0.0).then(|| (10000.0 * a / b).round() / 100.0)
}

/// The UTC day of an epoch as `YYYY-MM-DD` (civil from days).
fn utc_day(at: f64) -> String {
    let (y, m, d) = fleetd_infra::time::civil_from_days((at / 86400.0).floor() as i64);
    format!("{y:04}-{m:02}-{d:02}")
}

struct Rules {
    overload: Vec<String>,
    hang_ms: f64,
    hang_statuses: BTreeSet<i64>,
    ttft_ms: f64,
}

impl Rules {
    fn of(s: &Settings) -> Rules {
        Rules { overload: s.words("proxydrift.overload_patterns").iter().map(|w| w.to_lowercase()).filter(|w| !w.trim().is_empty()).collect(),
                hang_ms: n(s, "proxydrift.hang_ms", 120_000.0), ttft_ms: n(s, "proxydrift.ttft_ms", 20_000.0),
                hang_statuses: s.words("proxydrift.hang_statuses").iter().filter_map(|w| w.trim().parse().ok()).collect() }
    }

    fn count(&self, slots: &mut Slots, row: &Value) {
        slots[CALLS] += 1.0;
        let failed = row["failed"].as_bool().unwrap_or(false);
        let fail = row["fail"].as_object().filter(|_| failed);
        let status = fail.and_then(|f| f.get("status_code")).and_then(Value::as_i64);
        let overload = fail.is_some_and(|f| {
            let body = match f.get("body") {
                Some(Value::String(t)) => t.to_lowercase(),
                Some(Value::Null) | None => String::new(),
                Some(other) => other.to_string().to_lowercase(),
            };
            self.overload.iter().any(|w| body.contains(w.as_str()))
        });
        if overload {
            slots[OVERLOAD] += 1.0;
        } else if status == Some(429) {
            slots[OWN429] += 1.0;
        }
        let latency = row["latency_ms"].as_f64();
        if status.is_some_and(|c| self.hang_statuses.contains(&c)) || (self.hang_ms > 0.0 && latency.is_some_and(|l| l > self.hang_ms)) {
            slots[HANG] += 1.0;
        }
        if let Some(t) = row["ttft_ms"].as_f64().filter(|t| *t > 0.0) {
            slots[TTFT_SEEN] += 1.0;
            if self.ttft_ms > 0.0 && t > self.ttft_ms {
                slots[TTFT_SLOW] += 1.0;
            }
        }
        let input = &row["token_breakdown"]["input"];
        let inp = input["total_tokens"].as_f64().unwrap_or(0.0);
        if inp > 0.0 {
            slots[WITH_INPUT] += 1.0;
            slots[INPUT] += inp;
            slots[CACHED] += input["cache_read_tokens"].as_f64().unwrap_or(0.0);
        }
    }
}

/// The rung's own fold of the proxy-usage day files: health slots per bucket and seat, each seat's newest request and route.
#[derive(Default)]
pub struct Fold {
    files: BTreeMap<PathBuf, ((u64, u64), u64)>,
    health: BTreeMap<i64, BTreeMap<String, Slots>>,
    newest: BTreeMap<String, f64>,
    route: BTreeMap<String, (Option<String>, Option<String>)>,
    shape: String,
}

impl Fold {
    /// Fold the day files' appended bytes from `since` on: whole lines only; a file replaced or cut short is read again.
    fn read(&mut self, root: &Path, s: &Settings, since: f64, now: f64) -> Result<usize, String> {
        use std::io::{Read, Seek, SeekFrom};
        use std::os::unix::fs::MetadataExt;
        if !since.is_finite() || !now.is_finite() {
            return Err("proxydrift: non-finite clock or window bound".into());
        }
        let bucket = n(s, "proxydrift.bucket_s", 300.0).max(1.0) as i64;
        let rules = Rules::of(s);
        let shape = format!("{bucket}|{:?}|{}|{:?}|{}", rules.overload, rules.hang_ms, rules.hang_statuses, rules.ttft_ms);
        if shape != self.shape {
            *self = Fold { shape, ..Fold::default() };
        }
        let mut day = since;
        let mut files = Vec::new();
        while day <= now + 86400.0 && files.len() < 400 {
            files.push(root.join(format!("proxy-usage-{}.jsonl", utc_day(day))));
            let next = day + 86400.0;
            if next <= day {
                break;
            }
            day = next;
        }
        files.dedup();
        let active_files: BTreeSet<PathBuf> = files.iter().cloned().collect();
        let mut rows = 0;
        for path in files {
            // fail-open-allow: a day file not written yet is no rows of that day; any other failure is the rung's reason
            let opened = fleetd_infra::fs::open_no_follow(&path, std::fs::OpenOptions::new().read(true), true)
                .and_then(|f| f.metadata().map(|m| (f, m)));
            let (mut f, meta) = match opened {
                Ok(got) => got,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    self.files.remove(&path);
                    continue;
                }
                Err(e) => return Err(format!("{} did not read ({e})", path.display())),
            };
            let id = (meta.dev(), meta.ino());
            let from = match self.files.get(&path) {
                Some((held, off)) if *held == id && *off <= meta.len() => *off,
                _ => 0,
            };
            if meta.len() == from {
                continue;
            }
            f.seek(SeekFrom::Start(from)).map_err(|e| format!("{} did not read ({e})", path.display()))?;
            let mut buf = Vec::new();
            f.take(meta.len().saturating_sub(from)).read_to_end(&mut buf).map_err(|e| format!("{} did not read ({e})", path.display()))?;
            let Some(end) = buf.iter().rposition(|b| *b == b'\n') else { continue };
            for line in buf[..end].split(|b| *b == b'\n') {
                let Ok(row) = fleetd_infra::json::decode::<Value>(line) else { continue };
                if row["kind"] != "request" || row["v"] != 1 {
                    continue;
                }
                let Some(at) = row["at"].as_f64().or_else(|| row["ts"].as_f64()).filter(|a| *a >= since && *a > 0.0) else { continue };
                let seat = row["seat"].as_str().unwrap_or("?").to_owned();
                let start = (at as i64).div_euclid(bucket) * bucket;
                rules.count(self.health.entry(start).or_default().entry(seat.clone()).or_insert([0.0; 9]), &row);
                if at > self.newest.get(&seat).copied().unwrap_or(0.0) {
                    self.newest.insert(seat.clone(), at);
                    self.route.insert(seat, (row["provider"].as_str().map(str::to_owned), row["model"].as_str().map(str::to_owned)));
                }
                rows += 1;
            }
            self.files.insert(path, (id, from + end as u64 + 1));
        }
        let floor = (since as i64).div_euclid(bucket).saturating_sub(1).saturating_mul(bucket);
        self.health.retain(|start, _| *start >= floor);
        self.newest.retain(|_, at| *at >= floor as f64);
        self.route.retain(|seat, _| self.newest.contains_key(seat));
        self.files.retain(|p, _| active_files.contains(p));
        Ok(rows)
    }

    /// {seat: slots} over the buckets that overlap (t0, t1].
    fn sum(&self, t0: f64, t1: f64, bucket: f64) -> BTreeMap<String, Slots> {
        let mut out: BTreeMap<String, Slots> = BTreeMap::new();
        for (start, seats) in self.health.range(((t0 - bucket).floor() as i64 + 1)..=(t1.floor() as i64)) {
            if (*start as f64) + bucket <= t0 {
                continue;
            }
            for (seat, row) in seats {
                let got = out.entry(seat.clone()).or_insert([0.0; 9]);
                for (i, x) in row.iter().enumerate() {
                    got[i] += x;
                }
            }
        }
        out
    }
}

fn tail_rows(path: &Path) -> Vec<Value> {
    let Ok((raw, cut)) = fleetd_infra::fs::read_no_follow(path, TAIL_BYTES, true) else { return Vec::new() };
    let mut lines: Vec<&[u8]> = raw.split(|b| *b == b'\n').collect();
    if cut && !lines.is_empty() {
        lines.remove(0);
    }
    lines.into_iter().rev().filter_map(|l| fleetd_infra::json::decode::<Value>(l).ok()).filter(Value::is_object).collect()
}

fn collector_reading(dir: &Path) -> (Option<f64>, Option<f64>) {
    let mut days: Vec<String> = std::fs::read_dir(dir.join("usage")).map(|rd| {
        rd.flatten().filter_map(|e| e.file_name().into_string().ok()).filter(|n| n.len() == 16 && n.ends_with(".jsonl")).collect()
    }).unwrap_or_default();
    days.sort();
    let mut newest = None;
    for name in days.iter().rev().take(2) {
        newest = tail_rows(&dir.join("usage").join(name)).iter().find_map(|r| r["timestamp"].as_str().and_then(fleetd_infra::time::parse_ts_epoch));
        if newest.is_some() {
            break;
        }
    }
    let last_pass = tail_rows(&dir.join("collect-log.jsonl")).iter().find_map(|r| r["ts"].as_f64());
    (newest, last_pass)
}

/// The drift rung's held state across passes: its fold and when it last ran.
#[derive(Default)]
pub struct Drift {
    fold: Fold,
    pub last_run: Option<f64>,
}

/// One notice door: (room, text, key) -> taken or why not.
pub type Post<'a> = &'a dyn Fn(&str, &str, &str) -> Result<(), String>;

impl Drift {
    /// Whether this pass runs the rung: never run, or `proxydrift.every_s` since it last ran.
    pub fn due(&self, s: &Settings, now: f64) -> bool {
        self.last_run.is_none_or(|t| now - t >= n(s, "proxydrift.every_s", 300.0))
    }

    /// The rung: judge, act on new alarms, post each transition once -> the `proxy_drift` sample, stamped `now`.
    pub fn run(&mut self, root: &Path, s: &Settings, prior: Option<&Value>, now: f64, post: Post, start: &dyn Fn(&str) -> Option<String>) -> Value {
        self.last_run = Some(now);
        let window = n(s, "proxydrift.window_s", 3600.0);
        let base = n(s, "proxydrift.baseline_s", 86400.0);
        if !on(s, "proxydrift.enabled") {
            return json!({"ts": now, "off": true, "why": "proxydrift.enabled is off: nothing is judged", "window_s": window, "baseline_s": base});
        }
        let short = SHORT.iter().map(|r| n(s, r.3, 900.0)).fold(window, f64::max);
        let ledger_why = self.fold.read(root, s, now - short - base, now).err();
        let prior_alarms = prior.and_then(|p| p["alarms"].as_object()).cloned().unwrap_or_default();
        let held: BTreeSet<String> = prior_alarms.iter().filter(|(_, a)| a.is_object() && a["clearing"] != true).map(|(k, _)| k.clone()).collect();
        let (alarms, seats, collector) = self.judge(root, s, now, &held);
        let mut latch = Map::new();
        let mut offers: Vec<(String, &str, String)> = Vec::new();
        for (key, alarm) in &alarms {
            let was = prior_alarms.get(key).filter(|a| a.is_object() && a["clearing"] != true);
            let mut entry = was.cloned().unwrap_or_else(|| json!({"since": now, "posted": false}));
            for (k, v) in alarm.as_object().into_iter().flatten() {
                entry[k] = v.clone();
            }
            if was.is_none() {
                let (said, acted) = remedy(s, alarm, start);
                entry["remedy"] = json!(said);
                if acted {
                    entry["remedy_at"] = json!(now);
                }
            }
            if entry["posted"] != true {
                offers.push((key.clone(), "on", text(s, &entry, "on", entry["remedy"].as_str())));
            } else if was.is_some() && entry["remedy_at"].is_number() && entry["unheld"] != true && entry["kind"] == COLLECTOR {
                offers.push((key.clone(), "unheld", text(s, &entry, "unheld", None)));
            }
            latch.insert(key.clone(), entry);
        }
        for (key, was) in &prior_alarms {
            if alarms.contains_key(key) || !was.is_object() || was["posted"] != true {
                continue;
            }
            let mut clearing = was.clone();
            clearing["clearing"] = json!(true);
            let kind = was["kind"].as_str().unwrap_or_default();
            let seat = was["seat"].as_str().unwrap_or_default();
            let fig = if kind == COLLECTOR { collector.clone().unwrap_or(Value::Null) }
                      else if SHORT.iter().any(|r| r.0 == kind) { seats[seat][kind].clone() }
                      else { seats.get(seat).cloned().unwrap_or(Value::Null) };
            for (k, v) in fig.as_object().into_iter().flatten() {
                if k != "alarm" && !v.is_null() && !(kind != COLLECTOR && SHORT.iter().any(|r| r.0 == k)) {
                    clearing[k] = v.clone();
                }
            }
            offers.push((key.clone(), "clear", text(s, &clearing, "clear", None)));
            latch.insert(key.clone(), clearing);
        }
        let mut post_why = Vec::new();
        let outbox = on(s, "proxywatch.outbox_enabled");
        if !outbox && !offers.is_empty() {
            post_why.push("proxywatch.outbox_enabled is off: nothing posts".to_owned());
        }
        let room = s.get("proxydrift.room").as_str().filter(|r| !r.is_empty()).unwrap_or("seats").to_owned();
        for (key, phase, body) in offers.into_iter().filter(|_| outbox) {
            let since = latch[&key]["since"].as_f64().unwrap_or(now);
            match post(&room, &body, &format!("drift|{key}|{phase}|{since}")) {
                Ok(()) => match phase {
                    "on" => latch[&key]["posted"] = json!(true),
                    "unheld" => latch[&key]["unheld"] = json!(true),
                    _ => { latch.remove(&key); }
                },
                Err(why) => post_why.push(format!("drift|{key}|{phase}: {why}")),
            }
        }
        json!({"ts": now, "alarms": latch, "seats": seats, "collector": collector, "ledger_why": ledger_why,
               "post_why": if post_why.is_empty() { Value::Null } else { json!(post_why.join("; ")) },
               "window_s": window, "baseline_s": base})
    }

    fn judge(&self, root: &Path, s: &Settings, now: f64, held: &BTreeSet<String>) -> (BTreeMap<String, Value>, Map<String, Value>, Option<Value>) {
        let bucket = n(s, "proxydrift.bucket_s", 300.0).max(1.0);
        let (window, base) = (n(s, "proxydrift.window_s", 3600.0), n(s, "proxydrift.baseline_s", 86400.0));
        let least = n(s, "proxydrift.min_calls", 200.0);
        let (floor, factor) = (n(s, "proxydrift.rate429_floor_pct", 5.0), n(s, "proxydrift.rate429_factor", 2.0));
        let drop = n(s, "proxydrift.cache_drop_points", 2.0);
        let ceiling = n(s, "proxydrift.err_share_ceiling", 15.0);
        let recent = self.fold.sum(now - window, now, bucket);
        let before = self.fold.sum(now - window - base, now - window, bucket);
        let mut alarms = BTreeMap::new();
        let mut seats = Map::new();
        for (seat, got) in &recent {
            let prior = before.get(seat).copied().unwrap_or([0.0; 9]);
            let fig = json!({"calls": got[CALLS], "share429": pct(got[OWN429], got[CALLS]), "hit": pct(got[CACHED], got[INPUT]),
                             "base_calls": prior[CALLS],
                             "base_share429": if prior[CALLS] >= least { pct(prior[OWN429], prior[CALLS]) } else { None },
                             "base_hit": if prior[WITH_INPUT] >= least { pct(prior[CACHED], prior[INPUT]) } else { None }});
            if got[CALLS] >= least {
                let share = fig["share429"].as_f64().unwrap_or(0.0);
                let bar = floor.max(fig["base_share429"].as_f64().unwrap_or(0.0) * factor);
                let why: Vec<&str> = [(RISING, share > bar), (CEILING, share > ceiling)].into_iter().filter(|w| w.1).map(|w| w.0).collect();
                if !why.is_empty() {
                    let mut a = fig.clone();
                    a["seat"] = json!(seat); a["kind"] = json!(RATE); a["bar"] = json!((bar * 100.0).round() / 100.0);
                    a["ceiling"] = json!(ceiling); a["why"] = json!(why);
                    alarms.insert(format!("{seat}|{RATE}"), a);
                }
            }
            if let (true, Some(hit), Some(base_hit)) = (got[WITH_INPUT] >= least, fig["hit"].as_f64(), fig["base_hit"].as_f64()) {
                if hit < base_hit - drop {
                    let mut a = fig.clone();
                    a["seat"] = json!(seat); a["kind"] = json!(CACHE); a["drop"] = json!(drop);
                    a["input"] = json!(got[INPUT]); a["with_input"] = json!(got[WITH_INPUT]);
                    alarms.insert(format!("{seat}|{CACHE}"), a);
                }
            }
            seats.insert(seat.clone(), fig);
        }
        self.judge_short(s, now, &mut alarms, &mut seats, held);
        let collector = self.collector(root, s);
        if let Some(c) = collector.as_ref().filter(|c| c["alarm"] == true) {
            let mut a = c.clone();
            a["seat"] = json!(COLLECTOR_SEAT);
            a["kind"] = json!(COLLECTOR);
            alarms.insert(format!("{COLLECTOR_SEAT}|{COLLECTOR}"), a);
        }
        (alarms, seats, collector)
    }

    fn judge_short(&self, s: &Settings, now: f64, alarms: &mut BTreeMap<String, Value>, seats: &mut Map<String, Value>, held: &BTreeSet<String>) {
        let bucket = n(s, "proxydrift.bucket_s", 300.0).max(1.0);
        let (least, base_least) = (n(s, "proxydrift.short_min_calls", 20.0), n(s, "proxydrift.min_calls", 200.0));
        let hits_least = n(s, "proxydrift.short_min_hits", 5.0);
        let clear = n(s, "proxydrift.short_clear_ratio", 0.5);
        let (base, factor) = (n(s, "proxydrift.baseline_s", 86400.0), n(s, "proxydrift.short_factor", 3.0));
        for (kind, hit, out_of, window_key, floor_key, ceiling_key, _) in SHORT {
            let window = n(s, window_key, 900.0);
            let recent = self.fold.sum(now - window, now, bucket);
            let before = self.fold.sum(now - window - base, now - window, bucket);
            let (floor, ceiling) = (n(s, floor_key, 0.0), n(s, ceiling_key, 100.0));
            for (seat, got) in &recent {
                let prior = before.get(seat).copied().unwrap_or([0.0; 9]);
                let (cnt, b_cnt) = (got[out_of], prior[out_of]);
                let route = self.fold.route.get(seat).cloned().unwrap_or((None, None));
                let base_share = if b_cnt >= base_least { pct(prior[hit], b_cnt) } else { None };
                let bar = floor.max(base_share.unwrap_or(0.0) * factor);
                let share = pct(got[hit], cnt);
                let fig = json!({"n": cnt, "hits": got[hit], "share": share, "base_n": b_cnt, "base_share": base_share,
                                 "window_s": window, "provider": route.0, "model": route.1,
                                 "bar": (bar * 100.0).round() / 100.0, "ceiling": ceiling});
                let entry = seats.entry(seat.clone()).or_insert_with(|| json!({}));
                entry[kind] = fig.clone();
                let key = format!("{seat}|{kind}");
                let alarm = |why: Vec<&str>, thin: bool| {
                    let mut a = fig.clone();
                    a["seat"] = json!(seat); a["kind"] = json!(kind); a["why"] = json!(why);
                    if thin { a["thin"] = json!(true); }
                    a
                };
                if cnt < least {
                    if held.contains(&key) && cnt > 0.0 {
                        alarms.insert(key, alarm(vec![RISING], true));
                    }
                    continue;
                }
                let share = share.unwrap_or(0.0);
                let why: Vec<&str> = if held.contains(&key) && got[hit] > 0.0 && share > bar * clear {
                    [(RISING, share > bar * clear), (CEILING, share > ceiling * clear)].into_iter().filter(|w| w.1).map(|w| w.0).collect()
                } else if got[hit] < hits_least {
                    continue;
                } else {
                    [(RISING, share > bar), (CEILING, share > ceiling)].into_iter().filter(|w| w.1).map(|w| w.0).collect()
                };
                if !why.is_empty() {
                    alarms.insert(key, alarm(why, false));
                }
            }
        }
    }

    fn collector(&self, root: &Path, s: &Settings) -> Option<Value> {
        let wanted: BTreeSet<String> = s.words("proxydrift.collector_providers").iter().map(|w| w.to_lowercase()).collect();
        if wanted.is_empty() {
            return None;
        }
        let ledger_newest = self.fold.newest.iter()
            .filter(|(seat, _)| self.fold.route.get(*seat).and_then(|r| r.0.as_deref()).is_some_and(|p| wanted.contains(&p.to_lowercase())))
            .map(|(_, at)| *at).fold(None, |m: Option<f64>, x| Some(m.map_or(x, |m| m.max(x))))?;
        let dir = s.get("proxydrift.collector_dir").as_str().unwrap_or("{global}/eval").replace("{global}", &root.display().to_string());
        let (newest, last_pass) = collector_reading(Path::new(&dir));
        let lag = newest.map(|c| ledger_newest - c);
        let bar = n(s, "proxydrift.collector_lag_s", 900.0);
        Some(json!({"ledger_newest": ledger_newest, "collector_newest": newest, "last_pass": last_pass,
                    "lag_s": lag.map(|l| (l * 10.0).round() / 10.0), "bar_s": bar, "alarm": lag.is_none_or(|l| l > bar)}))
    }
}

fn remedy(s: &Settings, alarm: &Value, start: &dyn Fn(&str) -> Option<String>) -> (Option<String>, bool) {
    match alarm["kind"].as_str().unwrap_or_default() {
        COLLECTOR => {
            let unit = s.get("proxydrift.collector_unit").as_str().unwrap_or_default().to_owned();
            let command = format!("systemctl --user start {unit}");
            if !on(s, "proxydrift.remedy_enabled") {
                return (Some(format!("Remedy owed by hand (proxydrift.remedy_enabled is off): {command}")), false);
            }
            match start(&unit) {
                Some(why) => (Some(format!("Remedy refused ({why}): {command} by hand")), false),
                None => (Some(format!("Remedy applied: started {unit}; the next pass re-checks it")), true),
            }
        }
        "overload" => (Some("The upstream refused, not our rate limit: nothing here acts".into()), false),
        _ => (None, false),
    }
}

/// Start the collector's unit without waiting: None, or why it did not start.
pub fn start_unit(unit: &str) -> Option<String> {
    if unit.is_empty() {
        return Some("proxydrift.collector_unit names no unit".into());
    }
    let mut cmd = std::process::Command::new("systemctl");
    cmd.args(["--user", "start", "--no-block", unit]);
    match fleetd_infra::child::capped(&mut cmd, None, std::time::Duration::from_secs(30), 64 << 10) {
        Err(e) => Some(e.to_string()),
        Ok(got) if !got.finished() => Some("systemctl timed out after 30s".into()),
        Ok(got) if got.code() == Some(0) => None,
        Ok(got) => Some(String::from_utf8_lossy(if got.err.is_empty() { &got.out } else { &got.err }).trim().chars().take(200).collect()),
    }
}

fn f(a: &Value, k: &str) -> f64 {
    a[k].as_f64().unwrap_or(0.0)
}

fn lead(a: &Value, phase: &str) -> String {
    if phase == "clear" {
        return String::new();
    }
    let why: Vec<&str> = a["why"].as_array().map(|w| w.iter().filter_map(Value::as_str).collect()).unwrap_or_else(|| vec![RISING]);
    let said: Vec<&str> = [CEILING, RISING].into_iter().filter(|w| why.contains(w)).map(why_words).collect();
    format!("{}: ", said.join(" and "))
}

fn text(s: &Settings, a: &Value, phase: &str, remedy: Option<&str>) -> String {
    let kind = a["kind"].as_str().unwrap_or_default();
    let seat = a["seat"].as_str().unwrap_or_default();
    let window = fleetd_infra::time::age_m_hm(n(s, "proxydrift.window_s", 3600.0));
    let base = fleetd_infra::time::age_m_hm(n(s, "proxydrift.baseline_s", 86400.0));
    let said = if kind == COLLECTOR {
        let behind = match a["collector_newest"].as_f64() {
            None => "collector holds no row at all".to_owned(),
            Some(c) if f(a, "lag_s") > f(a, "bar_s") => format!("collector's newest row is {}, {} behind (bar {})", iso(Some(c)), fleetd_infra::time::age_m_hm(f(a, "lag_s")), fleetd_infra::time::age_m_hm(f(a, "bar_s"))),
            Some(c) => format!("collector's newest row is {}, in step", iso(Some(c))),
        };
        format!("the proxy-usage ledger holds Morph requests to {}; the {behind}; its last logged pass {}", iso(a["ledger_newest"].as_f64()), iso(a["last_pass"].as_f64()))
    } else if let Some(rule) = SHORT.iter().find(|r| r.0 == kind) {
        let did = match kind {
            "hang" => format!("hung (ran past {}, or ended {})", fleetd_infra::time::age_hm(n(s, "proxydrift.hang_ms", 120_000.0) / 1000.0),
                              Some(s.words("proxydrift.hang_statuses").join("/")).filter(|t| !t.is_empty()).unwrap_or_else(|| "no status".into())),
            "ttft" => format!("waited past {} for a first token", fleetd_infra::time::age_hm(n(s, "proxydrift.ttft_ms", 20_000.0) / 1000.0)),
            _ => rule.6.to_owned(),
        };
        let route: Vec<&str> = [a["provider"].as_str(), a["model"].as_str()].into_iter().flatten().collect();
        let route = if route.is_empty() { "route unread".to_owned() } else { route.join("/") };
        format!("{}{route}: {:.1}% of {} {} in the last {} {did} (ceiling {:.1}%; its own {base} baseline {} on {}, rising bar {:.1}%)",
                lead(a, phase), f(a, "share"), f(a, "n") as i64, if kind == "ttft" { "timed calls" } else { "calls" }, fleetd_infra::time::age_m_hm(f(a, "window_s")),
                f(a, "ceiling"), a["base_share"].as_f64().map_or("unjudged".into(), |b| format!("{b:.1}%")), f(a, "base_n") as i64, f(a, "bar"))
    } else if kind == RATE {
        format!("{}{:.1}% of {} calls in the last {window} were our own 429 (ceiling {:.1}%; its own {base} baseline {} on {} calls, rising bar {:.1}%)",
                lead(a, phase), f(a, "share429"), f(a, "calls") as i64, f(a, "ceiling"),
                a["base_share429"].as_f64().map_or("unjudged".into(), |b| format!("{b:.1}%")), f(a, "base_calls") as i64, f(a, "bar"))
    } else {
        format!("cache hit {:.1}% over {} calls with input in the last {window}, {:.1} points under its own {base} baseline {:.1}% (bar {:.1} points)",
                f(a, "hit"), f(a, "with_input") as i64, f(a, "base_hit") - f(a, "hit"), f(a, "base_hit"), f(a, "drop"))
    };
    match phase {
        "on" => format!("[ACT] {} {seat}: {said}.{}", head(kind), remedy.map_or(String::new(), |r| format!(" {r}."))),
        "unheld" => format!("[ACT] {} {seat}: the remedy did not hold: {said}. Still behind after the start at {}; is its timer on? (systemctl --user status {})",
                            head(kind), iso(a["remedy_at"].as_f64()), s.get("proxydrift.collector_unit").as_str().unwrap_or_default().replace(".service", ".timer")),
        _ => format!("[FYI] {} {seat} cleared (alarm since {}): {said}", head(kind), iso(a["since"].as_f64())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utc_day_names_the_civil_day() {
        assert_eq!(utc_day(1_797_532_800.0), "2026-12-17");
        assert_eq!(utc_day(0.0), "1970-01-01");
    }

    #[test]
    fn fold_prunes_retired_seats_and_out_of_window_day_files() {
        use std::io::Write as _;
        let dir = std::env::temp_dir().join(format!("fleetd-proxydrift-prune-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let settings = Settings::empty();

        let day1 = 1_797_336_000.0;
        let p1 = dir.join(format!("proxy-usage-{}.jsonl", utc_day(day1)));
        {
            let mut f = std::fs::File::create(&p1).unwrap();
            for i in 0..10 {
                let row = json!({
                    "kind": "request", "v": 1, "at": day1 + i as f64,
                    "seat": format!("retired-{i}"), "provider": "morph", "model": "m1", "failed": false
                });
                writeln!(f, "{row}").unwrap();
            }
        }

        let mut fold = Fold::default();
        let count1 = fold.read(&dir, &settings, day1 - 3600.0, day1 + 60.0).unwrap();
        assert_eq!(count1, 10);
        assert_eq!(fold.newest.len(), 10);
        assert_eq!(fold.route.len(), 10);
        assert!(fold.files.contains_key(&p1));

        let day4 = day1 + 3.0 * 86_400.0;
        let p4 = dir.join(format!("proxy-usage-{}.jsonl", utc_day(day4)));
        {
            let mut f = std::fs::File::create(&p4).unwrap();
            let row = json!({
                "kind": "request", "v": 1, "at": day4,
                "seat": "active-seat", "provider": "morph", "model": "m2", "failed": false
            });
            writeln!(f, "{row}").unwrap();
        }

        let count2 = fold.read(&dir, &settings, day4 - 86_400.0, day4 + 60.0).unwrap();
        assert_eq!(count2, 1);
        assert_eq!(fold.newest.keys().cloned().collect::<Vec<_>>(), vec!["active-seat".to_owned()]);
        assert_eq!(fold.route.keys().cloned().collect::<Vec<_>>(), vec!["active-seat".to_owned()]);
        assert!(!fold.files.contains_key(&p1), "aged-out day file cursor must be evicted even while file stays on disk");
        assert!(fold.files.contains_key(&p4));

        // Removing an in-window day file must also drop its cursor from fold.files.
        std::fs::remove_file(&p4).unwrap();
        let count3 = fold.read(&dir, &settings, day4 - 86_400.0, day4 + 120.0).unwrap();
        assert_eq!(count3, 0);
        assert!(!fold.files.contains_key(&p4));

        // Non-finite clock/window bounds fail cleanly without spinning.
        assert!(fold.read(&dir, &settings, f64::NEG_INFINITY, day4).is_err());
        assert!(fold.read(&dir, &settings, day4 - 3600.0, f64::NAN).is_err());
        assert!(fold.read(&dir, &settings, day4 - 3600.0, f64::INFINITY).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
