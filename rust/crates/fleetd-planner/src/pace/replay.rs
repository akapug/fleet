//! `fleet q planpace --ledger [--hours N] [--seat S]`: what plan pace WOULD have done over the proxies' own request ledger.
//! It reports and decides nothing: no target is kept, no reading is held, and no rule or lane reads its answer.
//!
//! WHY IT IS A REPLAY FIRST. The rows plan pace reads (`planpace.usage_dir`) had one writer, a collector outside this tree;
//! when that stopped, every plan-pace decision went quiet at once (a shell call is never slowed, a builder never refused,
//! a key's lanes and targets never move). The proxies' ledger (`proxy-usage-<UTC day>.jsonl`) carries the same facts for
//! every seat behind a proxy. Feeding it to the live reading would start slowing and refusing seats unread, so this says
//! first who that would be. Each whole minute of the span is judged by the live reading's own [`super::judge`].
//!
//! UNKNOWN, never 0: how many builders ran at a past minute is kept nowhere, so the builder ceiling and every target move
//! are said to be UNKNOWN; a key the limits record is not about has no limit, so nothing could slow or refuse it.

use super::*;
use crate::tokencost;

/// The span asked for with no `--hours`, and the longest one: a day file holds some tens of thousands of rows.
const HOURS: f64 = 24.0;
const HOURS_MAX: f64 = 168.0;
/// What the ledger puts before a provider reached over the openai protocol.
const COMPATIBLE: &str = "openai-compatible-";

/// One ledger line as a plan-pace row: None for any line that is no seat's request (a `read` row, a probe, no clock).
fn from_ledger(line: &str, skip: &[String]) -> Option<Row> {
    if !line.contains("\"request\"") {
        return None;
    }
    let ev: Value = fleetd_infra::json::decode(line.as_bytes()).ok()?;
    if ev["kind"] != "request" {
        return None;
    }
    let at = tokencost::clock_of(&ev)?;
    let seat = ev["seat"].as_str().filter(|s| !s.is_empty())?.to_owned();
    let agent = py_str(&ev["user_agent"]);
    if skip.iter().any(|p| agent.starts_with(p.as_str())) {
        return None;
    }
    let refused = ev["fail"]["status_code"].as_f64() == Some(429.0);
    let body = py_str(&ev["fail"]["body"]);
    let provider = ev["provider"].as_str().unwrap_or_default();
    let plan = provider.strip_prefix(COMPATIBLE).unwrap_or(provider);
    // The one provider whose rows are stamped with the other cache contract than the one its input counts keep
    // (tokencost::restate): its input already holds the cached part.
    let (uncached, _, input) = tokencost::restate_row(&ev, (plan == "morph").then_some(tokencost::SUBSET));
    let kinds = tokencost::kinds_of(&ev["token_breakdown"]);
    let output = ["output_non_reasoning", "output_reasoning"].iter().map(|k| kinds[k].max(0.0)).sum::<f64>();
    let counted = tokencost::usage_measurement_state(&ev).0 == "counted";
    Some(Row {
        at,
        seat,
        model: py_str(&ev["model"]),
        refused,
        uncached: if counted { uncached.max(0.0) as i64 } else { 0 },
        output: if counted { output as i64 } else { 0 },
        all: counted.then_some((input.max(0.0) + output) as i64),
        named: refused.then(|| named(&body)),
        latency_ms: ev["latency_ms"].as_f64().filter(|l| *l > 0.0),
        overload: refused && overload(&body),
    })
}

/// The ledger's rows from `since` to `now`, oldest first. A day with no file is a day with no rows; one that is there and
/// does not read is an error.
fn rows(root: &Path, since: f64, now: f64, k: &Knobs) -> Result<Vec<Row>, String> {
    use std::io::BufRead;
    let day = |at: f64| (at / 86400.0).floor() as i64;
    let mut out = Vec::new();
    for d in day(since)..=day(now) {
        let (y, m, dd) = fleetd_infra::time::civil_from_days(d);
        let path = root.join(format!("proxy-usage-{y:04}-{m:02}-{dd:02}.jsonl"));
        let said = |e: std::io::Error| format!("{} did not read ({e})", path.display());
        let file = match fleetd_infra::fs::open_no_follow(&path, std::fs::OpenOptions::new().read(true), true) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(said(e)),
        };
        for line in std::io::BufReader::new(file).lines() {
            out.extend(from_ledger(&line.map_err(said)?, &k.skip_agents).filter(|r| r.at >= since && r.at <= now));
        }
    }
    out.sort_by(|a, b| a.at.total_cmp(&b.at));
    Ok(out)
}

/// What the span's minutes said of one seat. `refused` is a ceiling: the live rung also wants a whole builder census.
#[derive(Default)]
struct Told {
    slowed: u64,
    longest_s: f64,
    refused: u64,
    at_line: u64,
    peak_per_min: f64,
}

/// The report's lines for `fleet q planpace --ledger`, or why a word or an input did not read.
pub fn report(root: &Path, args: &[String], records: &BTreeMap<String, Value>, now: f64, k: &Knobs) -> Result<Vec<String>, String> {
    let word = |name: &str| args.iter().position(|a| a == name).map(|i| args.get(i + 1).cloned().unwrap_or_default());
    let hours = match word("--hours") {
        None => HOURS,
        Some(text) => text.parse::<f64>().ok().filter(|h| *h > 0.0 && *h <= HOURS_MAX)
            .ok_or_else(|| format!("--hours takes a number over 0 and at most {HOURS_MAX}, not {text:?}"))?,
    };
    let only = word("--seat");
    let since = now - hours * 3600.0;
    let limits = read_card(&k.limits_file, k.record_max_bytes).map_err(|why| format!("limits record unreadable: {why}"))?.unwrap_or_default();
    let all = rows(root, since - k.window_s, now, k)?;
    let seen: BTreeSet<&String> = all.iter().filter(|r| r.at >= since).map(|r| &r.seat).collect();
    // The members of a key are the register's; a key none of whose seats made a request had nothing to judge.
    let keys = keys_of(seen.iter().copied().chain(records.keys()), records, k);
    let census = Census { dir: PathBuf::new(), max_bytes: 0, stopped: BTreeSet::new() };
    let mut told: BTreeMap<&str, Told> = BTreeMap::new();
    let (mut shelf, mut next) = (Shelf::default(), 0);
    for minute in (since / 60.0).ceil() as i64..=(now / 60.0).floor() as i64 {
        let at = minute as f64 * 60.0;
        while all.get(next).is_some_and(|r| r.at <= at) {
            shelf.rows.push(all[next].clone());
            next += 1;
        }
        shelf.rows.retain(|r| at - r.at <= k.window_s);
        for (label, seats) in &keys {
            if !shelf.rows.iter().any(|r| seats.contains_key(&r.seat)) {
                continue;
            }
            let (mut kept, mut moved, mut lanes) = (Map::new(), false, Lanes::default());
            let mut judging = Judging { lanes: &mut lanes, census: &census, kept: &mut kept, moved: &mut moved };
            let got = judge(&shelf, label, seats, &limits, at, k, &mut judging);
            for seat in seats.keys().filter_map(|s| seen.get(s)) {
                let t = told.entry(seat.as_str()).or_default();
                if let Some(entry) = got["fair"]["seats"].get(seat.as_str()).filter(|e| truthy(e.get("paced"))) {
                    t.slowed += 1;
                    t.longest_s = t.longest_s.max(f(&entry["delay_s"]));
                }
                let family = &got["families"][got["seat_family"][seat.as_str()].as_str().unwrap_or_default()];
                t.refused += u64::from(error_pressure(family, &family["tokens"], k));
                t.at_line += u64::from(peak_share(&family["tokens"]).is_some_and(|s| s >= k.cut_share));
                t.peak_per_min = t.peak_per_min.max(f(&got["key_total"]["max"]));
            }
        }
    }
    let mut lines = vec![
        format!("plan pace over the proxies' ledger, the last {hours} h; REPORT ONLY: nothing here slows, refuses or keeps a target"),
        format!("{} requests of {} seats read; limits record: {}", all.iter().filter(|r| r.at >= since).count(), seen.len(),
                match (&limits.provider, limits.key) {
                    (Some(p), Some(n)) => format!("provider {p}, {:.1}M tokens a minute a key", n / 1e6),
                    (Some(p), None) => format!("provider {p}, no all-model limit"),
                    (None, _) => "names no provider".to_owned(),
                }),
    ];
    let (mut slowed, mut refused) = (Vec::new(), Vec::new());
    for (label, seats) in &keys {
        let bound = limits.of_key(seats).key.is_some();
        for seat in seats.keys().filter_map(|s| seen.get(s)).filter(|s| only.as_ref().is_none_or(|o| o == **s)) {
            let mine = all.iter().filter(|r| r.at >= since && &&r.seat == seat);
            let (calls, errors) = mine.fold((0, 0), |(c, e), r| (c + 1, e + u64::from(r.refused)));
            let blank = Told::default();
            let t = told.get(seat.as_str()).unwrap_or(&blank);
            let head = format!("  {seat} on {label}: {calls} requests, {errors} 429s, key peak {:.2}M tokens in a minute", t.peak_per_min / 1e6);
            if !bound {
                lines.push(format!("{head}; NO LIMIT on record for its key: never slowed, never refused, no lane count, no target"));
                continue;
            }
            lines.push(format!("{head}; would slow it in {} minutes (longest wait {:.1} s a shell call), refuse its builders for 429s in at most {}, \
                                hold its idle lanes back at the token line in {}", t.slowed, t.longest_s, t.refused, t.at_line));
            if t.slowed > 0 { slowed.push(seat.as_str()); }
            if t.refused > 0 { refused.push(seat.as_str()); }
        }
    }
    let list = |v: &[&str]| if v.is_empty() { "none".to_owned() } else { v.join(", ") };
    lines.push(format!("seats it would slow: {}; seats whose builders it would refuse for 429s: {}", list(&slowed), list(&refused)));
    lines.push("UNKNOWN: refusals at a builder ceiling, and every target move (how many builders ran at a past minute is kept nowhere)".into());
    Ok(lines)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(seat: &str, at: f64, cached: i64, uncached: i64, status: i64) -> Value {
        json!({"v": 1, "kind": "request", "ts": at, "at": at, "seat": seat, "provider": "openai-compatible-vendor", "model": "any-flash",
               "failed": status != 200, "fail": {"status_code": status, "body": if status == 429 { "Limit: 10000000 tokens/minute." } else { "" }},
               "latency_ms": 2000, "user_agent": "seat/1",
               "token_breakdown": {"schema_version": 2, "quality": "complete", "token_accounting": "subset", "unclassified_tokens": 0,
                                   "total_tokens": cached + uncached + 1000,
                                   "input": {"total_tokens": cached + uncached, "uncached_tokens": uncached, "cache_read_tokens": cached, "cache_write_tokens": 0},
                                   "output": {"total_tokens": 1000, "non_reasoning_tokens": 600, "reasoning_tokens": 400}}})
    }

    #[test]
    fn a_ledger_request_reads_as_the_collectors_row_did() {
        let skip = ["Python-urllib".to_owned()];
        let got = from_ledger(&request("s", 60.0, 9_000, 500, 200).to_string(), &skip).unwrap();
        assert_eq!((got.at, got.seat.as_str(), got.uncached, got.output, got.all, got.refused), (60.0, "s", 500, 1000, Some(10_500), false));
        assert_eq!((got.latency_ms, got.named), (Some(2000.0), None));
        let refused = from_ledger(&request("s", 60.0, 0, 0, 429).to_string(), &skip).unwrap();
        assert_eq!((refused.refused, refused.named.as_deref(), refused.overload), (true, Some("tokens/minute"), false));
        let mut unread = request("s", 60.0, 9_000, 500, 200);
        unread["token_breakdown"]["quality"] = json!("partial");
        assert_eq!(from_ledger(&unread.to_string(), &skip).unwrap().all, None, "a count not complete is UNKNOWN, never a sum");
        let mut probe = request("s", 60.0, 1, 1, 200);
        probe["user_agent"] = json!("Python-urllib/3.12");
        assert!(from_ledger(&probe.to_string(), &skip).is_none());
        assert!(from_ledger(&json!({"kind": "read", "of": "request", "seat": "s", "ts": 60.0}).to_string(), &skip).is_none());
        // The provider whose rows are stamped independent while its input holds the cached part: counted once.
        let mut whole = request("s", 60.0, 9_000, 10_000, 200);
        whole["provider"] = json!("morph");
        whole["token_breakdown"]["token_accounting"] = json!("independent");
        let got = from_ledger(&whole.to_string(), &skip).unwrap();
        assert_eq!((got.uncached, got.all), (1_000, Some(11_000)));
    }

    /// Two seats draw the same 12M a minute with the same refusals; only the one on the limits record's provider would have
    /// been slowed or refused, and the report leaves nothing behind.
    #[test]
    fn the_report_names_the_seats_it_would_slow_and_refuse_and_keeps_nothing() {
        let base = std::env::var_os("FRONT_TEST_TMP").map_or_else(std::env::temp_dir, PathBuf::from);
        let root = base.join(format!("pace-ledger-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let k = Knobs::of(&root, &Settings::empty());
        std::fs::create_dir_all(k.limits_file.parent().unwrap()).unwrap();
        std::fs::write(&k.limits_file, json!({"provider": "vendor", "limits": {"per_minute": {
            "total_tokens_all_models_including_cached": 10_000_000,
            "flash": {"uncached_input_tokens": 700_000, "output_tokens": 70_000}}}}).to_string()).unwrap();
        let now: f64 = 1_796_400_000.0 + 7200.0;
        let mut body = String::new();
        for seat in ["own", "other"] {
            // Four minutes of it: the fair share is read over the two whole minutes before the newest row's.
            for n in 0..120 {
                let at = now - 3600.0 + f64::from(n) * 2.0;
                body += &(request(seat, at, 380_000, 20_000 + i64::from(n), if n % 5 == 0 { 429 } else { 200 }).to_string() + "\n");
            }
        }
        let (y, m, d) = fleetd_infra::time::civil_from_days((now / 86400.0).floor() as i64);
        std::fs::write(root.join(format!("proxy-usage-{y:04}-{m:02}-{d:02}.jsonl")), body).unwrap();
        let records = BTreeMap::from([("own".to_owned(), json!({"provider": "vendor", "plan": "p"})), ("other".to_owned(), json!({}))]);
        let before = std::fs::read_dir(&root).unwrap().count();
        let got = report(&root, &[], &records, now, &k).unwrap();
        let line = |head: &str| got.iter().find(|l| l.trim_start().starts_with(head)).unwrap_or_else(|| panic!("{head}: {got:#?}")).clone();
        assert!(got[0].contains("REPORT ONLY"), "{got:#?}");
        assert!(line("other on other: 120 requests, 24 429s").contains("NO LIMIT"), "{got:#?}");
        let own = line("own on vendor/p: 120 requests, 24 429s");
        assert!(!own.contains("would slow it in 0 minutes") && !own.contains("at most 0,"), "{own}");
        assert_eq!(line("seats it would slow"), "seats it would slow: own; seats whose builders it would refuse for 429s: own");
        assert!(line("UNKNOWN").contains("builder ceiling"));
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), before, "nothing written");
        assert!(!k.state_file.exists());
        assert!(report(&root, &["--hours".into(), "none".into()], &records, now, &k).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }
}
