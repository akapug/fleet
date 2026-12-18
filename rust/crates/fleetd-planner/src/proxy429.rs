//! THE COUNT IS A RATE WITH BOTH PARTS. "13 429s" is unreadable without "of 180 requests in 3 minutes": 13 of 180 is a
//! different fleet from 13 of 13. A verdict here always carries `reached`, `requests` and the window.
//!
//! COST. One streamed pass from a bisected offset (`fleetd_infra::tail::seek_since`), never the whole file: the ledger is
//! gigabytes on the hub.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::io::{BufRead, BufReader, Read, Seek};
use std::path::Path;

use serde_json::{json, Value};


pub const LEDGER: &str = "proxy-usage.jsonl";

/// The shape `familylanes::Activity` consumes: a seat's `(is it spending, why/what)` over one window.
pub type SeatActivity = BTreeMap<String, (Option<bool>, String)>;

/// A reader over many seats in one pass: `familylanes::gone_activity` takes this, so the ledger is read once per round.
pub type ProxyReader = Arc<dyn Fn(&[String], f64) -> SeatActivity + Send + Sync>;

pub const DEFAULT_WINDOW_MIN: i64 = 3;

/// How far back the reader will look for rows before it gives up and says UNKNOWN rather than reading a whole huge file.
const SPAN_MAX_BYTES: u64 = 256 << 20;

#[derive(Default)]
struct SeatCounts {
    requests: i64,
    reached: i64,
    last_at: Option<f64>,
    /// Newest `kind == "read"` row in the window: `(ts, ok, status, reason)`.
    last_read: Option<(f64, bool, String, Option<String>)>,
}

struct WindowScan {
    window_min: i64,
    window_s: i64,
    unparsed: i64,
    /// True when the window carried at least one `kind == "read"` row (the proxy meter is active).
    saw_read_rows: bool,
    seats: BTreeMap<String, SeatCounts>,
}

/// One streamed pass over `proxy-usage.jsonl` and its UTC daily segments from the bisected window start, shared by
/// `read`, `read_many` and `activity_of`.
fn scan_window(state_root: &Path, now: f64, window_min: i64) -> Result<WindowScan, String> {
    let (window_min, path) = (window_min.max(1), state_root.join(LEDGER));
    let window_s = (window_min as f64) * 60.0;
    let segs = fleetd_infra::ledger_resume::segments(&path)
        .map_err(|e| format!("{} does not read: {e}", path.display()))?;
    if segs.is_empty() {
        return Err(format!("{LEDGER} is not at {}", path.display()));
    }
    let since = now - window_s;
    let floor_day = fleetd_infra::ledger_resume::utc_day(since);
    let now_day = fleetd_infra::ledger_resume::utc_day(now);
    let candidates: Vec<_> = segs
        .iter()
        .filter(|s| s.day.is_none_or(|d| d >= floor_day && d <= now_day))
        .collect();
    let (mut unparsed, mut saw_read_rows, mut seats) = (0i64, false, BTreeMap::<String, SeatCounts>::new());
    let mut total_span = 0u64;
    for seg in candidates {
        // Through fleetd-infra's opener, not std::fs: this is a state file, and the base crate owns carrying an unreadable
        // entry as an answer instead of letting a substituted FIFO or symlink decide (`fail-open-reads`).
        let mut file = match fleetd_infra::fs::open_no_follow(&seg.path, std::fs::OpenOptions::new().read(true), true) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("{} does not read: {e}", seg.path.display())),
        };
        let meta = file.metadata().map_err(|e| format!("{}: {e}", seg.path.display()))?;
        if !meta.is_file() { return Err(format!("{} is not a regular file", seg.path.display())); }
        let start = if seg.day.is_none() || seg.day == Some(floor_day) {
            // Bisect from the newest offset whose clock is at least `since`, so a gigabyte ledger costs a tail, not a scan.
            fleetd_infra::tail::seek_since(&mut file, meta.len(), since, 65_536, 64, row_ts)
                .map_err(|e| format!("{}: {e}", seg.path.display()))?
        } else {
            0
        };
        total_span = total_span.saturating_add(meta.len().saturating_sub(start));
        if total_span > SPAN_MAX_BYTES {
            return Err(format!("{}: the last {}s reach back {total_span} bytes, past the {SPAN_MAX_BYTES}-byte bound",
                               seg.path.display(), window_s as i64));
        }
        // The bisection probes can move the cursor even when the chosen offset is zero.
        file.seek(std::io::SeekFrom::Start(start)).map_err(|e| format!("{}: {e}", seg.path.display()))?;
        for line in BufReader::new(file).lines() {
            let line = line.map_err(|e| format!("{}: {e}", seg.path.display()))?;
            if line.trim().is_empty() { continue; }
            let Ok(row) = fleetd_infra::json::decode::<Value>(line.as_bytes()) else { unparsed += 1; continue; };
            let Some(seat) = row["seat"].as_str() else { continue };
            match row["kind"].as_str() {
                Some("request") => {
                    let when = row["at"].as_f64().or_else(|| row["ts"].as_f64()).unwrap_or(0.0);
                    if when < since || when > now { continue; }
                    let e = seats.entry(seat.to_owned()).or_default();
                    e.requests += 1;
                    e.last_at = Some(e.last_at.map_or(when, |l| l.max(when)));
                    // `fail` is the HTTP response block, not a failure flag: a 200 row carries it too.
                    if row.get("fail").and_then(Value::as_object).and_then(|f| f.get("status_code")).and_then(Value::as_f64) == Some(429.0) {
                        e.reached += 1;
                    }
                }
                Some("read") => {
                    let when = row["ts"].as_f64().or_else(|| row["at"].as_f64()).unwrap_or(0.0);
                    if when < since || when > now { continue; }
                    saw_read_rows = true;
                    let status = row["status"].as_str().unwrap_or("UNKNOWN").to_owned();
                    let ok = status == "READ" || row["closed"].as_bool() == Some(true);
                    let reason = row["reason"].as_str().filter(|r| !r.is_empty()).map(str::to_owned);
                    let e = seats.entry(seat.to_owned()).or_default();
                    if e.last_read.as_ref().is_none_or(|(prev, ..)| when >= *prev) { e.last_read = Some((when, ok, status, reason)); }
                }
                _ => {}
            }
        }
    }
    Ok(WindowScan { window_min, window_s: window_s as i64, unparsed, saw_read_rows, seats })
}

fn proxy_unread_why(status: &str, reason: Option<&str>) -> String {
    reason.map_or_else(|| format!("proxy unread ({status})"), |r| format!("proxy unread ({status}: {r})"))
}

/// The UNKNOWN verdict: every count None, the reason named. Never a 0 standing in for a log that did not answer.
pub fn unknown_value(seat: Option<&str>, why: impl Into<String>, window_min: i64) -> Value {
    json!({"seat": seat, "state": "UNKNOWN", "why": why.into(), "reached": Value::Null, "requests": Value::Null,
           "window_min": window_min, "rate": Value::Null, "source": LEDGER})
}

/// A measured absence of a proxy (e.g. a native `claude-native` seat): distinct from `0` and from `UNKNOWN`.
pub fn no_proxy_value(seat: &str, why: impl Into<String>, window_min: i64) -> Value {
    json!({"seat": seat, "state": "no_proxy", "why": why.into(), "reached": Value::Null, "requests": Value::Null,
           "window_min": window_min, "rate": Value::Null, "source": LEDGER})
}

fn measured_value(seat: &str, reached: i64, requests: i64, last_at: Option<f64>, scan: &WindowScan) -> Value {
    json!({"seat": seat, "state": "measured", "why": Value::Null, "reached": reached, "requests": requests,
           "window_min": scan.window_min, "window_s": scan.window_s, "unparsed": scan.unparsed, "last_at": last_at,
           "rate": rate_text(reached, requests), "source": format!("{LEDGER}, the window's own rows")})
}

/// One seat's reading: the rate with both its parts, or UNKNOWN naming why.
pub fn read(state_root: &Path, seat: &str, now: f64, window_min: i64) -> Value {
    let scan = match scan_window(state_root, now, window_min) {
        Ok(s) => s,
        Err(why) => return unknown_value(None, why, window_min),
    };
    let counts = scan.seats.get(seat);
    let requests = counts.map_or(0, |c| c.requests);
    if requests == 0 {
        if let Some((_, false, status, reason)) = counts.and_then(|c| c.last_read.as_ref()) {
            return unknown_value(Some(seat), proxy_unread_why(status, reason.as_deref()), scan.window_min);
        }
    }
    measured_value(seat, counts.map_or(0, |c| c.reached), requests, counts.and_then(|c| c.last_at), &scan)
}

/// Many seats' board readings in one ledger pass, keeping real `0` (`requests > 0`), `no_traffic` (`requests == 0` on a
/// cleanly read proxy), and `UNKNOWN` (unread ledger, `UNREADABLE` proxy read, or unpolled seat in an active meter window)
/// strictly distinct.
pub fn read_many(state_root: &Path, seats: &[String], now: f64, window_min: i64) -> BTreeMap<String, Value> {
    let scan = match scan_window(state_root, now, window_min) {
        Ok(s) => s,
        Err(why) => return seats.iter().map(|s| (s.clone(), unknown_value(Some(s), why.clone(), window_min))).collect(),
    };
    seats.iter().map(|seat| {
        let counts = scan.seats.get(seat);
        let val = match counts {
            Some(c) if c.requests > 0 => measured_value(seat, c.reached, c.requests, c.last_at, &scan),
            Some(SeatCounts { last_read: Some((_, false, status, reason)), .. }) => {
                unknown_value(Some(seat), proxy_unread_why(status, reason.as_deref()), scan.window_min)
            }
            _ if scan.saw_read_rows && counts.and_then(|c| c.last_read.as_ref()).is_none() => unknown_value(
                Some(seat), format!("no proxy read for {seat} in {LEDGER} over the last {} min", scan.window_min), scan.window_min,
            ),
            _ => json!({"seat": seat, "state": "no_traffic", "why": format!("no requests in the last {} min", scan.window_min),
                        "reached": Value::Null, "requests": 0, "window_min": scan.window_min, "window_s": scan.window_s,
                        "unparsed": scan.unparsed, "last_at": Value::Null, "rate": rate_text(0, 0),
                        "source": format!("{LEDGER}, the window's own rows")}),
        };
        (seat.clone(), val)
    }).collect()
}

fn rate_text(reached: i64, requests: i64) -> String {
    if requests <= 0 { format!("{reached} of no requests") }
    else { format!("{reached} of {requests} requests, {:.3}%", 100.0 * reached as f64 / requests as f64) }
}

/// A row's own clock, for the bisection.
fn row_ts(line: &[u8]) -> Option<f64> {
    let row = fleetd_infra::json::decode::<Value>(line).ok()?;
    row["at"].as_f64().or_else(|| row["ts"].as_f64())
}

/// Every requested seat's reading in one pass over the ledger: the shape `familylanes::Activity` consumes.
pub fn activity(state_root: &Path, now: f64, window_min: i64) -> SeatActivity {
    activity_of(state_root, &[], now, window_min)
}

/// `activity` for a named seat list (the caller's), the form `gone_activity` hands in.
pub fn activity_of(state_root: &Path, seats: &[String], now: f64, window_min: i64) -> SeatActivity {
    let scan = match scan_window(state_root, now, window_min) {
        Ok(s) => s,
        Err(why) => return seats.iter().map(|s| (s.clone(), (None, why.clone()))).collect(),
    };
    seats.iter().map(|seat| {
        let act = match scan.seats.get(seat) {
            Some(c) if c.requests > 0 => (Some(true), format!("{} requests in the window", c.requests)),
            Some(SeatCounts { last_read: Some((_, false, status, reason)), .. }) => {
                (None, proxy_unread_why(status, reason.as_deref()))
            }
            _ => (Some(false), "0 of no requests in the window".to_owned()),
        };
        (seat.clone(), act)
    }).collect()
}



/// What a seat's proxy last answered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Last {
    /// The status of its newest FINAL answer, or None when its log and journal read and hold none.
    Answer(Option<u16>),
    /// Its record declares a harness that runs no proxy, and its folder is no sidecar: a measured absence.
    NoProxy(String),
    /// Neither its log nor its journal read: UNKNOWN, why.
    Unread(String),
}

const REFUSED_UPSTREAM: [&str; 9] = ["client_attestation_denied", " 401", " 403", "balance exhausted", "revoked", "disabled",
                                    "invalid api key", "Unauthorized", "Forbidden"];
const CHUNK: u64 = 65_536;

fn final_status(line: &str) -> Option<Option<u16>> {
    match crate::key429::proxylog::answer(line) {
        Some((crate::key429::proxylog::Kind::Final, status, _)) => Some(
            if line.contains("auth_unavailable") && REFUSED_UPSTREAM.iter().any(|w| line.contains(w)) { Some(401) } else { status }),
        _ => None,
    }
}

/// The newest FINAL answer among `lines`, or None when they hold none.
fn newest<'a>(lines: impl Iterator<Item = &'a str>) -> Option<Option<u16>> {
    lines.filter_map(final_status).last()
}

fn file_last(path: &Path, most: u64) -> Result<(Option<Option<u16>>, f64), String> {
    let said = |e: std::io::Error| format!("proxy log {} did not read ({})", path.display(), crate::key429::proxylog::io_kind(&e));
    let mut f = fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), true).map_err(said)?;
    let meta = f.metadata().map_err(said)?;
    if !meta.file_type().is_file() {
        return Err(format!("proxy log {} is not a regular file", path.display()));
    }
    let (size, mtime) = (meta.len(), meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0.0, |d| d.as_secs_f64()));
    let floor = size.saturating_sub(most.max(CHUNK));
    let mut end = size;
    while end > floor {
        let start = end.saturating_sub(CHUNK).max(floor);
        let want = end - start;
        f.seek(std::io::SeekFrom::Start(start)).map_err(said)?;
        let mut bytes = Vec::with_capacity(want.min(1 << 24) as usize);
        f.by_ref().take(want).read_to_end(&mut bytes).map_err(said)?;
        let text = String::from_utf8_lossy(&bytes);
        // A chunk's first line is a fragment unless the chunk begins the file; the next chunk back reads it whole.
        let body = if start == 0 { &text[..] } else { text.split_once('\n').map_or("", |(_, rest)| rest) };
        if let Some(got) = newest(body.lines()) {
            return Ok((Some(got), mtime));
        }
        // The next chunk back ends just past this one's first newline, so the fragment it began with reads whole; a line
        // longer than a chunk is no proxy answer and is passed over.
        let next = start + bytes.iter().position(|&b| b == b'\n').map_or(0, |i| i as u64 + 1);
        end = if start > 0 && next < end { next } else { start };
    }
    Ok((None, mtime))
}

pub fn last_answers(root: &Path, s: &crate::settings::Settings, seats: &[(String, Option<&Value>)], now: f64) -> BTreeMap<String, Last> {
    last_answers_with(root, s, seats, now, crate::key429::proxylog::real_run())
}

fn last_answers_with(
    root: &Path,
    s: &crate::settings::Settings,
    seats: &[(String, Option<&Value>)],
    now: f64,
    run: crate::key429::proxylog::Run,
) -> BTreeMap<String, Last> {
    use crate::key429::{proxylog, seat_folder, sidecar_directory, PROXY_HARNESS};
    let seats_root = s.path(root, "planner.seats_dir");
    let log_name = Some(s.text("proxyanswers.log_name")).filter(|n| !n.is_empty()).unwrap_or_else(|| "proxy.log".into());
    let most = s.number("proxy429.tail_bytes").unwrap_or(4_194_304.0).max(0.0) as u64;
    let mut out = BTreeMap::new();
    let mut folders: BTreeMap<String, std::path::PathBuf> = BTreeMap::new();
    for (seat, rec) in seats {
        static NULL: Value = Value::Null;
        let rec = rec.unwrap_or(&NULL);
        let harness = rec["harness"].as_str().filter(|h| !h.is_empty());
        let sidecar = sidecar_directory(rec, seat, &seats_root);
        if sidecar.is_none() && harness.is_some_and(|h| h != PROXY_HARNESS) {
            out.insert(seat.clone(), Last::NoProxy(format!("seat {seat} runs harness {}: it has no proxy", harness.unwrap_or_default())));
            continue;
        }
        let Some(folder) = sidecar.or_else(|| seat_folder(rec, seat, &seats_root)) else {
            out.insert(seat.clone(), Last::Unread(format!("{seat:?} is no seat name, so it names no folder under {}", seats_root.display())));
            continue;
        };
        folders.insert(seat.clone(), folder);
    }
    let window = s.number("proxy429.window_min").unwrap_or(DEFAULT_WINDOW_MIN as f64).max(1.0) * 60.0;
    let journal: Option<Result<BTreeMap<std::path::PathBuf, Vec<String>>, String>> = s.flag("proxy429.journal").then(|| {
        let dirs: Vec<std::path::PathBuf> = folders.values().cloned().collect();
        proxylog::Units::new(run.clone(), proxylog::unit_patterns(&s.words("proxyaddr.units")), false).of(&dirs, now)
            .and_then(|units| {
                let names: Vec<String> = units.values().cloned().collect();
                let (lines, _) = proxylog::journal_entries(&run, &names, now - window, now, None)?;
                Ok(units.into_iter().map(|(dir, unit)| (dir, lines.get(&unit).cloned().unwrap_or_default())).collect())
            })
    });
    for (seat, dir) in folders {
        let file = file_last(&dir.join(&log_name), most);
        let last = match (&journal, file) {
            (Some(Ok(j)), file) => match j.get(&dir).and_then(|lines| newest(lines.iter().map(String::as_str))) {
                Some(got) => Last::Answer(got),
                None => match file {
                    Ok((got, _)) => Last::Answer(got.flatten()),
                    Err(why) => Last::Unread(why),
                },
            },
            (None, Ok((got, _))) => Last::Answer(got.flatten()),
            (Some(Err(_)), Ok((Some(got), mtime))) if mtime >= now - window => Last::Answer(got),
            (Some(Err(jwhy)), Ok(_)) => Last::Unread(format!("its proxy log answered nothing in the window; and its unit's journal did not read ({jwhy})")),
            (Some(Err(jwhy)), Err(why)) => Last::Unread(format!("{why}; and its unit's journal did not read ({jwhy})")),
            (None, Err(why)) => Last::Unread(why),
        };
        out.insert(seat, last);
    }
    out
}


/// The proxy-log width follower's reading of one seat over `proxy429.window_min`: the window's own request and 429 counts.
/// `measured` when the ledger read and holds the seat's rows, `no_traffic` when it read cleanly and holds none, `unread`
/// (why) when it could not answer.
#[derive(Clone, Debug, PartialEq)]
pub enum Width {
    Measured { errors: i64, calls: i64, window_s: i64, measured_at: f64 },
    NoTraffic { window_s: i64 },
    Unread(String),
}

/// Every seat's width follower reading in one ledger pass over `proxy-usage.jsonl`.
pub fn widths(root: &Path, s: &crate::settings::Settings, seats: &[String], now: f64) -> BTreeMap<String, Width> {
    let window_min = s.number("proxy429.window_min").unwrap_or(DEFAULT_WINDOW_MIN as f64).max(1.0) as i64;
    let scan = match scan_window(root, now, window_min) {
        Ok(s) => s,
        Err(why) => return seats.iter().map(|seat| (seat.clone(), Width::Unread(why.clone()))).collect(),
    };
    seats.iter().map(|seat| {
        let w = match scan.seats.get(seat) {
            Some(c) if c.requests > 0 => Width::Measured { errors: c.reached, calls: c.requests, window_s: scan.window_s, measured_at: c.last_at.unwrap_or(now) },
            Some(c) if c.requests == 0 && c.last_read.is_none() => Width::NoTraffic { window_s: scan.window_s },
            Some(SeatCounts { last_read: Some((_, false, status, reason)), .. }) => Width::Unread(proxy_unread_why(status, reason.as_deref())),
            _ => Width::NoTraffic { window_s: scan.window_s },
        };
        (seat.clone(), w)
    }).collect()
}

/// The width follower's evidence for the board's `width_evidence` column: `{"state": "measured", "errors", "calls",
/// "window_s", "measured_at"}` when measured, `{"state": "no_traffic", ...}` on a cleanly read empty window, and
/// `{"state": "UNKNOWN", "why"}` when the ledger could not answer.
pub fn width_evidence(width: &Width) -> Value {
    match width {
        Width::Measured { errors, calls, window_s, measured_at } =>
            json!({"state": "measured", "errors": errors, "calls": calls, "window_s": window_s, "measured_at": measured_at}),
        Width::NoTraffic { window_s } => json!({"state": "no_traffic", "errors": 0, "calls": 0, "window_s": window_s}),
        Width::Unread(why) => json!({"state": "UNKNOWN", "why": why}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::key429::proxylog::Done;
    use std::path::PathBuf;

    fn temp_dir(tag: &str) -> PathBuf {
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "current-proxy429-unit-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn journal_active_empty_journal_and_unreadable_log_returns_unread() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let root = temp_dir("jempty");
        let seat_dir = root.join("seats/seat-a");
        std::fs::create_dir_all(&seat_dir).unwrap();
        let cfg = seat_dir.join("config.yaml");
        std::fs::write(&cfg, "port: 18080\n").unwrap();
        // proxy.log intentionally absent (unreadable) while journal is on and answers empty.
        std::fs::write(root.join("settings.json"), json!({"proxy429.journal": true}).to_string()).unwrap();
        let s = crate::settings::Settings::load(&root).unwrap();
        assert!(s.flag("proxy429.journal"), "proxy429.journal must be enabled");
        let cfg_str = cfg.display().to_string();
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_c = calls.clone();
        let run: crate::key429::proxylog::Run = Arc::new(move |argv, _| {
            calls_c.fetch_add(1, Ordering::Relaxed);
            if argv.first().map(String::as_str) == Some("systemctl") {
                Ok(Done {
                    code: 0,
                    stdout: format!("Id=fleet-proxy-a.service\nExecStart={{ path=/bin/proxy ; argv[]=/bin/proxy -config {cfg_str} ; }}\n"),
                })
            } else {
                Ok(Done { code: 0, stdout: String::new() })
            }
        });
        let seats = vec![("seat-a".to_owned(), None)];
        let got = last_answers_with(&root, &s, &seats, 1_800_000_000.0, run);
        assert!(calls.load(Ordering::Relaxed) >= 2, "journal path must invoke systemctl + journalctl");
        match got.get("seat-a") {
            Some(Last::Unread(why)) => assert!(why.contains("proxy.log"), "reason names proxy.log: {why}"),
            other => panic!("empty journal + unreadable proxy.log must be Last::Unread, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn file_last_refuses_fifo() {
        let dir = temp_dir("fifo");
        let fifo = dir.join("fifo.log");
        let st = std::process::Command::new("mkfifo").arg(&fifo).status().expect("mkfifo");
        assert!(st.success(), "mkfifo failed");
        let err = file_last(&fifo, 4 << 20).expect_err("file_last must reject FIFO with Err");
        assert!(err.contains("not a regular file"), "unexpected FIFO error: {err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_last_preserves_utf8_boundary_offset() {
        let dir = temp_dir("utf8");
        // Valid UTF-8 file where a 4-byte char straddles the 64 KiB chunk boundary `start`
        // so lossy UTF-8 replacement expands 3 trailing bytes to 9 bytes (+6), pushing
        // `text.find('\n')` past `end` if lossy offsets are used instead of raw byte offsets.
        let log = dir.join("utf8.log");
        let prefix_pad = format!("{}\n", "z".repeat(4096));
        let head = "[2026-12-07 10:00:00] gin_logger.go:177] 401 | 1ms | 127.0.0.1 | POST \"/v1/messages\" ";
        let suffix_len = (CHUNK as usize) - 6; // raw '\n' at bytes[CHUNK - 6] (65530), trailing "tail\n" is 5 bytes
        let filler_len = suffix_len - 3 - head.len(); // 3 trailing bytes of crab emoji + head + filler
        let mut content = Vec::new();
        content.extend_from_slice(prefix_pad.as_bytes());
        content.extend_from_slice(b"x ");
        content.extend_from_slice("🦀".as_bytes()); // 0xF0 at start-1; 0x9F 0xA6 0x80 at start..start+3
        content.extend_from_slice(head.as_bytes());
        content.resize(content.len() + filler_len, b'a');
        content.push(b'\n');
        content.extend_from_slice(b"tail\n");
        assert!(std::str::from_utf8(&content).is_ok(), "fixture must be valid UTF-8");
        std::fs::write(&log, &content).unwrap();

        let (got, _) = file_last(&log, 4 << 20).expect("utf8 log reads");
        assert_eq!(
            got,
            Some(Some(401)),
            "4-byte UTF-8 straddling 64 KiB boundary must preserve raw byte offset and find FINAL 401"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn widths_reads_the_window_own_request_and_429_counts() {
        let dir = temp_dir("widths");
        let now = 1_800_000_000.0;
        let window_min = 3i64;
        let since = now - (window_min as f64) * 60.0;
        // Three requests for seat-a in the window, one a 429; one older request outside the window.
        let rows = [
            json!({"v": 1, "kind": "request", "seat": "seat-a", "ts": now - 10.0, "at": now - 10.0, "fail": {"status_code": 200}}),
            json!({"v": 1, "kind": "request", "seat": "seat-a", "ts": now - 20.0, "at": now - 20.0, "fail": {"status_code": 429}}),
            json!({"v": 1, "kind": "request", "seat": "seat-a", "ts": now - 30.0, "at": now - 30.0, "fail": {"status_code": 200}}),
            json!({"v": 1, "kind": "request", "seat": "seat-a", "ts": since - 3600.0, "at": since - 3600.0, "fail": {"status_code": 200}}),
        ];
        let mut text = String::new();
        for r in &rows {
            text.push_str(&fleetd_infra::json::encode_compact_sorted(r).unwrap());
            text.push('\n');
        }
        std::fs::write(dir.join(LEDGER), &text).unwrap();
        let s = crate::settings::Settings::load(&dir).unwrap();
        let got = widths(&dir, &s, &["seat-a".to_owned()], now);
        match got.get("seat-a") {
            Some(Width::Measured { errors, calls, window_s, measured_at }) => {
                assert_eq!(*errors, 1, "one 429 among the window's rows: {got:?}");
                assert_eq!(*calls, 3, "the three in-window requests, the older one dropped: {got:?}");
                assert_eq!(*window_s, window_min * 60, "window_s is the window in seconds");
                assert!(*measured_at >= now - 30.0 && *measured_at <= now, "measured_at is the newest row's clock: {measured_at}");
            }
            other => panic!("seat-a must read measured, got {other:?}"),
        }
        let ev = width_evidence(got.get("seat-a").unwrap());
        assert_eq!(ev["state"], json!("measured"));
        assert_eq!(ev["errors"], json!(1));
        assert_eq!(ev["calls"], json!(3));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn widths_says_unread_when_the_ledger_does_not_read() {
        let dir = temp_dir("widths-unread");
        let s = crate::settings::Settings::load(&dir).unwrap();
        let got = widths(&dir, &s, &["seat-a".to_owned()], 1_800_000_000.0);
        match got.get("seat-a") {
            Some(Width::Unread(why)) => assert!(why.contains(LEDGER), "the reason names the ledger: {why}"),
            other => panic!("an absent ledger must read Unread, got {other:?}"),
        }
        let ev = width_evidence(got.get("seat-a").unwrap());
        assert_eq!(ev["state"], json!("UNKNOWN"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
