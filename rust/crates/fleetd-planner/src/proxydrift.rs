//! WHAT A RUN JUDGES (proxydrift.*), from this rung's own fold of the proxy-usage day files (`proxy-usage-<UTC day>.jsonl`
//! in the fleet global dir, the appended bytes only after the first read): per seat and `proxydrift.bucket_s` bucket, the
//! calls, own 429s (a 429 whose body is no upstream overload), calls with input, input, cached input, overloads (a failed
//! body matching `proxydrift.overload_patterns`), hangs (latency past `proxydrift.hang_ms` or a `proxydrift.hang_statuses`
//! status) and slow first tokens (past `proxydrift.ttft_ms`, of the timed ones).
//!   - 429: a `proxydrift.window_s` of at least `proxydrift.min_calls` calls whose own-429 share is over
//!     max(`proxydrift.rate429_floor_pct`, its `proxydrift.baseline_s` baseline x `proxydrift.rate429_factor`) (rising) or
//!     over `proxydrift.err_share_ceiling` (steady high).
//!   - overload, hang, ttft over their short windows (`proxydrift.overload_window_s`, `proxydrift.hang_window_s`) with
//!     `proxydrift.short_min_calls` calls and `proxydrift.short_min_hits` hits, over max(floor, baseline x
//!     `proxydrift.short_factor`) or their ceiling; an alarm on holds while its share stays over its bar x
//!     `proxydrift.short_clear_ratio`.
//!   - cache: a window of `proxydrift.min_calls` calls with input whose hit rate is more than `proxydrift.cache_drop_points`
//!     under the baseline's.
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
/// Minimum seconds between drift-rung evaluations across proxywatch passes.
const EVERY_S: f64 = 300.0;
/// Bucket width (seconds) for folding per-seat proxy-usage request counters.
const BUCKET_S: i64 = 300;
/// Recent evaluation window (seconds) for 429-share and cache-hit drift.
const WINDOW_S: f64 = 3600.0;
/// Prior baseline window (seconds) immediately preceding the recent window.
const BASELINE_S: f64 = 86_400.0;
/// Minimum calls required in a window before judging 429 or cache-hit drift.
const MIN_CALLS: f64 = 200.0;
/// Own-429 share floor (%) below which no rising alarm triggers regardless of baseline.
const RATE429_FLOOR_PCT: f64 = 5.0;
/// Multiple of baseline own-429 share required to trigger a rising 429 alarm.
const RATE429_FACTOR: f64 = 2.0;
/// Steady own-429 share ceiling (%) that triggers an alarm regardless of baseline.
const ERR_SHARE_CEILING: f64 = 15.0;
/// Percentage-point drop in cache-hit rate under baseline required to alarm.
const CACHE_DROP_POINTS: f64 = 2.0;
/// Substrings in failed response bodies that classify an error as upstream overload.
const OVERLOAD_PATTERNS: [&str; 2] = ["overload", "temporarily unavailable"];
/// Short evaluation window (seconds) for upstream-overload alarms.
const OVERLOAD_WINDOW_S: f64 = 900.0;
/// Minimum upstream-overload share (%) before raising a rising overload alarm.
const OVERLOAD_FLOOR_PCT: f64 = 10.0;
/// Steady upstream-overload share ceiling (%) that alarms regardless of baseline.
const OVERLOAD_CEILING_PCT: f64 = 25.0;
/// Request latency threshold (ms) above which a call counts as a hang.
const HANG_MS: f64 = 120_000.0;
/// HTTP status codes counted as hangs regardless of latency.
const HANG_STATUSES: [i64; 3] = [499, 408, 504];
/// Short evaluation window (seconds) for hang and slow-TTFT alarms.
const HANG_WINDOW_S: f64 = 900.0;
/// Minimum hang share (%) before raising a rising hang alarm.
const HANG_FLOOR_PCT: f64 = 3.0;
/// Steady hang share ceiling (%) that alarms regardless of baseline.
const HANG_CEILING_PCT: f64 = 10.0;
/// Time-to-first-token threshold (ms) above which a timed call counts as slow.
const TTFT_MS: f64 = 20_000.0;
/// Minimum slow-TTFT share (%) before raising a rising TTFT alarm.
const TTFT_FLOOR_PCT: f64 = 5.0;
/// Steady slow-TTFT share ceiling (%) that alarms regardless of baseline.
const TTFT_CEILING_PCT: f64 = 25.0;
/// Minimum calls in a short window before raising a new short-window alarm.
const SHORT_MIN_CALLS: f64 = 20.0;
/// Minimum matching hits in a short window before raising a new short-window alarm.
const SHORT_MIN_HITS: f64 = 5.0;
/// Multiple of baseline share required to trigger a rising short-window alarm.
const SHORT_FACTOR: f64 = 3.0;
/// Hysteresis multiplier of the alarm bar below which a held short-window alarm clears.
const SHORT_CLEAR_RATIO: f64 = 0.5;
const RATE: &str = "429";
const CACHE: &str = "cache";
const RISING: &str = "rising";
const CEILING: &str = "ceiling";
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
/// The short-window rules: kind, counted slot, out-of slot, window, floor, ceiling, what a counted call did.
const SHORT: [(&str, usize, usize, f64, f64, f64, &str); 3] = [
    ("overload", OVERLOAD, CALLS, OVERLOAD_WINDOW_S, OVERLOAD_FLOOR_PCT, OVERLOAD_CEILING_PCT,
     "were refused by an overloaded upstream"),
    ("hang", HANG, CALLS, HANG_WINDOW_S, HANG_FLOOR_PCT, HANG_CEILING_PCT, "hung"),
    ("ttft", TTFT_SLOW, TTFT_SEEN, HANG_WINDOW_S, TTFT_FLOOR_PCT, TTFT_CEILING_PCT,
     "waited too long for a first token"),
];

fn head(kind: &str) -> &'static str {
    match kind {
        RATE => "PROXY-429",
        CACHE => "PROXY-CACHE",
        "overload" => "PROXY-OVERLOAD",
        "hang" => "PROXY-HANG",
        _ => "PROXY-TTFT",
    }
}

fn why_words(w: &str) -> &'static str {
    if w == CEILING { "steady high (ceiling)" } else { "rising vs baseline" }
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

fn count_row(slots: &mut Slots, row: &Value) {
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
        OVERLOAD_PATTERNS.iter().any(|w| body.contains(*w))
    });
    if overload {
        slots[OVERLOAD] += 1.0;
    } else if status == Some(429) {
        slots[OWN429] += 1.0;
    }
    let latency = row["latency_ms"].as_f64();
    if status.is_some_and(|c| HANG_STATUSES.contains(&c)) || latency.is_some_and(|l| l > HANG_MS) {
        slots[HANG] += 1.0;
    }
    if let Some(t) = row["ttft_ms"].as_f64().filter(|t| *t > 0.0) {
        slots[TTFT_SEEN] += 1.0;
        if t > TTFT_MS {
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

/// The rung's own fold of the proxy-usage day files: health slots per bucket and seat, each seat's newest request and route.
#[derive(Default)]
pub struct Fold {
    files: BTreeMap<PathBuf, ((u64, u64), u64)>,
    health: BTreeMap<i64, BTreeMap<String, Slots>>,
    newest: BTreeMap<String, f64>,
    route: BTreeMap<String, (Option<String>, Option<String>)>,
}

impl Fold {
    /// Fold the day files' appended bytes from `since` on: whole lines only; a file replaced or cut short is read again.
    fn read(&mut self, root: &Path, since: f64, now: f64) -> Result<usize, String> {
        use std::io::{Read, Seek, SeekFrom};
        use std::os::unix::fs::MetadataExt;
        if !since.is_finite() || !now.is_finite() {
            return Err("proxydrift: non-finite clock or window bound".into());
        }
        let bucket = BUCKET_S;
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
                count_row(self.health.entry(start).or_default().entry(seat.clone()).or_insert([0.0; 9]), &row);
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


/// The drift rung's held state across passes: its fold and when it last ran.
#[derive(Default)]
pub struct Drift {
    fold: Fold,
    pub last_run: Option<f64>,
}

/// One notice door: (room, text, key) -> taken or why not.
pub type Post<'a> = &'a dyn Fn(&str, &str, &str) -> Result<(), String>;

impl Drift {
    /// Whether this pass runs the rung: never run, or `EVERY_S` since it last ran.
    pub fn due(&self, _s: &Settings, now: f64) -> bool {
        self.last_run.is_none_or(|t| now - t >= EVERY_S)
    }

    /// The rung: judge, act on new alarms, post each transition once -> the `proxy_drift` sample, stamped `now`.
    pub fn run(&mut self, root: &Path, s: &Settings, prior: Option<&Value>, now: f64, post: Post) -> Value {
        self.last_run = Some(now);
        let window = WINDOW_S;
        let base = BASELINE_S;
        let short = SHORT.iter().map(|r| r.3).fold(window, f64::max);
        let ledger_why = self.fold.read(root, now - short - base, now).err();
        let prior_alarms = prior.and_then(|p| p["alarms"].as_object()).cloned().unwrap_or_default();
        let held: BTreeSet<String> = prior_alarms.iter().filter(|(_, a)| a.is_object() && a["clearing"] != true).map(|(k, _)| k.clone()).collect();
        let (alarms, seats) = self.judge(now, &held);
        let mut latch = Map::new();
        let mut offers: Vec<(String, &str, String)> = Vec::new();
        for (key, alarm) in &alarms {
            let was = prior_alarms.get(key).filter(|a| a.is_object() && a["clearing"] != true);
            let mut entry = was.cloned().unwrap_or_else(|| json!({"since": now, "posted": false}));
            for (k, v) in alarm.as_object().into_iter().flatten() {
                entry[k] = v.clone();
            }
            if was.is_none() {
                entry["remedy"] = json!(remedy(alarm));
            }
            if entry["posted"] != true {
                offers.push((key.clone(), "on", text(&entry, "on", entry["remedy"].as_str())));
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
            // A latch row of a kind this rung no longer judges has no figure left to carry into its clear row: it leaves the
            // latch without one, rather than say another kind's words.
            if kind != RATE && kind != CACHE && !SHORT.iter().any(|r| r.0 == kind) {
                latch.remove(key);
                continue;
            }
            let fig = if SHORT.iter().any(|r| r.0 == kind) { seats[seat][kind].clone() }
                      else { seats.get(seat).cloned().unwrap_or(Value::Null) };
            for (k, v) in fig.as_object().into_iter().flatten() {
                if !v.is_null() && !SHORT.iter().any(|r| r.0 == k) {
                    clearing[k] = v.clone();
                }
            }
            offers.push((key.clone(), "clear", text(&clearing, "clear", None)));
            latch.insert(key.clone(), clearing);
        }
        let mut post_why = Vec::new();
        let room = s.get("proxydrift.room").as_str().filter(|r| !r.is_empty()).unwrap_or("seats").to_owned();
        for (key, phase, body) in offers {
            let since = latch[&key]["since"].as_f64().unwrap_or(now);
            match post(&room, &body, &format!("drift|{key}|{phase}|{since}")) {
                Ok(()) => match phase {
                    "on" => latch[&key]["posted"] = json!(true),
                    _ => { latch.remove(&key); }
                },
                Err(why) => post_why.push(format!("drift|{key}|{phase}: {why}")),
            }
        }
        json!({"ts": now, "alarms": latch, "seats": seats, "ledger_why": ledger_why,
               "post_why": if post_why.is_empty() { Value::Null } else { json!(post_why.join("; ")) },
               "window_s": window, "baseline_s": base})
    }

    fn judge(&self, now: f64, held: &BTreeSet<String>) -> (BTreeMap<String, Value>, Map<String, Value>) {
        let bucket = BUCKET_S as f64;
        let (window, base) = (WINDOW_S, BASELINE_S);
        let least = MIN_CALLS;
        let (floor, factor) = (RATE429_FLOOR_PCT, RATE429_FACTOR);
        let drop = CACHE_DROP_POINTS;
        let ceiling = ERR_SHARE_CEILING;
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
        self.judge_short(now, &mut alarms, &mut seats, held);
        (alarms, seats)
    }

    fn judge_short(&self, now: f64, alarms: &mut BTreeMap<String, Value>, seats: &mut Map<String, Value>, held: &BTreeSet<String>) {
        let bucket = BUCKET_S as f64;
        let (least, base_least) = (SHORT_MIN_CALLS, MIN_CALLS);
        let hits_least = SHORT_MIN_HITS;
        let clear = SHORT_CLEAR_RATIO;
        let (base, factor) = (BASELINE_S, SHORT_FACTOR);
        for (kind, hit, out_of, window, floor, ceiling, _) in SHORT {
            let recent = self.fold.sum(now - window, now, bucket);
            let before = self.fold.sum(now - window - base, now - window, bucket);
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

}

fn remedy(alarm: &Value) -> Option<String> {
    match alarm["kind"].as_str().unwrap_or_default() {
        "overload" => Some("The upstream refused, not our rate limit: nothing here acts".into()),
        _ => None,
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

fn text(a: &Value, phase: &str, remedy: Option<&str>) -> String {
    let kind = a["kind"].as_str().unwrap_or_default();
    let seat = a["seat"].as_str().unwrap_or_default();
    let window = fleetd_infra::time::age_m_hm(WINDOW_S);
    let base = fleetd_infra::time::age_m_hm(BASELINE_S);
    let said = if let Some(rule) = SHORT.iter().find(|r| r.0 == kind) {
        let did = match kind {
            "hang" => {
                let statuses = HANG_STATUSES.iter().map(i64::to_string).collect::<Vec<_>>().join("/");
                format!("hung (ran past {}, or ended {statuses})", fleetd_infra::time::age_hm(HANG_MS / 1000.0))
            }
            "ttft" => format!("waited past {} for a first token", fleetd_infra::time::age_hm(TTFT_MS / 1000.0)),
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
        _ => format!("[FYI] {} {seat} cleared (alarm since {}): {said}", head(kind), iso(a["since"].as_f64())),
    }
}
