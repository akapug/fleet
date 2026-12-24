//! THE PRODUCER GAP THIS CLOSES. The proxy now writes `allowance_details`, and the front's `proxyusage::curate`
//! keeps it as the row's `allowance` block; this reader folds those rows.
//!
//! A LEDGER WITH OPENCODE-GO ROWS AND NO ALLOWANCE IS UNKNOWN, NOT AN EMPTY READING: reading it as "no counted request
//! yet" reports an idle key when the truth is a producer that does not write the field. The fold is incremental and
//! checkpointed (the same `ledger_resume` cursor the other ledger readers use), so a pass costs what was appended.

use crate::settings::Settings;
use fleetd_infra::ledger_resume::{self, bits_json, bits_of, checkpoint_path, fold_kept, pace_this_thread, Checkpoint, LedgerCursor};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The fold's source files, whose code shapes its checkpoint (a stamp mismatch refolds, never resumes into another
/// shape): this file alone.
pub const SHAPING_SOURCES: &[(&str, &[u8])] = &[("rust/crates/fleetd-planner/src/goallowance.rs", include_bytes!("goallowance.rs"))];
const CHECKPOINT_V: i64 = 1;
const CKPT_NAME: &str = "goallowance";
const FOLD_KIND: &str = "opencode-go-allowance";

/// The vendor's window rules (opencode.ai/docs/go#usage-limits): a share of the monthly allowance and the window it is
/// measured over. The 5-hour window starts when the first request uses the allowance; the weekly window resets Monday
/// 00:00 UTC; the monthly allowance resets on the paid period, which no response carries.
pub const FIVE_H_S: f64 = 5.0 * 3600.0;
pub const FIVE_H_SHARE: f64 = 0.20;
pub const WEEKLY_SHARE: f64 = 0.50;
/// The plan whose published limits bound the windows (`golimits`' `go` row).
pub const PLAN: &str = "go";
/// The fold key of a row that names no `source`: its own group, never folded into a named key's windows.
pub const UNKEYED: &str = "(no key)";
/// One window as the board's JSON carries it.
pub fn windows_json(w: &BTreeMap<&'static str, Window>) -> Value {
    let one = |x: &Window| json!({"used": x.used, "limit": x.limit, "share": x.share, "resets_at": x.resets_at, "why": x.why});
    json!({"5h": one(&w["5h"]), "weekly": one(&w["weekly"]), "monthly": one(&w["monthly"])})
}

pub fn lines_of_board(got: &Value) -> Vec<String> {
    let parts = got.as_array().filter(|a| a.len() == 2 || a.len() == 3);
    let Some(parts) = parts else {
        return lines(None, Some("the board carries no Go usage reading"));
    };
    let why = parts[1].as_str();
    let census: Census = parts.get(2).and_then(Value::as_object).map(|o| {
        o.iter().filter_map(|(seat, c)| Some((seat.clone(), [c.get(0)?.as_i64()?, c.get(1)?.as_i64()?]))).collect()
    }).unwrap_or_default();
    let mut out = lines_of_keys(&parts[0], why);
    out.extend(census_lines(&census));
    out
}

fn lines_of_keys(keys: &Value, why: Option<&str>) -> Vec<String> {
    let Some(keys) = keys.as_object() else { return lines(None, why) };
    let mut folded: Folded = BTreeMap::new();
    for (key, models) in keys.iter().filter_map(|(k, m)| Some((k, m.as_object()?))) {
        for (model, wins) in models {
            let Some(wins) = wins.as_object() else { continue };
            let mut one: Windows = BTreeMap::new();
            for name in ["5h", "weekly", "monthly"] {
                let w = &wins[name];
                one.insert(name, Window {
                    used: w["used"].as_f64().unwrap_or(0.0),
                    limit: w["limit"].as_f64(),
                    share: w["share"].as_f64(),
                    resets_at: w["resets_at"].as_f64(),
                    why: w["why"].as_str().map(str::to_owned),
                });
            }
            folded.entry(key.clone()).or_default().insert(model.clone(), one);
        }
    }
    lines(Some(&folded), why)
}

pub const LINE_HEAD: &str = "  opencode-go usage (the seat's own keys, opencode.allowance):";

/// The code stamp of the fold's shaping sources (length-prefixed framing, the same scheme `usagefold` uses).
pub fn code_stamp() -> &'static str {
    static STAMP: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    STAMP.get_or_init(|| {
        let mut parts: Vec<Vec<u8>> = vec![b"goallowance-code-stamp-v1\0".to_vec()];
        for (name, bytes) in SHAPING_SOURCES {
            parts.push((name.len() as u64).to_le_bytes().to_vec());
            parts.push((bytes.len() as u64).to_le_bytes().to_vec());
            parts.push(name.as_bytes().to_vec());
            parts.push(bytes.to_vec());
        }
        let refs: Vec<&[u8]> = parts.iter().map(Vec::as_slice).collect();
        format!("sha256:{}", fleetd_infra::crypto::hex_encode(&fleetd_infra::crypto::sha256(&refs)))
    })
    .as_str()
}

/// The Monday 00:00 UTC the vendor's weekly window resets on, at or before `now`.
pub fn week_start(now: f64) -> f64 {
    let days = (now / 86400.0).floor();
    (days - (days + 3.0) % 7.0) * 86400.0 // 1970-01-01 was Thursday, so Monday has (days + 3) % 7 == 0
}

/// One window's use against the vendor's share: `used`, the `limit` when a monthly one is published, the `share` of it,
/// the `resets_at` instant where one is known, and `why` when a figure is UNKNOWN.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Window {
    pub used: f64,
    pub limit: Option<f64>,
    pub share: Option<f64>,
    pub resets_at: Option<f64>,
    pub why: Option<String>,
}

/// `{5h, weekly, monthly}` for `rows` (`[(at, counted)]`) against the model's `monthly_limit` where one is known.
///
/// A window with no counted row reads used 0 and a share of 0 when the limit is known, and UNKNOWN with its reason when
/// the limit is not: a share needs a denominator. The monthly window's reset is the vendor's paid period, so it is
/// UNKNOWN with that reason; its `used` is the sum of the rows the ledger holds.
pub fn windows(rows: &[(f64, f64)], now: f64, monthly_limit: Option<f64>) -> BTreeMap<&'static str, Window> {
    let limit = monthly_limit.filter(|l| l.is_finite());
    let counted: Vec<(f64, f64)> = rows.iter().copied().filter(|(at, c)| at.is_finite() && c.is_finite()).collect();
    let since_week = week_start(now);
    let five: Vec<(f64, f64)> = counted.iter().copied().filter(|(at, _)| (0.0..FIVE_H_S).contains(&(now - at))).collect();
    let week: Vec<(f64, f64)> = counted.iter().copied().filter(|(at, _)| *at >= since_week).collect();
    let five_reset = five.iter().map(|(at, _)| *at).fold(None, |m: Option<f64>, at| Some(m.map_or(at, |m| m.min(at)))).map(|m| m + FIVE_H_S);
    let mut out = BTreeMap::new();
    for (name, mine, share, resets) in [
        ("5h", &five, FIVE_H_SHARE, five_reset),
        ("weekly", &week, WEEKLY_SHARE, Some(since_week + 7.0 * 86400.0)),
        ("monthly", &counted, 1.0, None),
    ] {
        let used = (mine.iter().map(|(_, c)| *c).sum::<f64>() * 1e6).round() / 1e6;
        let window_limit = limit.map(|l| (l * share * 1e6).round() / 1e6);
        let got_share = window_limit.filter(|l| *l != 0.0).map(|l| (used / l * 1e4).round() / 1e4);
        let why = if limit.is_none() {
            Some("no published monthly limit for this model (the opencode-go limits record)".to_owned())
        } else if name == "monthly" {
            Some("the monthly allowance resets on the paid period, which no response carries".to_owned())
        } else {
            None
        };
        out.insert(name, Window { used, limit: window_limit, share: got_share, resets_at: resets, why });
    }
    out
}

/// `{key: {model: windows}}` for every key and model `rows` name, `limits` being `{model: monthly_limit}`.
///
/// The vendor's windows are PER KEY: each key is its own workspace with its own monthly allowance and reset, so a fold
/// that summed keys would divide one key's spend by a limit that is not its own. A row with no `source` folds under
/// [`UNKEYED`], never silently into a named key's windows.
pub fn fold(rows: &[Value], now: f64, limits: &BTreeMap<String, f64>) -> Folded {
    let mut by: BTreeMap<(String, String), Vec<(f64, f64)>> = BTreeMap::new();
    for r in rows {
        let Some(model) = r.get("model").and_then(Value::as_str) else { continue };
        let key = r.get("source").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or(UNKEYED);
        let (Some(at), Some(counted)) = (r.get("at").and_then(Value::as_f64), r.get("counted").and_then(Value::as_f64)) else { continue };
        by.entry((key.to_owned(), model.to_owned())).or_default().push((at, counted));
    }
    let mut out: Folded = BTreeMap::new();
    for ((key, model), mine) in by {
        let got = windows(&mine, now, limits.get(&model).copied());
        out.entry(key).or_default().insert(model, got);
    }
    out
}

/// One model's three windows, one key's models, or every key's: the fold's nested shape.
pub type Windows = BTreeMap<&'static str, Window>;
pub type KeyFold = BTreeMap<String, Windows>;
pub type Folded = BTreeMap<String, KeyFold>;

/// The board lines (`goallowance.lines`): per key and model, the 5-hour, weekly and monthly use against the vendor's
/// shares, each with its reset where one is known. A reader that could not read says UNKNOWN with its reason; a key and
/// model with no counted row says so rather than a zero it did not measure.
pub fn lines(folded: Option<&Folded>, why: Option<&str>) -> Vec<String> {
    let Some(folded) = folded else {
        return vec![format!("{LINE_HEAD} UNKNOWN ({})", why.filter(|w| !w.is_empty()).unwrap_or("not read"))];
    };
    let mut out = vec![LINE_HEAD.to_owned()];
    if folded.is_empty() {
        out.push("    no counted request in the proxy-usage ledger yet".to_owned());
        return out;
    }
    for (key, model, got) in folded.iter().flat_map(|(k, ms)| ms.iter().map(move |(m, g)| (k, m, g))) {
        let mut cells = Vec::new();
        for (name, label) in [("5h", "5h"), ("weekly", "weekly"), ("monthly", "monthly")] {
            let w = &got[name];
            match w.share {
                None => cells.push(format!("{label} UNKNOWN ({})", w.why.as_deref().unwrap_or("not read"))),
                Some(sh) => cells.push(format!("{label} {} of {} ({}%)", w.used, w.limit.unwrap_or_default(), (100.0 * sh).round())),
            }
        }
        out.push(format!("    {:<16} {:<24} {}", key, model, cells.join("; ")));
    }
    out
}

/// The census line under the board's Go usage: per seat, how many of today's (UTC) Go request rows carried the vendor's
/// allowance, so a proxy that drops `usage.opencode` shows as its own zero even while another seat's rows fold.
pub fn census_lines(census: &Census) -> Vec<String> {
    if census.is_empty() {
        return Vec::new();
    }
    let cells: Vec<String> = census.iter().map(|(seat, [with, without])| format!("{seat} {with} of {}", with + without)).collect();
    let dropping: Vec<&str> = census.iter().filter(|(_, [with, without])| *with == 0 && *without > 0).map(|(s, _)| s.as_str()).collect();
    let mut line = format!("    allowance census, Go request rows carrying it today (UTC): {}", cells.join("; "));
    if !dropping.is_empty() {
        line.push_str(&format!(
            " — {} carry none: that seat's proxy drops usage.opencode (the allowance-carrying CLIProxyAPI build is not the one it runs)",
            dropping.join(", ")
        ));
    }
    vec![line]
}

/// Per seat, today's Go request rows `[with the allowance, without it]`: the census that makes a dropped field a zero.
pub type Census = BTreeMap<String, [i64; 2]>;
/// The fold key of a Go row that names no `seat`.
pub const UNSEATED: &str = "(no seat)";

/// The ledger holding the meter's rows (`proxyusage.LEDGER` under the state root).
pub fn ledger_path(root: &Path) -> PathBuf {
    root.join(crate::tokencost::LEDGER)
}

/// One allowance row the fold keeps: the model, when it was counted, the dollars and whose allowance they drew.
#[derive(Clone, Debug)]
struct HeldRow {
    model: String,
    at: f64,
    counted: f64,
    billing_source: Option<String>,
    source: Option<String>,
}

/// The row one ledger line carries, or None for any other line: a `request` row whose `allowance` block holds a number.
fn allowance_row(ev: &Value) -> Option<HeldRow> {
    if ev.get("kind").and_then(Value::as_str) != Some("request") {
        return None;
    }
    let got = ev.get("allowance")?.as_object()?;
    let counted = got.get("counted").and_then(Value::as_f64).filter(|n| n.is_finite())?;
    let at = ev.get("at").and_then(Value::as_f64)?;
    let model = ev.get("model").or_else(|| ev.get("requested_model")).and_then(Value::as_str)?;
    Some(HeldRow {
        model: model.to_owned(),
        at,
        counted,
        billing_source: got.get("billing_source").and_then(Value::as_str).map(str::to_owned),
        source: ev.get("source").and_then(Value::as_str).map(str::to_owned),
    })
}

/// True for a Go `request` row, whatever it carries: the count that tells a producer gap from an idle key.
fn go_request(ev: &Value) -> bool {
    ev.get("kind").and_then(Value::as_str) == Some("request")
        && ev.get("provider").and_then(Value::as_str).is_some_and(|p| p.to_ascii_lowercase().contains("opencode"))
}

/// The held allowance rows and, per UTC day and seat, the Go request rows seen with and without one (never invented
/// as zeros).
#[derive(Default)]
pub struct AllowanceFold {
    floor: f64,
    rows: Vec<Value>,
    census: BTreeMap<i64, Census>,
}

fn utc_day_of(at: f64) -> i64 {
    (at / 86400.0).floor() as i64
}

impl AllowanceFold {
    fn new(floor: f64) -> Self {
        Self { floor, ..Self::default() }
    }

    fn prune(&mut self, floor: f64) {
        self.rows.retain(|r| r.get("at").and_then(Value::as_f64).is_some_and(|at| at >= floor));
        self.census.retain(|day, _| *day >= utc_day_of(floor));
        self.floor = floor;
    }

    fn fold_line(&mut self, line: &str) {
        let Ok(ev) = fleetd_infra::json::decode::<Value>(line.as_bytes()) else { return };
        let at = ev.get("at").and_then(Value::as_f64).or_else(|| ev.get("ts").and_then(Value::as_f64)).unwrap_or(0.0);
        if at < self.floor {
            return;
        }
        let held = allowance_row(&ev);
        if go_request(&ev) {
            let seat = ev.get("seat").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or(UNSEATED);
            self.census.entry(utc_day_of(at)).or_default().entry(seat.to_owned()).or_default()[usize::from(held.is_none())] += 1;
        }
        if let Some(r) = held {
            let mut row = Map::new();
            row.insert("model".into(), Value::String(r.model));
            row.insert("at".into(), json!(r.at));
            row.insert("counted".into(), json!(r.counted));
            if let Some(b) = r.billing_source {
                row.insert("billing_source".into(), Value::String(b));
            }
            if let Some(s) = r.source {
                row.insert("source".into(), Value::String(s));
            }
            self.rows.push(Value::Object(row));
        }
    }
}

impl Checkpoint for AllowanceFold {
    const KIND: &'static str = FOLD_KIND;

    fn save(&self) -> Value {
        json!({"v": CHECKPOINT_V, "code_stamp": code_stamp(), "floor": bits_json(self.floor),
               "census": self.census.iter().map(|(d, c)| (d.to_string(), json!(c))).collect::<Map<String, Value>>(), "rows": self.rows})
    }

    fn load(doc: &Value) -> Option<Self> {
        let o = doc.as_object()?;
        if o.get("v")?.as_i64()? != CHECKPOINT_V || o.get("code_stamp")?.as_str()? != code_stamp() {
            return None;
        }
        Some(Self {
            floor: bits_of(o.get("floor")?)?,
            census: o.get("census")?.as_object()?.iter().map(|(d, c)| Some((d.parse().ok()?, serde_json::from_value(c.clone()).ok()?))).collect::<Option<_>>()?,
            rows: o.get("rows")?.as_array()?.clone(),
        })
    }

    fn rebase(&mut self, dropped: u64) -> bool {
        // Rows carry no byte offsets, so a receipted head trim only moves the floor's own reading; the rows it kept are
        // still valid by their clocks.
        let _ = dropped;
        true
    }
}

pub(crate) type FoldSlot = std::sync::Mutex<Option<(LedgerCursor, AllowanceFold)>>;

/// The answer a board read prints: the folded windows, or why they did not read, and today's census.
pub type BoardReading = (Option<Folded>, Option<String>, Census);

/// Fold the ledger's appended bytes and answer ([folded], why) for `plan`'s published limits.
///
/// `months` is `{model: monthly_limit}` from the opencode-go limits record ([`crate::golimits::monthly_limits`]); the
/// `retain_s` is how far back a counted row is kept (the ledger keeps 30 days, its readers 8). None of the rows yet and
/// Go rows in the ledger: UNKNOWN naming the producer gap, never "no counted request yet".
pub fn read_board(root: &Path, s: &Settings, now: f64, months: &BTreeMap<String, f64>, slot: &mut Option<(LedgerCursor, AllowanceFold)>) -> BoardReading {
    let path = ledger_path(root);
    if !ledger_resume::has_ledger(&path) {
        return (None, Some(format!("no proxy-usage ledger at {}", path.display())), Census::new());
    }
    let retain_s = s.number("proxyusage.retain_s").unwrap_or(691_200.0);
    let floor = now - retain_s;
    let ckpt = checkpoint_path(&path, CKPT_NAME);
    if slot.is_none() {
        *slot = ledger_resume::load(&ckpt);
    }
    if let Some((_, f)) = slot.as_mut() {
        if floor < f.floor {
            *slot = None;
        } else {
            f.prune(floor);
        }
    }
    pace_this_thread(s.number("seats.facts_cold_fold_mb_s").unwrap_or(8.0));
    let folded = fold_kept(&path, &ckpt, slot, Some(floor), || AllowanceFold::new(floor), |f, _, line| f.fold_line(line));
    pace_this_thread(0.0);
    let Err(e) = folded else {
        let (_, f) = slot.as_mut().expect("a fold that read holds its state");
        f.prune(floor);
        let today = f.census.get(&utc_day_of(now)).cloned().unwrap_or_default();
        if f.rows.is_empty() {
            let n: i64 = f.census.values().flat_map(|c| c.values()).map(|[_, without]| without).sum();
            if n > 0 {
                return (None, Some(format!(
                    "{n} opencode-go request row(s) carry no allowance field: the proxies still run the binary that parses \
                     `usage.opencode.allowance` and drops it, so the vendor's number never reaches the ledger (the reader is \
                     ready; the producer is not)"
                )), today);
            }
        }
        return (Some(fold(&f.rows, now, months)), None, today);
    };
    (None, Some(format!("the proxy-usage ledger did not fold: {e}")), Census::new())
}

#[cfg(test)]
mod tests {
    use super::*;
    use fleetd_infra::ledger_resume::{daily_path_for_day, utc_day};
    use serde_json::json;

    const NOW: f64 = 1_796_400_060.0;

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("g5-goallowance-{tag}-{}-{}", std::process::id(), NOW as i64));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".state")).unwrap();
        dir
    }

    fn write_rows(root: &Path, rows: &[Value]) {
        let ledger = root.join(crate::tokencost::LEDGER);
        let path = daily_path_for_day(&ledger, utc_day(NOW - 60.0));
        let mut text = String::new();
        for r in rows { text.push_str(&serde_json::to_string(r).unwrap()); text.push('\n'); }
        std::fs::write(path, text).unwrap();
    }

    fn go_row(at: f64, counted: Option<f64>) -> Value {
        let mut r = json!({"v": 1, "kind": "request", "at": at, "ts": at, "model": "glm-5.3",
                           "provider": "openai-compatible-opencode-go", "source": "cred:12345678"});
        if let Some(c) = counted { r["allowance"] = json!({"counted": c, "billing_source": "go"}); }
        r
    }

    #[test]
    fn the_fold_reads_allowance_rows_from_the_ledger_and_folds_them_by_key_and_model() {
        let root = scratch("rows");
        write_rows(&root, &[go_row(NOW - 120.0, Some(0.012)), go_row(NOW - 60.0, Some(0.5))]);
        let s = Settings::empty();
        let limits = BTreeMap::from([("glm-5.3".to_owned(), 10.0)]);
        let mut slot = None;
        let (folded, why, _) = read_board(&root, &s, NOW, &limits, &mut slot);
        assert_eq!(why, None);
        let folded = folded.expect("rows folded");
        let five = &folded["cred:12345678"]["glm-5.3"]["5h"];
        assert_eq!(five.used, 0.512);
        assert_eq!(five.limit, Some(2.0));
        let text = lines(Some(&folded), None).join("\n");
        assert!(text.contains(LINE_HEAD), "{text}");
        assert!(text.contains("glm-5.3"), "{text}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_ledger_of_go_rows_with_no_allowance_is_unknown_naming_the_producer_gap() {
        let root = scratch("gap");
        write_rows(&root, &[go_row(NOW - 120.0, None), go_row(NOW - 60.0, None)]);
        let mut slot = None;
        let (folded, why, _) = read_board(&root, &Settings::empty(), NOW, &BTreeMap::new(), &mut slot);
        assert!(folded.is_none());
        let why = why.expect("a reason");
        assert!(why.contains("2 opencode-go request row(s) carry no allowance field"), "{why}");
        assert!(why.contains("the producer is not"), "{why}");
        let text = lines(None, Some(&why)).join("\n");
        assert!(text.contains("UNKNOWN"), "{text}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_board_prints_the_producer_gap_not_an_idle_key() {
        let root = scratch("board-gap");
        write_rows(&root, &[go_row(NOW - 120.0, None), go_row(NOW - 60.0, None)]);
        let mut slot = None;
        let (folded, why, census) = read_board(&root, &Settings::empty(), NOW, &BTreeMap::new(), &mut slot);
        let doc = crate::board::go_usage_json(folded, why, &census);
        let text = lines_of_board(&doc).join("\n");
        assert!(!text.contains("no counted request"), "an unread fold printed as an idle key: {text}");
        assert!(text.contains("UNKNOWN (2 opencode-go request row(s) carry no allowance field"), "{text}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_census_counts_each_seats_go_rows_with_and_without_the_allowance() {
        let root = scratch("census");
        let seat = |mut r: Value, s: &str| { r["seat"] = json!(s); r };
        write_rows(&root, &[seat(go_row(NOW - 120.0, Some(0.25)), "ocgo-a"), seat(go_row(NOW - 90.0, None), "ocgo-a"),
                            seat(go_row(NOW - 60.0, None), "ocgo-b"), seat(go_row(NOW - 30.0, None), "ocgo-b"),
                            json!({"v": 1, "kind": "request", "at": NOW - 20.0, "ts": NOW - 20.0, "provider": "codex", "seat": "c"})]);
        let mut slot = None;
        let (folded, why, census) = read_board(&root, &Settings::empty(), NOW, &BTreeMap::new(), &mut slot);
        assert_eq!(census, Census::from([("ocgo-a".to_owned(), [1, 1]), ("ocgo-b".to_owned(), [0, 2])]), "only Go rows, per seat");
        let text = lines_of_board(&crate::board::go_usage_json(folded, why, &census)).join("\n");
        assert!(text.contains("ocgo-a 1 of 2; ocgo-b 0 of 2"), "{text}");
        assert!(text.contains("ocgo-b carry none"), "{text}");
        assert!(!text.contains("ocgo-a carry none"), "{text}");
        // The census survives the checkpoint a resident reloads.
        let saved = slot.as_ref().unwrap().1.save();
        assert_eq!(AllowanceFold::load(&saved).expect("reloads").census, slot.unwrap().1.census);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_missing_ledger_is_unknown_and_a_second_pass_reads_only_appended_bytes() {
        let root = scratch("resume");
        let mut slot = None;
        let (folded, why, _) = read_board(&root, &Settings::empty(), NOW, &BTreeMap::new(), &mut slot);
        assert!(folded.is_none());
        assert!(why.unwrap().contains("no proxy-usage ledger"));
        write_rows(&root, &[go_row(NOW - 120.0, Some(0.25))]);
        let (folded, why, _) = read_board(&root, &Settings::empty(), NOW, &BTreeMap::new(), &mut slot);
        assert_eq!(why, None);
        assert_eq!(folded.expect("folded")["cred:12345678"]["glm-5.3"]["5h"].used, 0.25);
        // A row appended after the cursor is folded on the next pass; the earlier one is not counted twice.
        let ledger = root.join(crate::tokencost::LEDGER);
        let path = daily_path_for_day(&ledger, utc_day(NOW - 60.0));
        let mut fh = std::fs::OpenOptions::new().append(true).open(path).unwrap();
        use std::io::Write;
        writeln!(fh, "{}", serde_json::to_string(&go_row(NOW - 30.0, Some(0.5))).unwrap()).unwrap();
        let (folded, _, _) = read_board(&root, &Settings::empty(), NOW, &BTreeMap::new(), &mut slot);
        assert_eq!(folded.expect("folded")["cred:12345678"]["glm-5.3"]["5h"].used, 0.75);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_window_shares_follow_the_vendors_rules() {
        let now = 1_763_500_000.0;
        let got = windows(&[(now - 60.0, 0.5)], now, Some(10.0));
        assert!((got["5h"].limit.unwrap() - 2.0).abs() < 1e-9);
        assert!((got["weekly"].limit.unwrap() - 5.0).abs() < 1e-9);
        assert!((got["5h"].share.unwrap() - 0.25).abs() < 1e-9);
        assert!(got["monthly"].why.as_deref().unwrap_or("").contains("paid period"));
        assert_eq!(windows(&[(now - 60.0, 0.5)], now, None)["5h"].share, None, "a share needs a denominator");
    }

    #[test]
    fn the_fold_is_per_key_and_an_unkeyed_row_never_joins_a_named_key() {
        let now = 1_763_500_000.0;
        let rows = [json!({"model": "m", "at": now - 10.0, "counted": 1.0, "source": "a@x"}),
                    json!({"model": "m", "at": now - 10.0, "counted": 2.0}),
                    json!({"model": "m", "at": now - 10.0, "counted": 4.0, "source": "a@x"})];
        let got = fold(&rows, now, &BTreeMap::new());
        assert_eq!(got["a@x"]["m"]["5h"].used, 5.0);
        assert_eq!(got[UNKEYED]["m"]["5h"].used, 2.0);
    }
}
