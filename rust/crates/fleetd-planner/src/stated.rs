//! `fleet capacity stated`: one durable ledger of the usage numbers a person (or a reader) states for an account, one
//! door to write it, and the folds every usage consumer reads beside its programmatic readings (gen3 fleetd/usagestated.py).
//!
//! THE GAP (owner 11-20 ~18:55Z): fleet's pool and cred sensors only know an account's usage when its family has a
//! programmatic reader. For an account with no readable API the owner pastes the console's numbers ("Monthly / 100% used /
//! Resets in 16d 8h"), and those numbers were lost and re-asked. A monthly reset date is the fact that decides whether a
//! seat is worth waking for two weeks.
//!
//! THE LEDGER is `<global>/.state/usage-stated.jsonl`, append-only, one row per stated window reading:
//! `{v, family, account, seats[], window, used_pct, resets_at, read_at, source, by, note}`. Rows are never rewritten: a
//! newer row for the same (family, account, window) supersedes an older one by `read_at`, whatever its source. The seats
//! an account pays for are every seat any of its rows names (seats are membership, not a reading).
//!
//! THE DOOR (`fleet capacity stated`):
//!   stated [--json]                                   the newest reading per (family, account, window), its age, reset
//!   stated add --family F --account A --window W --used PCT [--resets-at ISO | --resets-in "16d 8h"] [--seat S ...]
//!              [--source owner|owner-paste|programmatic] [--read-at ISO] [--note T]
//!   stated paste --family F --account A [--seat S ...] [--read-at ISO] [--note T] [--text T]   (console block on stdin)
//! A reading whose newest row already says the same percent and reset (within `evenpace.reset_tolerance_s`, or the
//! countdown's own rounding) writes nothing: the same console pasted twice is one reading (unchanged.py `Unchanged`).
//!
//! WHAT THIS PORT OWNS, and what it does not. The door (list/add/paste), the ledger append, and the folds `newest`,
//! `account_seats`, `standing`, `walls`, `seat_wall`, `wall_text`, `lift_hint`, `_age`, `load` are ported here, each a
//! self-contained function over rows. NOT ported here, each because its host is another duty or a not-yet-built module,
//! and named so it is a plan and not a stub:
//!   * `merge_rooms`/`covered`/`_pool_word` (gen3 :404-498) build the longtail rooms from vendorread.PROVIDERS
//!     (duty 1) and burnread.LONGTAIL_FAMILIES (duty 10, not built). `pools` is ported and reads `pool_rows`, which
//!     skips rows whose `by` is `proxywall::BY` (gen3 `usagestated.pools`, 3b25fe6ce73e): a proxy-dead wall is
//!     seat-health evidence, never a pool;
//!   * `stated_points` and `matches` (gen3 :381-401) live with the pool fold that joins them (crate::publisher).
//!
//! CITATION MAP: each ported Rust function mirrors the gen3 function named here (fleetd/usagestated.py unless noted); every
//! expected value in the tests comes from running that gen3 function, never from re-reading its assertions:
//!   `family_word` :116, `window_word` :121, `span` :126/`:132`, `_epoch` :145 (which calls pk.parse_ts_epoch pk.py:327,
//!   with `_TS_SHAPE` pk.py:319, `_END_OF_DAY` pk.py:324), `stamp` :156, `parse_paste` :161, `make_row` :209,
//!   `num` (`_num`) :95, `clean` (`_clean`) :236, `load` :251, `newest` :292, `account_seats` :303, `ttl_s` :315,
//!   `standing` :320, `walls` :333, `seat_wall` :345, `age` (`_age`) :355, `wall_text` :362, `lift_hint` :369, `same`
//!   (`_same`) :502, `append` :508, `write_rows` (the ledger write through ledgerfile.py `append` :470 /
//!   `append_rows_unlocked` :426 / `_private` :91 / `MAX_EVENT_BYTES` :32 / `_lock_fd` :334), `list_lines` :544,
//!   `json_doc` :570, `parse` (`_parse`) :585, `serve` :614, `path` :106.
//!
//! The reader side (seats/state.py `stated_wall`, seats/resume.py, key429.py `state_walls`) consumes `seat_wall` and
//! `wall_text`; those functions are ported and tested here, and their callers land with their own duties.
//!
//! THE SEAL. gen3 writes each row through fleetd/ledgerfile.py, which advances a causal `.chain` sidecar under the ledger
//! flock. Nothing in gen3's reader path (`load`, above) reads the sidecar: it is byte-for-byte a plain line loop. This port
//! writes the row durably under the SAME flock gen3's writer takes (`<ledger>.lock`, so the two contend on one inode) and
//! syncs it, but leaves the `.chain` to gen3's own `ledgerfile.append`, which observes and re-seals an unsealed suffix on
//! its next write (the codec lives in duty 8's fleetd-tasks crate, documented "move to base"; coupling this duty to it is
//! not this slice's). A gen5 row is therefore a valid unsealed line gen3 recovers, never a format gen3 cannot read.

use crate::capverbs;
use crate::settings::Settings;
use crate::Verb;
use fleetd_infra::duty::CliAnswer;
use fleetd_infra::fs::LockGuard;
use fleetd_infra::text::repr;
use fleetd_infra::time::{age_dh, UtcTimestamp};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Instant;

/// The ledger's file name, beneath `<state root>/.state/` (gen3 usagestated.NAME, `path`).
pub const NAME: &str = "usage-stated.jsonl";
pub const VERSION: i64 = 1;

/// The windows a reading can name (gen3 WINDOWS keys), in the order a refusal lists them.
const WINDOWS: [&str; 4] = ["5h", "daily", "weekly", "monthly"];
/// The spellings a person or a console uses for a window (gen3 WINDOW_WORDS).
const WINDOW_WORDS: &[(&str, &str)] = &[
    ("5h", "5h"), ("5-hour", "5h"), ("5hour", "5h"), ("rolling", "5h"), ("session", "5h"),
    ("daily", "daily"), ("day", "daily"), ("1d", "daily"), ("24h", "daily"),
    ("weekly", "weekly"), ("week", "weekly"), ("7d", "weekly"),
    ("monthly", "monthly"), ("month", "monthly"), ("30d", "monthly"),
];
/// The sources a reading may name (gen3 SOURCES).
const SOURCES: [&str; 3] = ["owner-paste", "owner", "programmatic"];
/// The family words a producer uses for a family a person names otherwise (gen3 FAMILY_ALIASES).
const FAMILY_ALIASES: &[(&str, &str)] = &[("claude", "anthropic")];

/// Countdown units in seconds (gen3 _UNITS).
fn unit(word: &str) -> Option<f64> {
    Some(match word {
        "w" | "week" | "weeks" => 604_800.0,
        "d" | "day" | "days" => 86_400.0,
        "h" | "hr" | "hrs" | "hour" | "hours" => 3_600.0,
        "m" | "min" | "mins" | "minute" | "minutes" => 60.0,
        "s" | "sec" | "secs" | "second" | "seconds" => 1.0,
        _ => return None,
    })
}

/// `standing`'s two words (gen3 WALL, UNCONFIRMED): a reading that walls its seats now, and one that would but no refusal
/// has restated within the TTL.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Standing {
    Wall,
    Unconfirmed,
}

/// A reading the door will not write, with its sentence; nothing was written (gen3 class Refused).
#[derive(Debug)]
pub struct Refused(String);
impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// A verb's pre-write check found its target already holds the ask: nothing written (gen3 unchanged.Unchanged).
#[derive(Debug)]
pub struct Unchanged {
    pub line: String,
}

/// One cleaned ledger row as the folds read it (gen3 `_clean`'s answer). `resets_at`/`read_at` are epochs.
#[derive(Clone, Debug, PartialEq)]
pub struct Reading {
    pub family: String,
    pub family_said: String,
    pub account: String,
    pub window: String,
    pub used_pct: f64,
    pub resets_at: Option<f64>,
    pub read_at: f64,
    pub source: String,
    pub by: Option<String>,
    pub seats: Vec<String>,
    pub note: Option<String>,
}

/// A wall row: a newest reading standing at WALL, with its account's seats (gen3 `walls`' dicts).
#[derive(Clone, Debug)]
pub struct Wall {
    pub family: String,
    pub family_said: String,
    pub account: String,
    pub window: String,
    pub used_pct: f64,
    pub resets_at: f64,
    pub read_at: f64,
    pub source: String,
    pub by: Option<String>,
    pub seats: Vec<String>,
}

/// `fleet capacity stated <args>` -> the answer, or the Unchanged line the seam prints at exit 0 (gen3 serve).
pub fn serve(call: &Verb, args: &[String]) -> CliAnswer {
    let (verb, rest) = match args.split_first() {
        Some((v, _)) if !v.starts_with('-') => (v.as_str(), &args[1..]),
        _ => ("list", args),
    };
    if verb == "help" || rest.iter().any(|a| a == "-h" || a == "--help") {
        return CliAnswer::out(0, vec![format!("usage: fleet {}", capverbs::STATED_USAGE)]);
    }
    // Settings that do not read are UNKNOWN, never the defaults: the wall percent and the ledger's lock bounds are theirs
    // (gen3 reads them as defaults; docs/divergences-pending.md capacity:unread-record-is-unknown).
    let settings = match Settings::load(call.state_root) {
        Ok(s) => s,
        Err(why) => return CliAnswer::refuse(1, format!("fleet capacity stated: UNKNOWN: settings unread ({why}); nothing read or written")),
    };
    let wall_pct = settings.number("usagestated.wall_pct").unwrap_or(100.0);
    let ttl = ttl_s(&settings);
    let by = call.caller.name.clone().unwrap_or_else(|| "?".into());
    match stated_body(call, &settings, verb, rest, wall_pct, ttl, &by) {
        Ok(answer) => answer,
        // gen3 prints both the refusal and the usage line to stderr (`out.print(text, file=True if rc)`), so a caller's
        // terminal and a script's stderr both see them; the process exits 2.
        Err(Body::Refused(e)) => CliAnswer {
            lines: Vec::new(),
            notes: vec![
                format!("fleet capacity stated: refused - {e}; nothing written"),
                format!("usage: fleet {}", capverbs::STATED_USAGE),
            ],
            rc: 2,
        },
        Err(Body::Unchanged(u)) => CliAnswer::out(0, vec![u.line]),
    }
}

/// The body's outcome: a rendered answer, or one of the two typed non-answers `serve` prints (gen3 raises each).
pub(crate) enum Body {
    Refused(Refused),
    Unchanged(Unchanged),
}

impl From<Refused> for Body {
    fn from(r: Refused) -> Body {
        Body::Refused(r)
    }
}

fn refused(msg: impl Into<String>) -> Body { Body::Refused(Refused(msg.into())) }
fn opt_str<'a>(m: &'a Map<String, Value>, k: &str) -> Option<&'a str> { m.get(k).and_then(Value::as_str) }
fn str_array(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect()).unwrap_or_default()
}
fn require_keys(got: &Map<String, Value>, keys: &[&str]) -> Result<(), Body> {
    for need in keys {
        if !got.contains_key(*need) { return Err(refused(format!("{need} is required"))); }
    }
    Ok(())
}
fn parse_read_at(got: &Map<String, Value>, fallback: f64) -> Result<f64, Body> {
    match opt_str(got, "--read-at") {
        Some(s) => epoch_of_str(s).ok_or_else(|| refused(format!("--read-at {} is not a UTC stamp", repr(s)))),
        None => Ok(fallback),
    }
}

#[allow(clippy::too_many_arguments)]
fn stated_body(
    call: &Verb,
    settings: &Settings,
    verb: &str,
    rest: &[String],
    wall_pct: f64,
    ttl: f64,
    by: &str,
) -> Result<CliAnswer, Body> {
    match verb {
        "list" => {
            let got = parse(rest, &[], &["--json"], &[])?;
            let file = path(call.state_root);
            let (rows, why) = load_at(&file);
            let shown = file.display().to_string();
            if got.contains_key("--json") {
                let doc = json_doc(&rows, call.now, wall_pct, ttl, why.as_deref(), &shown);
                let bytes = fleetd_infra::json::encode(&doc).map_err(|e| refused(e.to_string()))?;
                return Ok(CliAnswer::out(0, vec![String::from_utf8_lossy(&bytes).into_owned()]));
            }
            Ok(CliAnswer::out(0, list_lines(&rows, call.now, wall_pct, ttl, why.as_deref(), &shown)))
        }
        "add" => {
            const VALUED: &[&str] = &["--family", "--account", "--read-at", "--note", "--window", "--used", "--resets-at", "--resets-in", "--source"];
            let got = parse(rest, VALUED, &[], &["--seat"])?;
            require_keys(&got, &["--family", "--account", "--window", "--used"])?;
            if got.contains_key("--resets-at") && got.contains_key("--resets-in") {
                return Err(refused("--resets-at and --resets-in say the same thing; give one"));
            }
            let read_at = parse_read_at(&got, call.now)?;
            let (resets, precision) = if let Some(s) = opt_str(&got, "--resets-at") {
                let at = epoch_of_str(s).ok_or_else(|| refused(format!("--resets-at {} is not a UTC stamp", repr(s))))?;
                (Some(at), None)
            } else if let Some(s) = opt_str(&got, "--resets-in") {
                let (secs, prec) = span(s).ok_or_else(|| refused(format!("--resets-in {} is not a span like \"16d 8h\"", repr(s))))?;
                (Some(read_at + secs), Some(prec))
            } else {
                (None, None)
            };
            let used_s = opt_str(&got, "--used").expect("required");
            let used: f64 = used_s.strip_suffix('%').unwrap_or(used_s).trim().parse()
                .map_err(|_| refused(format!("--used {} is not a percent", repr(used_s))))?;
            let readings = vec![RawReading {
                window: opt_str(&got, "--window").expect("required").to_string(),
                used_pct: used, resets_at: resets, precision_s: precision,
            }];
            let source = opt_str(&got, "--source").unwrap_or("owner").to_string();
            finish(call, settings, &got, &readings, &source, by, read_at, wall_pct, ttl)
        }
        "paste" => {
            let got = parse(rest, &["--family", "--account", "--read-at", "--note", "--text"], &[], &["--seat"])?;
            require_keys(&got, &["--family", "--account"])?;
            let read_at = parse_read_at(&got, call.now)?;
            let text = opt_str(&got, "--text").or(call.stdin).unwrap_or_default();
            if text.trim().is_empty() {
                return Err(refused("no console text: pipe the console's usage block on stdin, or give --text"));
            }
            let readings = parse_paste(text, read_at)?;
            finish(call, settings, &got, &readings, "owner-paste", by, read_at, wall_pct, ttl)
        }
        v => Err(refused(format!("unknown subverb {}", repr(v)))),
    }
}

#[allow(clippy::too_many_arguments)]
fn finish(
    call: &Verb,
    settings: &Settings,
    got: &Map<String, Value>,
    readings: &[RawReading],
    source: &str,
    by: &str,
    read_at: f64,
    wall_pct: f64,
    ttl: f64,
) -> Result<CliAnswer, Body> {
    let (family, account, note) = (opt_str(got, "--family").unwrap_or_default(), opt_str(got, "--account").unwrap_or_default(), opt_str(got, "--note"));
    let seats = str_array(got.get("--seat"));
    let written = append(call.state_root, settings, readings, family, account, &seats, source, by, read_at, note)?;
    let file = path(call.state_root);
    let (rows, _why) = load_at(&file);
    let mut lines = vec![format!(
        "fleet capacity stated: wrote {} reading{} to {}",
        written.len(), if written.len() == 1 { "" } else { "s" }, file.display()
    )];
    for row in &written {
        lines.push(format!(
            "  {} {} {} {}% used, resets {} (read {}, {})",
            row["family"].as_str().unwrap_or_default(),
            row["account"].as_str().unwrap_or_default(),
            row["window"].as_str().unwrap_or_default(),
            g(row["used_pct"].as_f64().unwrap_or_default()),
            row["resets_at"].as_str().unwrap_or("not stated"),
            row["read_at"].as_str().unwrap_or_default(),
            row["source"].as_str().unwrap_or_default(),
        ));
    }
    let (fam, acct) = (family_word(family), account.trim());
    for w in walls(&rows, call.now, wall_pct, ttl).into_iter().filter(|w| w.account == acct && w.family == fam) {
        lines.push(format!(
            "  WALL: {}; seats held: {}",
            wall_text(&w, call.now),
            if w.seats.is_empty() { "none named (--seat names them)".to_string() } else { w.seats.join(", ") }
        ));
    }
    Ok(CliAnswer::out(0, lines))
}

// -- the reading the door passes to `append` (gen3 parse_paste's dicts and add's one) --------------------------------------
pub(crate) struct RawReading {
    pub(crate) window: String,
    pub(crate) used_pct: f64,
    pub(crate) resets_at: Option<f64>,
    pub(crate) precision_s: Option<f64>,
}

// -- words -----------------------------------------------------------------------------------------------------------------
/// A family word, its alias folded in lower case (gen3 `family_word`).
pub(crate) fn family_word(family: &str) -> String {
    let word = family.trim().to_lowercase();
    FAMILY_ALIASES.iter().find(|(k, _)| *k == word).map_or(word, |(_, v)| (*v).to_string())
}

/// The live meter family a stated family is read under: the ledger's own alias (`family_word`), then
/// `usagestated.meter_families` (a stated word a person typed for a meter's quota, `gemini` for the agy accounts), then
/// `capacity.provider_families` (crate::modes::family_word), so a stated row and the producer pool it duplicates compare
/// in one vocabulary.
pub(crate) fn meter_family(family: &str, s: &Settings) -> String {
    crate::modes::family_word(&meter_word(family, s), s)
}

/// The ledger's alias, then `usagestated.meter_families` alone: the word a stated family is covered under.
fn meter_word(family: &str, s: &Settings) -> String {
    let word = family_word(family);
    s.words("usagestated.meter_families").iter()
        .filter_map(|w| w.split_once('=').map(|(a, b)| (a.trim().to_lowercase(), b.trim().to_owned())))
        .rfind(|(a, b)| *a == word && !b.is_empty())
        .map_or(word, |(_, b)| b)
}

/// Whether a producer family in `programmatic` covers stated `family` (gen3 `covered`): the family itself, its
/// `usagestated.meter_families` word, or a bucket pool `<family>-<pool>` of one. Only that table maps a word here, never
/// capacity.provider_families: a `gemini-agy` row is acct2's own stated reading, which the published acct1 pool does not
/// cover (the agy meter's account pools replace it once that meter reads, crate::agymeter).
pub(crate) fn covered_by(family: &str, programmatic: &[String], s: &Settings) -> bool {
    let word = meter_word(family, s);
    programmatic.iter().any(|p| *p == word || word.starts_with(&format!("{p}-")))
}

/// A window spelling -> its WINDOWS key, or None (gen3 `window_word`).
fn window_word(word: &str) -> Option<&'static str> {
    let key = word.trim().to_lowercase().replace(' ', "");
    WINDOW_WORDS.iter().find(|(k, _)| *k == key).map(|(_, v)| *v)
}

/// A word char, as regex `\w` counts it for `\b`: ASCII alphanumeric or `_`.
fn is_word(c: u8) -> bool { c.is_ascii_alphanumeric() || c == b'_' }

/// Whether `text` reads as one of the name shapes `_NAME_RE` admits: `[A-Za-z0-9][A-Za-z0-9._@+-]{0,127}` (gen3), plus
/// `extra` chars for an account.
fn name_ok(text: &str, extra: &[char]) -> bool {
    let mut chars = text.chars();
    if !chars.next().is_some_and(|c| c.is_ascii_alphanumeric()) { return false; }
    let mut n = 1usize;
    for c in chars {
        if !(c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '@' | '+' | '-') || extra.contains(&c)) {
            return false;
        }
        n += 1;
    }
    n <= 128
}

fn scan_decimal_end(b: &[u8], mut i: usize) -> usize {
    while i < b.len() && b[i].is_ascii_digit() { i += 1; }
    if i < b.len() && b[i] == b'.' && i + 1 < b.len() && b[i + 1].is_ascii_digit() {
        i += 1;
        while i < b.len() && b[i].is_ascii_digit() { i += 1; }
    }
    i
}

// -- spans (gen3 `_span`) ---------------------------------------------------------------------------------------------------
/// (seconds, precision seconds) of a span: a console countdown is rounded to its smallest unit ("2d 5h" is good to an
/// hour), so two pastes of one reset an hour apart can differ by that much and still name the same instant. None when no
/// span reads, or when a number the spans did not consume is left over (gen3 `_span`).
fn span(text: &str) -> Option<(f64, f64)> {
    let t = text.trim();
    let b = t.as_bytes();
    let (mut i, mut total, mut min_unit) = (0, 0.0, None::<f64>);
    while i < b.len() {
        if !b[i].is_ascii_digit() { i += 1; continue; }
        let start = i;
        i = scan_decimal_end(b, i);
        let num: f64 = t[start..i].parse().ok()?;
        let mut j = i;
        while j < b.len() && b[j].is_ascii_whitespace() { j += 1; }
        let unit_start = j;
        while j < b.len() && b[j].is_ascii_alphabetic() { j += 1; }
        // A number with no unit after it is a leftover the spans did not consume (gen3's `rest` carries a digit), so the
        // whole span refuses.
        let secs = unit(&t[unit_start..j].to_lowercase())?;
        total += num * secs;
        min_unit = Some(min_unit.map_or(secs, |m| m.min(secs)));
        i = j;
    }
    min_unit.map(|m| (total, m))
}

// -- epochs and stamps (gen3 `_epoch`, `stamp`, pk.parse_ts_epoch) ----------------------------------------------------------
/// One timestamp text -> UTC epoch seconds, or None (gen3 `pk.parse_ts_epoch`).
pub(crate) use fleetd_infra::time::parse_ts_epoch;

/// A `_epoch` reading of a text: only the timestamp shapes count (gen3 `_epoch`'s str branch; a bare number is not a
/// stamp).
fn epoch_of_str(text: &str) -> Option<f64> { (!text.trim().is_empty()).then(|| parse_ts_epoch(text)).flatten() }

/// A JSON value as an epoch: a finite number, or a timestamp text (gen3 `_epoch`).
fn epoch_of_value(v: &Value) -> Option<f64> {
    if let Some(n) = v.as_f64() { return n.is_finite().then_some(n); }
    v.as_str().and_then(epoch_of_str)
}

/// One epoch -> the UTC stamp spelling gen3 writes: `%Y-%m-%dT%H:%M:%SZ`, floored to the second (gen3 `stamp`/`pk.epoch_ts`).
pub(crate) fn stamp(epoch: f64) -> String {
    let secs = epoch.floor();
    if !secs.is_finite() { return String::new(); }
    UtcTimestamp::from_unix_parts(secs as i64, 0).map(|t| t.format_utc_seconds()).unwrap_or_default()
}

// -- the console paste (gen3 parse_paste) -----------------------------------------------------------------------------------
/// The console's usage block -> the readings it names, in the order it reads, each "resets in" made absolute from
/// `read_at`. A window line ("5-hour window", "Weekly", "Monthly") opens a reading; its "N% used" and "Resets in 4h 27m"
/// may sit on the same line or the lines after. A window with no percent is refused; one with no reset line has no reset.
fn parse_paste(text: &str, read_at: f64) -> Result<Vec<RawReading>, Refused> {
    let (mut out, mut cur) = (Vec::<RawReading>::new(), None::<RawReading>);
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let reset_pos = find_resets(line);
        let head = reset_pos.map_or(line, |p| &line[..p]);
        if let Some(window) = header_word(&blank_pct(head)) {
            if let Some(c) = cur.take() { out.push(c); }
            cur = Some(RawReading { window: window.to_string(), used_pct: f64::NAN, resets_at: None, precision_s: None });
        }
        if let Some(pct) = first_pct(head) {
            let Some(c) = cur.as_mut() else {
                return Err(Refused(format!("a percent ({}) reads before any window line", repr(&first80(line)))));
            };
            c.used_pct = pct;
        }
        if let Some(pos) = reset_pos {
            let after = resets_group(&line[pos..]);
            let Some(c) = cur.as_mut() else {
                return Err(Refused(format!("a reset ({}) reads before any window line", repr(&first80(line)))));
            };
            if let Some((secs, prec)) = span(&after) {
                (c.resets_at, c.precision_s) = (Some(read_at + secs), Some(prec));
            } else if let Some(at) = epoch_of_str(after.trim()) {
                (c.resets_at, c.precision_s) = (Some(at), None);
            } else {
                return Err(Refused(format!(
                    "the reset {} does not read as a span (\"16d 8h\") or a UTC stamp", repr(&first80(line))
                )));
            }
        }
    }
    if let Some(c) = cur.take() { out.push(c); }
    if out.is_empty() {
        return Err(Refused("no window line (5-hour, daily, weekly, monthly) reads in the paste".into()));
    }
    let missing: Vec<&str> = out.iter().filter(|r| r.used_pct.is_nan()).map(|r| r.window.as_str()).collect();
    if !missing.is_empty() { return Err(Refused(format!("no 'N%% used' reads for {}", missing.join(", ")))); }
    let mut seen = BTreeSet::new();
    let mut dup = BTreeSet::new();
    for r in &out {
        if !seen.insert(r.window.as_str()) { dup.insert(r.window.as_str()); }
    }
    if !dup.is_empty() {
        return Err(Refused(format!("the paste names {} more than once", dup.into_iter().collect::<Vec<_>>().join(", "))));
    }
    Ok(out)
}

fn first80(line: &str) -> String { line.chars().take(80).collect() }

/// A window header word in `text`, or None (gen3 _HEADERS, tried in order: 5h, daily, weekly, monthly; the first pattern
/// that matches anywhere wins).
fn header_word(text: &str) -> Option<&'static str> {
    let t = text.to_lowercase();
    if num_hdr(&t, "5", 'h', &["ours", "our", "r"]) || contains_word(&t, "rolling") || contains_word(&t, "session") { return Some("5h"); }
    if contains_word(&t, "daily") || num_hdr(&t, "24", 'h', &["ours", "our"]) { return Some("daily"); }
    if contains_word(&t, "week") || contains_word(&t, "weekly") || num_hdr(&t, "7", 'd', &["ays", "ay"]) { return Some("weekly"); }
    if contains_word(&t, "month") || contains_word(&t, "monthly") || num_hdr(&t, "30", 'd', &["ays", "ay"]) { return Some("monthly"); }
    None
}

/// Whether `word` appears in `text` bounded by non-word chars (`\bword\b`).
fn contains_word(text: &str, word: &str) -> bool {
    let (b, mut idx) = (text.as_bytes(), 0);
    while let Some(rel) = text[idx..].find(word) {
        let at = idx + rel;
        let end = at + word.len();
        if (at == 0 || !is_word(b[at - 1])) && (end >= b.len() || !is_word(b[end])) { return true; }
        idx = at + 1;
        if idx > text.len() { break; }
    }
    false
}

/// `\b<num>\s*-?\s*<unit_char>(?:<tail>)?\b`, one of the four numeric header shapes (5h, 24h, 7d, 30d). The one word
/// boundary is before the number; none sits between the number and its unit (`24h` is one word).
fn num_hdr(text: &str, num: &str, unit_c: char, tails: &[&str]) -> bool {
    let (b, mut idx) = (text.as_bytes(), 0);
    while let Some(rel) = text[idx..].find(num) {
        let at = idx + rel;
        if at == 0 || !is_word(b[at - 1]) {
            let mut j = at + num.len();
            while j < b.len() && b[j].is_ascii_whitespace() { j += 1; }
            if j < b.len() && b[j] == b'-' {
                j += 1;
                while j < b.len() && b[j].is_ascii_whitespace() { j += 1; }
            }
            if j < b.len() && b[j] as char == unit_c {
                let mut end = j + 1;
                for tail in tails {
                    if text[end..].starts_with(tail) {
                        let te = end + tail.len();
                        if te >= b.len() || !is_word(b[te]) { end = te; }
                        break;
                    }
                }
                if end >= b.len() || !is_word(b[end]) { return true; }
            }
        }
        idx = at + num.len().max(1);
        if idx > text.len() { break; }
    }
    false
}

/// `_PCT_RE.sub(" ", head)`: blank each `(\d+(?:\.\d+)?)\s*%` with a space.
fn blank_pct(text: &str) -> String {
    let (mut out, bytes, mut i) = (String::with_capacity(text.len()), text.as_bytes(), 0);
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let start = i;
            i = scan_decimal_end(bytes, i);
            let mut j = i;
            while j < bytes.len() && bytes[j] == b' ' { j += 1; }
            if j < bytes.len() && bytes[j] == b'%' {
                out.push(' ');
                i = j + 1;
            } else {
                out.push_str(&text[start..i]);
            }
            continue;
        }
        let ch = text[i..].chars().next().expect("in bounds");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// The first `(\d+(?:\.\d+)?)\s*%` group as a float (gen3 `_PCT_RE.search`).
fn first_pct(text: &str) -> Option<f64> {
    let (bytes, mut i) = (text.as_bytes(), 0);
    while i < bytes.len() {
        if !bytes[i].is_ascii_digit() { i += 1; continue; }
        let start = i;
        let num_end = scan_decimal_end(bytes, i);
        let mut j = num_end;
        while j < bytes.len() && bytes[j] == b' ' { j += 1; }
        if j < bytes.len() && bytes[j] == b'%' { return text[start..num_end].parse().ok(); }
        i = start + 1;
    }
    None
}

/// The byte offset where `\bresets?\b\s*(?:in\b)?\s*(.*)` begins its match, or None (gen3 `_RESETS_RE.search`).
fn find_resets(line: &str) -> Option<usize> {
    let lower = line.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    for i in 0..bytes.len() {
        if (i == 0 || !is_word(bytes[i - 1])) && bytes[i..].starts_with(b"reset") {
            let j = i + 5 + usize::from(bytes.get(i + 5) == Some(&b's'));
            if j >= bytes.len() || !is_word(bytes[j]) { return Some(i); }
        }
    }
    None
}

/// `_RESETS_RE`'s group 1 from the matched slice: what follows `reset(s)?`, an optional `in`, and spaces.
fn resets_group(matched: &str) -> String {
    let lower = matched.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut j = 5 + usize::from(bytes.get(5) == Some(&b's'));
    while j < bytes.len() && bytes[j].is_ascii_whitespace() { j += 1; }
    if bytes[j..].starts_with(b"in") && bytes.get(j + 2).is_none_or(|&b| !is_word(b)) { j += 2; }
    while j < bytes.len() && bytes[j].is_ascii_whitespace() { j += 1; }
    matched[j..].to_string()
}

// -- rows (gen3 make_row, _clean, load, newest, account_seats) --------------------------------------------------------------
/// One validated ledger row (the seeded rows' shape). Raises Refused (gen3 `make_row`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn make_row(
    family: &str,
    account: &str,
    window: &str,
    used_pct: f64,
    resets_at: Option<f64>,
    read_at: f64,
    source: &str,
    by: &str,
    seats: &[String],
    note: Option<&str>,
) -> Result<Value, Refused> {
    let (fam, acct) = (family.trim(), account.trim());
    if !name_ok(fam, &[]) { return Err(Refused(format!("--family {} is not a family word", repr(family)))); }
    if !name_ok(acct, &['#']) { return Err(Refused(format!("--account {} is not an account word", repr(account)))); }
    let win = window_word(window).ok_or_else(|| Refused(format!("--window {} is not one of {}", repr(window), WINDOWS.join(", "))))?;
    if !used_pct.is_finite() || !(0.0..=100.0).contains(&used_pct) {
        return Err(Refused(format!("--used {used_pct:?} is not a percent from 0 to 100")));
    }
    if !SOURCES.contains(&source) { return Err(Refused(format!("--source {} is not one of {}", repr(source), SOURCES.join(", ")))); }
    if let Some(bad) = seats.iter().find(|s| !fleetd_seats::record::valid_name(s)) {
        return Err(Refused(format!("--seat {} is not a seat name", repr(bad))));
    }
    let used = if used_pct.fract() == 0.0 { json!(used_pct as i64) } else { json!(used_pct) };
    let seats: Vec<Value> = seats.iter().collect::<BTreeSet<_>>().into_iter().map(|s| Value::from(s.as_str())).collect();
    let by = if by.is_empty() { "?" } else { by };
    let note = note.filter(|n| !n.is_empty());
    Ok(json!({
        "v": VERSION, "family": fam, "account": acct, "seats": seats, "window": win,
        "used_pct": used, "resets_at": resets_at.map(stamp), "read_at": stamp(read_at),
        "source": source, "by": by, "note": note,
    }))
}

fn num(v: Option<&Value>) -> Option<f64> { v.and_then(Value::as_f64).filter(|n| n.is_finite()) }

/// One ledger row as the folds read it, or None for a row this cannot read (it stays on disk) (gen3 `_clean`).
fn clean(row: &Value) -> Option<Reading> {
    let obj = row.as_object()?;
    let win = window_word(opt_str(obj, "window").unwrap_or_default())?;
    let used = num(obj.get("used_pct"))?;
    let at = obj.get("read_at").and_then(epoch_of_value)?;
    let raw_fam = opt_str(obj, "family").unwrap_or_default();
    let fam = family_word(raw_fam);
    let acct = opt_str(obj, "account").unwrap_or_default().trim().to_string();
    if fam.is_empty() || acct.is_empty() { return None; }
    Some(Reading {
        family: fam, family_said: raw_fam.to_string(), account: acct, window: win.to_string(),
        used_pct: used, resets_at: obj.get("resets_at").and_then(epoch_of_value), read_at: at,
        source: opt_str(obj, "source").unwrap_or("owner").to_string(),
        by: opt_str(obj, "by").map(str::to_owned),
        seats: str_array(obj.get("seats")),
        note: opt_str(obj, "note").map(str::to_owned),
    })
}

/// `[pool]` in `vendorread._pool` shape (gen3 `usagestated.pools`, 1528412be719 + db125d10f643): each account's
/// binding window is the walled one that lifts last, else its most-used; the pool's percent is the BEST account's
/// binding window (never the median) and names `best_account`.
/// The `by` of the pane-banner wall watcher (gen3 fleetd/seats/wallhold.py): its rows read a WALL off a seat's own pane,
/// never a level, so once one no longer walls (lifted, or its reset passed) the account's level is UNKNOWN (gen3
/// usagestated.PANE_WALL_BY, d568b522b8d2).
pub const PANE_WALL_BY: &str = "wallhold";

/// (level, reset_at, note): a reading as of `now` (gen3 `_effective`). One whose reset passed reads as reset (0%, assumed
/// refilled), except a pane-banner wall: it measured a wall, never a level, so once its seat has run since (a lift, its
/// level under 100) or the reading predates the reset, its level is None (UNKNOWN), never EMPTY. 12-05: a day-old OpenCode
/// banner, stated again at 08:00Z, read EMPTY 0% all day while its seat posted work.
fn effective(r: &Reading, now: f64) -> (Option<f64>, Option<f64>, Option<String>) {
    let passed = r.resets_at.filter(|t| *t <= now);
    if r.by.as_deref() == Some(PANE_WALL_BY) {
        if let Some(t) = passed {
            return (None, None, Some(format!("the reading predates the reset ({} ago): its level since is UNKNOWN", age_dh(now - t))));
        }
        if r.used_pct < 100.0 {
            return (None, None, Some(format!("the seat has run since the wall ({}): its level is UNKNOWN",
                                             r.note.as_deref().unwrap_or("lifted"))));
        }
    }
    match passed {
        Some(_) => (Some(0.0), None, Some("reset passed".to_owned())),
        None => (Some(r.used_pct), r.resets_at, None),
    }
}

/// `covered` says whether a live producer already reads a stated family (gen3 `covered`): the caller holds the producer
/// families and the settings that map a stated word onto them (`meter_family`), so a stated reading never stands beside
/// the meter that covers it as a second family with a days-old level.
pub fn pools(rows: &[Reading], now: f64, covered: &dyn Fn(&str) -> bool) -> Vec<Value> {
    let mut by_family: BTreeMap<String, BTreeMap<String, Vec<&Reading>>> = BTreeMap::new();
    for ((fam, acct, _), r) in pool_rows(rows) {
        if covered(&fam) { continue; }
        by_family.entry(fam).or_default().entry(acct).or_default().push(r);
    }
    let seat_map = account_seats(rows);
    let mut out = Vec::new();
    for (fam, accounts) in by_family {
        let (mut detail, mut windows, mut newest_at) = (serde_json::Map::new(), Vec::new(), None::<f64>);
        let (mut sources, mut drawn_by, mut best) = (BTreeSet::new(), BTreeSet::new(), None::<(String, f64, f64, i64, Option<f64>)>);
        for (acct, readings) in &accounts {
            if let Some(ss) = seat_map.get(&(fam.clone(), acct.clone())) { drawn_by.extend(ss.iter().cloned()); }
            let (mut eff, mut walled, mut max_u) = (Vec::new(), None::<(f64, i64, f64)>, None::<(f64, i64, Option<f64>)>);
            let (mut unread, mut first_min) = (Vec::<String>::new(), None::<i64>);
            for r in readings {
                sources.insert(r.source.clone());
                let mins = match r.window.as_str() { "5h" => 300, "daily" => 1440, "weekly" => 10080, "monthly" => 43200, _ => 0 };
                first_min.get_or_insert(mins);
                let (level, reset, note) = effective(r, now);
                let mut row = json!({"label": r.window, "used_percent": level, "window_min": mins, "reset_at": reset,
                    "stated": {"source": r.source, "by": r.by, "read_at": stamp(r.read_at), "used_pct": r.used_pct, "resets_at": r.resets_at.map(stamp)}});
                if let Some(note) = &note { row["note"] = json!(note); }
                eff.push(row.clone());
                row["account"] = json!(acct);
                windows.push(row);
                newest_at = Some(newest_at.map_or(r.read_at, |t| t.max(r.read_at)));
                let Some(used) = level else {
                    unread.extend(note);
                    continue;
                };
                if let Some(res) = reset.filter(|_| used >= 100.0) {
                    if walled.is_none_or(|(_, _, p)| res > p) { walled = Some((used, mins, res)); }
                }
                if max_u.is_none_or(|(pu, _, _)| used > pu) { max_u = Some((used, mins, reset)); }
            }
            if walled.is_none() && max_u.is_none() {
                // Every window of the account is a pane wall that no longer walls: no level reads (UNKNOWN, never EMPTY).
                detail.insert(acct.clone(), json!({"used_pct": null, "left_pct": null, "window_min": first_min.unwrap_or(0),
                    "reset_at": null, "windows": eff, "why": unread.join("; "), "stated": true}));
                continue;
            }
            let (used_pct, win_min, reset_at) = walled.map_or_else(|| max_u.unwrap_or((0.0, 0, None)), |(u, m, r)| (u, m, Some(r)));
            let left_pct = ((100.0 - used_pct) * 10.0).round() / 10.0;
            detail.insert(acct.clone(), json!({"used_pct": used_pct, "left_pct": left_pct, "window_min": win_min,
                "reset_at": reset_at, "windows": eff, "why": Value::Null, "stated": true}));
            if best.as_ref().is_none_or(|(pa, pu, _, _, _)| used_pct < *pu || (used_pct == *pu && acct < pa)) {
                best = Some((acct.clone(), used_pct, left_pct, win_min, reset_at));
            }
        }
        if detail.is_empty() { continue; }
        let unread: Vec<String> = detail.iter().filter(|(_, d)| d["used_pct"].is_null())
            .map(|(a, d)| format!("{a}: {}", d["why"].as_str().unwrap_or_default())).collect();
        let first_min = detail.values().next().and_then(|d| d["window_min"].as_i64()).unwrap_or(0);
        let (state, best_account, used_pct, left_pct, window_min, reset_at, why) = match best {
            Some((a, u, l, m, r)) => ("READ", json!(a), json!(u), json!(l), m, json!(r), Value::Null),
            None => ("UNKNOWN", Value::Null, Value::Null, Value::Null, first_min, Value::Null, json!(unread.join("; "))),
        };
        let word = if fam == "opencode-go" { "opencodeGo" } else { fam.as_str() };
        let name = format!("{word} pool");
        let read_at = newest_at.unwrap_or(now);
        let mut doc = json!({"name": name, "family": word, "scope": "shared", "pool_id": name, "accounts": detail.len(),
            "ts": now, "state": state, "used_pct": used_pct, "left_pct": left_pct, "capacity_pct": 100.0,
            "window_min": window_min, "reset_at": reset_at, "source": format!("stated ({})", sources.into_iter().collect::<Vec<_>>().join(", ")),
            "age_s": (now - read_at).max(0.0), "read_at": read_at, "windows": windows,
            "members": detail.keys().cloned().collect::<Vec<_>>(), "accounts_detail": Value::Object(detail),
            "best_account": best_account, "why": why, "stated": true});
        if !drawn_by.is_empty() { doc["drawn_by"] = json!(drawn_by.into_iter().collect::<Vec<_>>()); }
        out.push(doc);
    }
    out
}

/// The ledger path: `<state root>/.state/usage-stated.jsonl` (gen3 `path`).
pub fn path(root: &Path) -> PathBuf {
    root.join(".state").join(NAME)
}

/// (rows, why): every readable row of the ledger, oldest first as written. An absent ledger is ([], None); one that will
/// not read is ([], why) (gen3 `load`).
pub fn load_at(file: &Path) -> (Vec<Reading>, Option<String>) {
    const MAX_LEDGER_BYTES: u64 = 16 << 20;
    let bytes = match fleetd_infra::fs::read_no_follow(file, MAX_LEDGER_BYTES, false) {
        Ok((b, _)) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (Vec::new(), None),
        Err(e) => return (Vec::new(), Some(format!("{} did not read ({e})", file.display()))),
    };
    let (mut rows, mut bad) = (Vec::new(), 0usize);
    for line in String::from_utf8_lossy(&bytes).lines().map(str::trim).filter(|l| !l.is_empty()) {
        match fleetd_infra::json::decode::<Value>(line.as_bytes()).ok().as_ref().and_then(clean) {
            Some(r) => rows.push(r),
            None => bad += 1,
        }
    }
    let why = (bad > 0).then(|| format!("{bad} row{} of {} did not read and are left out", if bad == 1 { "" } else { "s" }, file.display()));
    (rows, why)
}

/// `{(family, account, window): row}`: the reading with the latest `read_at` per key; a later row of equal `read_at` wins
/// (it was written after) (gen3 `newest`).
pub(crate) fn newest(rows: &[Reading]) -> BTreeMap<(String, String, String), &Reading> {
    let mut out: BTreeMap<(String, String, String), &Reading> = BTreeMap::new();
    for r in rows {
        let k = (r.family.clone(), r.account.clone(), r.window.clone());
        if !out.get(&k).is_some_and(|prev| r.read_at < prev.read_at) { out.insert(k, r); }
    }
    out
}

/// The latest readings a usage-stated pool fold may read (gen3 `usagestated.pools`, 3b25fe6ce73e): `newest` first,
/// then a proxy-dead wall is skipped — seat-health evidence, never an account-meter reading, so a row written by
/// proxywall never enters the pool fold and cannot resurrect an older row under its key. `pools` reads through this,
/// so a proxywall row can never become a phantom `<seat> pool`; `merge_rooms`/`covered`/`_pool_word` (gen3 :404-498)
/// remain owed to the burnread port (see this module's header).
pub fn pool_rows(rows: &[Reading]) -> BTreeMap<(String, String, String), &Reading> {
    newest(rows).into_iter().filter(|(_, r)| r.by.as_deref() != Some(crate::proxywall::BY)).collect()
}

/// `{(family, account): sorted seats}`: every seat any row of the account names (gen3 `account_seats`).
pub(crate) fn account_seats(rows: &[Reading]) -> BTreeMap<(String, String), Vec<String>> {
    let mut out: BTreeMap<(String, String), BTreeSet<String>> = BTreeMap::new();
    for r in rows {
        out.entry((r.family.clone(), r.account.clone())).or_default().extend(r.seats.iter().cloned());
    }
    out.into_iter().map(|(k, v)| (k, v.into_iter().collect())).collect()
}

// -- walls, standing, ages (gen3 ttl_s, standing, walls, seat_wall, _age, wall_text, lift_hint) -----------------------------
/// `usagestated.wall_ttl_h` in seconds (gen3 `ttl_s`).
pub(crate) fn ttl_s(settings: &Settings) -> f64 { settings.number("usagestated.wall_ttl_h").unwrap_or(12.0) * 3600.0 }

/// WALL when the reading walls its seats now, UNCONFIRMED when it would but is older than `ttl` seconds, else None
/// (gen3 `standing`).
pub(crate) fn standing(r: &Reading, now: f64, wall_pct: f64, ttl: f64) -> Option<Standing> {
    if r.used_pct < wall_pct || r.resets_at.is_none_or(|t| t <= now) { return None; }
    Some(if now - r.read_at <= ttl { Standing::Wall } else { Standing::Unconfirmed })
}

/// The newest readings standing at WALL, each with its account's seats (gen3 `walls`).
fn walls(rows: &[Reading], now: f64, wall_pct: f64, ttl: f64) -> Vec<Wall> {
    let seats = account_seats(rows);
    newest(rows).into_iter().filter(|(_, r)| standing(r, now, wall_pct, ttl) == Some(Standing::Wall)).map(|((fam, acct, _), r)| {
        let wall_seats = seats.get(&(fam.clone(), acct.clone())).cloned().unwrap_or_default();
        Wall {
            family: fam, family_said: r.family_said.clone(), account: acct, window: r.window.clone(),
            used_pct: r.used_pct, resets_at: r.resets_at.expect("a wall has a reset"),
            read_at: r.read_at, source: r.source.clone(), by: r.by.clone(), seats: wall_seats,
        }
    }).collect()
}

/// The stated wall that holds `seat` now (the one that lifts last when several do), or None. `clear_at` is the newest
/// time the seat's line was seen answering: a wall stated before it is superseded (gen3 `seat_wall`).
pub fn seat_wall(rows: &[Reading], seat: &str, now: f64, wall_pct: f64, ttl: f64, clear_at: Option<f64>) -> Option<Wall> {
    walls(rows, now, wall_pct, ttl)
        .into_iter()
        .filter(|w| w.seats.iter().any(|s| s == seat) && clear_at.is_none_or(|c| w.read_at >= c))
        .max_by(|a, b| {
            a.resets_at.partial_cmp(&b.resets_at).unwrap_or(std::cmp::Ordering::Equal)
                .then(a.read_at.partial_cmp(&b.read_at).unwrap_or(std::cmp::Ordering::Equal))
        })
}

/// `stated: opencode-go alice monthly 100% used until <stamp> (in 16d08h; owner-paste by X, read 3m ago)` (gen3 `wall_text`).
pub fn wall_text(w: &Wall, now: f64) -> String {
    format!(
        "stated: {} {} {} {}% used until {} (in {}; {} by {}, read {} ago)",
        w.family_said, w.account, w.window, g(w.used_pct), stamp(w.resets_at),
        age_dh(w.resets_at - now), w.source, w.by.as_deref().filter(|b| !b.is_empty()).unwrap_or("?"), age_dh(now - w.read_at),
    )
}

/// `a newer reading lifts it: fleet capacity stated add --family ... ...` (gen3 `lift_hint`).
pub fn lift_hint(w: &Wall) -> String {
    format!("a newer reading lifts it: fleet capacity stated add --family {} --account {} --window {} --used N", w.family_said, w.account, w.window)
}

// -- the door's write (gen3 append, _same) ----------------------------------------------------------------------------------
fn same(a: Option<f64>, b: Option<f64>, tol: f64) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => (x - y).abs() <= tol,
        _ => false,
    }
}

/// Write each reading as a row unless the account's newest row of that window already says it. Returns the rows written;
/// an empty list is the caller's Unchanged (gen3 `append` raises it). A reading that will not validate writes nothing.
#[allow(clippy::too_many_arguments)]
pub(crate) fn append(
    root: &Path,
    settings: &Settings,
    readings: &[RawReading],
    family: &str,
    account: &str,
    seats: &[String],
    source: &str,
    by: &str,
    read_at: f64,
    note: Option<&str>,
) -> Result<Vec<Value>, Body> {
    let file = path(root);
    let tol = settings.number("evenpace.reset_tolerance_s").unwrap_or(300.0);
    let built: Vec<Value> = readings
        .iter()
        .map(|r| make_row(family, account, &r.window, r.used_pct, r.resets_at, read_at, source, by, seats, note))
        .collect::<Result<_, _>>()?;
    let (rows, why) = load_at(&file);
    if let Some(why) = why.filter(|_| rows.is_empty()) { return Err(refused(why)); }
    let have = newest(&rows);
    let known: BTreeSet<String> = account_seats(&rows)
        .get(&(family_word(family), account.trim().to_string()))
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .collect();
    // A same reading half the TTL newer than the row it repeats is written: it is the confirming refusal that keeps a wall
    // standing (`standing`), never a duplicate.
    let fresh_s = ttl_s(settings) / 2.0;
    let mut todo: Vec<Value> = Vec::new();
    for (reading, row) in readings.iter().zip(&built) {
        let key = (
            family_word(row["family"].as_str().unwrap_or_default()),
            row["account"].as_str().unwrap_or_default().to_string(),
            row["window"].as_str().unwrap_or_default().to_string(),
        );
        // A relative reset is good only to its countdown's smallest unit ("2d 5h": an hour), so within that it is the same.
        let slack = tol.max(reading.precision_s.unwrap_or(0.0));
        if let Some(old) = have.get(&key) {
            let row_seats: BTreeSet<String> = str_array(row.get("seats")).into_iter().collect();
            let row_read_at = row["read_at"].as_str().and_then(epoch_of_str).unwrap_or(read_at);
            if same(Some(old.used_pct), num(row.get("used_pct")), 0.0)
                && same(old.resets_at, row["resets_at"].as_str().and_then(epoch_of_str), slack)
                && row_seats.is_subset(&known)
                && row_read_at - old.read_at < fresh_s
            {
                continue;
            }
        }
        todo.push(row.clone());
    }
    if todo.is_empty() {
        let stated = built.iter()
            .map(|r| format!("{} {}%", r["window"].as_str().unwrap_or_default(), g(r["used_pct"].as_f64().unwrap_or_default())))
            .collect::<Vec<_>>()
            .join(", ");
        return Err(Body::Unchanged(Unchanged {
            line: format!("fleet capacity stated {family} {account}: already stated as {stated}: nothing was written and nobody was told"),
        }));
    }
    write_rows(settings, &file, &todo).map_err(Body::Refused)?;
    Ok(todo)
}

/// Append each row durably under the ledger's writer flock (gen3 ledgerfile.append: `.state/` made 0o700, `<ledger>.lock`
/// taken, one write + fsync per batch, O_NOFOLLOW, each row under gen3's 64 KiB cap, and the opened file required to be a
/// private regular file). The `.chain` causal sidecar is gen3's own `ledgerfile.append` to advance: it observes an unsealed
/// newline-terminated suffix as cold-recoverable and re-seals it on its next write, so a row this writes is one gen3 recovers
/// and verifies, never a format it cannot read.
///
/// A failure names the first row it could not take, exactly as gen3 `usagestated.append` does (RUN): `the ledger <p> did
/// not take the row (<family> <account> <window>); rows before it stand`. gen3 collapses every writer failure (lock, torn
/// tail, short write, oversized row) to that one template and never prints the OS reason, so this port does the same.
/// One programmatic reading appended for a caller in this crate (key429's stated walls, gen3 `usagestated.append` called
/// from `key429.state_walls`): Ok(true) written, Ok(false) already stated (gen3 Unchanged), Err why it did not write.
#[allow(clippy::too_many_arguments)]
pub(crate) fn state(root: &Path, settings: &Settings, window: &str, used_pct: f64, resets_at: Option<f64>, family: &str, account: &str,
                    seats: &[String], source: &str, by: &str, read_at: f64, note: Option<&str>) -> Result<bool, String> {
    let reading = RawReading { window: window.to_owned(), used_pct, resets_at, precision_s: None };
    match append(root, settings, std::slice::from_ref(&reading), family, account, seats, source, by, read_at, note) {
        Ok(_) => Ok(true),
        Err(Body::Unchanged(_)) => Ok(false),
        Err(Body::Refused(r)) => Err(r.to_string()),
    }
}

fn write_rows(settings: &Settings, file: &Path, rows: &[Value]) -> Result<(), Refused> {
    let _held = lock(settings, file).map_err(|_| Refused(not_taken(file, rows.first())))?;
    append_unlocked(file, rows).map_err(|row| Refused(not_taken(file, row)))
}

/// gen3's one refusal for every writer failure: `the ledger <p> did not take the row (<family> <account> <window>); rows
/// before it stand`.
fn not_taken(file: &Path, row: Option<&Value>) -> String {
    match row {
        Some(r) => format!(
            "the ledger {} did not take the row ({} {} {}); rows before it stand",
            file.display(),
            r["family"].as_str().unwrap_or_default(),
            r["account"].as_str().unwrap_or_default(),
            r["window"].as_str().unwrap_or_default(),
        ),
        None => format!("the ledger {} did not take the row; rows before it stand", file.display()),
    }
}

/// The ledger's writer flock (`<ledger>.lock`, the one gen3's writer takes), `.state/` made 0o700 first (gen3 ledgerfile
/// `_lock_fd`/`locked`). Held, a caller reads the ledger and appends with `append_unlocked` in one critical section.
pub(crate) fn lock(settings: &Settings, file: &Path) -> std::io::Result<LockGuard> {
    if let Some(dir) = file.parent() {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(dir)?;
    }
    let wait = settings.number("usagestated.lock_wait_s").unwrap_or(30.0);
    let poll = settings.number("usagestated.lock_poll_s").unwrap_or(0.005);
    let wait_s = if wait.is_finite() { wait.clamp(0.0, 3600.0) } else { 30.0 };
    let poll_s = if poll.is_finite() { poll.clamp(0.001, 60.0) } else { 0.005 };
    let deadline = Instant::now()
        .checked_add(fleetd_infra::time::safe_duration_secs(wait_s))
        .unwrap_or_else(Instant::now);
    let lock_path = PathBuf::from(format!("{}.lock", file.display()));
    LockGuard::exclusive_until(&lock_path, deadline, fleetd_infra::time::safe_duration_secs(poll_s))
}

/// Append `rows` under a held `lock` (gen3 ledgerfile `append_rows_unlocked`): all or nothing; the error names the row
/// a refusal names (None: the batch's first).
pub(crate) fn append_unlocked<'a>(file: &Path, rows: &'a [Value]) -> Result<(), Option<&'a Value>> {
    let mut buf = Vec::new();
    for row in rows {
        let mut line = fleetd_infra::json::encode(row).map_err(|_| Some(row))?;
        // gen3 `append_rows_unlocked`: a row past MAX_EVENT_BYTES refuses the whole batch (all-or-nothing).
        if line.len() > MAX_EVENT_BYTES {
            return Err(Some(row));
        }
        line.push(b'\n');
        buf.extend_from_slice(&line);
    }
    let first = rows.first();
    // O_APPEND + O_NOFOLLOW, never truncating: a row is appended after the last complete line, as gen3 writes it. A new
    // ledger is created 0o600 (gen3 opens it 0o600), so the private-file guard below holds for a file this made too.
    // Opened read+append so the last byte can be checked (gen3 `complete`) on the same descriptor under the flock.
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true).create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
        #[cfg(target_os = "linux")]
        opts.custom_flags(O_NOFOLLOW);
    }
    let mut f = opts.open(file).map_err(|_| first)?;
    private_regular(&f).map_err(|_| first)?;
    // gen3 `append_rows_unlocked`: `if not state.complete: return False`. A torn tail (a crash left a row with no closing
    // newline) is never glued onto: this append refuses, as gen3's does, rather than concatenate a valid row onto a broken
    // one. Under the flock a clean ledger always ends in `\n`, so this is exact.
    if !ends_with_newline(&f).map_err(|_| first)? {
        return Err(first);
    }
    f.write_all(&buf).and_then(|()| f.sync_data()).map_err(|_| first)?;
    Ok(())
}

/// Whether the ledger is empty or its last byte is `\n` (gen3 `_verify_once`'s `complete`: a canonical append cannot be
/// glued to a torn row). Reads one byte at the end without disturbing the append cursor's writes.
fn ends_with_newline(f: &std::fs::File) -> std::io::Result<bool> {
    use std::io::{Read, Seek, SeekFrom};
    let len = f.metadata()?.len();
    if len == 0 {
        return Ok(true);
    }
    let mut probe = f;
    probe.seek(SeekFrom::Start(len - 1))?;
    let mut last = [0u8; 1];
    probe.read_exact(&mut last)?;
    Ok(last[0] == b'\n')
}

/// gen3 `ledgerfile.append_rows_unlocked`'s post-open guard: a regular file, one link, owned by us. A path that resolves
/// to anything else is refused, never written through. (gen3's writer checks exactly these three; the extra `mode & 0o077`
/// test lives in `_private`, the VERIFY path, not the writer, so this port matches the writer it mirrors and does not
/// refuse a ledger gen3 would append to.)
#[cfg(unix)]
fn private_regular(f: &std::fs::File) -> std::io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let m = f.metadata()?;
    if m.is_file() && m.nlink() == 1 && m.uid() == fleetd_infra::peer::effective_uid() {
        Ok(())
    } else {
        Err(std::io::Error::other(
            "the ledger is not an owned private regular file",
        ))
    }
}

/// gen3's `MAX_EVENT_BYTES` (fleet/home.py): a row past it is refused, so a stated row never grows the ledger past what
/// gen3's own append would carry.
const MAX_EVENT_BYTES: usize = 64 * 1024;

/// Linux `O_NOFOLLOW`, so an append never follows a symlink planted at the ledger path. The bit is per architecture:
/// 0o400000 on x86, x86_64 and the asm-generic ABIs, but 0o100000 on arm and aarch64, where 0o400000 is O_LARGEFILE
/// (arch/arm64/include/uapi/asm/fcntl.h), so one literal for every ABI would silently drop the guard there.
#[cfg(all(target_os = "linux", any(target_arch = "arm", target_arch = "aarch64")))]
const O_NOFOLLOW: i32 = 0o100000;
#[cfg(all(target_os = "linux", not(any(target_arch = "arm", target_arch = "aarch64"))))]
const O_NOFOLLOW: i32 = 0o400000;

// -- rendering (gen3 list_lines, json_doc) ----------------------------------------------------------------------------------
fn list_lines(rows: &[Reading], now: f64, wall_pct: f64, ttl: f64, why: Option<&str>, file: &str) -> Vec<String> {
    let seats = account_seats(rows);
    let mut out = vec![format!("fleet capacity stated - the newest reading per (family, account, window) in {file}")];
    if let Some(why) = why { out.push(format!("  {why}")); }
    let got = newest(rows);
    if got.is_empty() {
        out.push("  no stated reading yet (fleet capacity stated add|paste writes one)".into());
        return out;
    }
    for ((fam, acct, win), r) in &got {
        let reset = match r.resets_at {
            None => "no reset stated".to_string(),
            Some(t) if t > now => format!("resets {} (in {})", stamp(t), age_dh(t - now)),
            Some(t) => format!("reset PASSED {} ago ({}): reads as reset", age_dh(now - t), stamp(t)),
        };
        let tail = match standing(r, now, wall_pct, ttl) {
            Some(Standing::Wall) => "; WALL: its seats are not woken or routed until the reset".to_string(),
            Some(Standing::Unconfirmed) => format!("; UNCONFIRMED: no refusal restated it within {}, so its seats are tried and their next refusal walls them again", age_dh(ttl)),
            None => String::new(),
        };
        let named = seats.get(&(fam.clone(), acct.clone())).filter(|s| !s.is_empty()).map(|s| s.join(", ")).unwrap_or_else(|| "none named".into());
        out.push(format!(
            "  {} {} {win:<7} {}% used, {reset}; {} by {}, read {} ago{tail}; seats {named}",
            r.family_said, acct, g(r.used_pct), r.source,
            r.by.as_deref().filter(|b| !b.is_empty()).unwrap_or("?"), age_dh(now - r.read_at),
        ));
    }
    out
}

fn json_doc(rows: &[Reading], now: f64, wall_pct: f64, ttl: f64, why: Option<&str>, file: &str) -> Value {
    let seats = account_seats(rows);
    let readings: Vec<Value> = newest(rows).iter().map(|((fam, acct, win), r)| {
        let held = standing(r, now, wall_pct, ttl);
        json!({
            "family": r.family_said, "account": acct, "window": win, "used_pct": r.used_pct,
            "resets_at": r.resets_at.map(stamp), "read_at": stamp(r.read_at),
            "age_s": round1(now - r.read_at), "source": r.source, "by": r.by,
            "seats": seats.get(&(fam.clone(), acct.clone())).cloned().unwrap_or_default(),
            "reset_passed": r.resets_at.is_some_and(|t| t <= now),
            "wall": held == Some(Standing::Wall),
            "unconfirmed": held == Some(Standing::Unconfirmed),
            "note": r.note,
        })
    }).collect();
    json!({"path": file, "at": stamp(now), "why": why, "readings": readings})
}

/// `round(x, 1)` (gen3 json_doc `age_s`): half to even, as CPython's round on a float.
fn round1(x: f64) -> f64 {
    let scaled = x * 10.0;
    let floor = scaled.floor();
    let rounded = if (scaled - floor - 0.5).abs() < 1e-9 {
        if (floor as i64) % 2 == 0 { floor } else { floor + 1.0 }
    } else {
        scaled.round()
    };
    rounded / 10.0
}

// -- argv (gen3 _parse) -----------------------------------------------------------------------------------------------------

/// gen3 `_parse`: valued options take one value, multi options accumulate, flags are booleans, an unknown `--x` refuses,
/// and a bare positional word is unexpected (`fleet capacity stated` has no positionals). A positional is collected and
/// refused only after the loop (gen3 `positional[0]`), so an unknown option anywhere wins the message, as gen3 orders it.
fn parse(args: &[String], valued: &[&str], flags: &[&str], multi: &[&str]) -> Result<Map<String, Value>, Body> {
    let mut got: Map<String, Value> = multi.iter().map(|m| ((*m).to_string(), Value::Array(Vec::new()))).collect();
    let (mut positional, mut i) = (Vec::<&str>::new(), 0);
    while i < args.len() {
        let a = args[i].as_str();
        if valued.contains(&a) || multi.contains(&a) {
            let Some(v) = args.get(i + 1) else { return Err(refused(format!("{a} needs a value"))); };
            if multi.contains(&a) {
                if let Some(Value::Array(arr)) = got.get_mut(a) { arr.push(Value::from(v.as_str())); }
            } else if got.contains_key(a) {
                return Err(refused(format!("{a} given twice")));
            } else {
                got.insert(a.to_string(), Value::from(v.as_str()));
            }
            i += 2;
        } else if flags.contains(&a) {
            got.insert(a.to_string(), Value::Bool(true));
            i += 1;
        } else if a.starts_with("--") {
            return Err(refused(format!("unknown option {a}")));
        } else {
            positional.push(a);
            i += 1;
        }
    }
    if let Some(first) = positional.first() { return Err(refused(format!("unexpected word {}", repr(first)))); }
    Ok(got)
}

/// `%g`: up to six significant digits, trailing zeros trimmed (CPython's `%g` for the percents gen3 prints).
pub(crate) fn g(v: f64) -> String {
    if !v.is_finite() { return format!("{v}"); }
    if v == 0.0 { return "0".into(); }
    let exp = v.abs().log10().floor() as i32;
    if !(-4..6).contains(&exp) { return normalize_g_exp(&format!("{v:.5e}")); }
    let decimals = (5 - exp).max(0) as usize;
    let s = format!("{v:.decimals$}");
    if s.contains('.') { s.trim_end_matches('0').trim_end_matches('.').to_string() } else { s }
}

/// Turn Rust's `{:e}` into CPython `%g`'s exponent spelling (`e+02`), trimming the mantissa's trailing zeros.
fn normalize_g_exp(s: &str) -> String {
    let Some((mant, exp)) = s.split_once('e') else { return s.to_string(); };
    let mant = if mant.contains('.') { mant.trim_end_matches('0').trim_end_matches('.') } else { mant };
    let exp: i32 = exp.parse().unwrap_or(0);
    format!("{mant}e{}{:02}", if exp < 0 { '-' } else { '+' }, exp.abs())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2026-11-20T18:50:00Z, the owner's real paste instant (gen3 test_usagestated.py:18).
    const READ: f64 = 1_795_200_600.0;

    // Every expectation below was captured by RUNNING gen3's fleetd/usagestated.py, not read from its tests.

    #[test]
    fn span_reads_gen3s_countdowns_and_refuses_a_leftover_number() {
        assert_eq!(span("4h 27m"), Some((16020.0, 60.0)));
        assert_eq!(span("2d 5h"), Some((190800.0, 3600.0)));
        assert_eq!(span("16d 8h"), Some((1411200.0, 3600.0)));
        assert_eq!(span("11d0h"), Some((950400.0, 3600.0)));
        assert_eq!(span("1w"), Some((604800.0, 604800.0)));
        assert_eq!(span("1.5h"), Some((5400.0, 3600.0)));
        assert_eq!(span("2 hours 5 minutes"), Some((7500.0, 60.0)));
        assert_eq!(span("nonsense"), None);
        assert_eq!(span("4h 27"), None, "a leftover number refuses");
    }

    #[test]
    fn window_words_match_gen3() {
        for (word, want) in [
            ("5h", "5h"),
            ("5-hour", "5h"),
            ("5hour", "5h"),
            ("rolling", "5h"),
            ("session", "5h"),
            ("daily", "daily"),
            ("day", "daily"),
            ("1d", "daily"),
            ("24h", "daily"),
            ("weekly", "weekly"),
            ("week", "weekly"),
            ("7d", "weekly"),
            ("monthly", "monthly"),
            ("month", "monthly"),
            ("30d", "monthly"),
            ("Weekly", "weekly"),
            (" DAILY ", "daily"),
        ] {
            assert_eq!(window_word(word), Some(want), "{word:?}");
        }
        assert_eq!(window_word("nope"), None);
    }

    #[test]
    fn header_words_match_gen3() {
        for (head, want) in [
            ("5-hour window", Some("5h")),
            ("Weekly", Some("weekly")),
            ("Monthly", Some("monthly")),
            ("session", Some("5h")),
            ("rolling window", Some("5h")),
            ("Week", Some("weekly")),
            ("24h", Some("daily")),
            ("30d", Some("monthly")),
            ("7d", Some("weekly")),
            ("5h", Some("5h")),
            ("daily", Some("daily")),
            ("nothing here", None),
        ] {
            assert_eq!(header_word(head), want, "{head:?}");
        }
    }

    #[test]
    fn parse_paste_matches_gen3s_battery() {
        // (window, used_pct, resets_at, precision_s) as gen3 parse_paste answers.
        type Reading<'a> = (&'a str, f64, Option<f64>, Option<f64>);
        let cases: &[(&str, &[Reading<'static>])] = &[
            (
                "5-hour window\n12% used\nResets in 4h 27m\nWeekly\n99% used\nResets in 2d 5h\nMonthly\n100% used\nResets in 16d 8h",
                &[
                    ("5h", 12.0, Some(1_795_216_620.0), Some(60.0)),
                    ("weekly", 99.0, Some(1_795_391_400.0), Some(3600.0)),
                    ("monthly", 100.0, Some(1_796_611_800.0), Some(3600.0)),
                ],
            ),
            ("Weekly 100% used, resets in 3d", &[("weekly", 100.0, Some(1_795_459_800.0), Some(86400.0))]),
            ("daily\n5% used", &[("daily", 5.0, None, None)]),
            ("monthly\n100% used\nresets 2026-12-07T02:50:00Z", &[("monthly", 100.0, Some(1_796_611_800.0), None)]),
            ("5h\n1.5% used\nresets in 30m", &[("5h", 1.5, Some(1_795_202_400.0), Some(60.0))]),
            ("session\n42% used\nresets in 2 hours 5 minutes", &[("5h", 42.0, Some(1_795_208_100.0), Some(60.0))]),
            ("rolling window\n7 % used\nresets in 1w", &[("5h", 7.0, Some(1_795_805_400.0), Some(604800.0))]),
            ("Week\n50% used\nReset in 11d0h", &[("weekly", 50.0, Some(1_796_151_000.0), Some(3600.0))]),
            ("Monthly\n100% used", &[("monthly", 100.0, None, None)]),
            ("24h\n3% used\nresets in 22 hours", &[("daily", 3.0, Some(1_795_279_800.0), Some(3600.0))]),
            ("30d\n9% used\nresets in 3 days", &[("monthly", 9.0, Some(1_795_459_800.0), Some(86400.0))]),
            ("7d\n8% used\nresets in 1 day", &[("weekly", 8.0, Some(1_795_287_000.0), Some(86400.0))]),
        ];
        for (text, want) in cases {
            let got = parse_paste(text, READ).unwrap_or_else(|e| panic!("{text:?}: {e}"));
            let got: Vec<Reading> = got
                .iter()
                .map(|r| (r.window.as_str(), r.used_pct, r.resets_at, r.precision_s))
                .collect();
            assert_eq!(&got, want, "{text:?}");
        }
    }

    #[test]
    fn parse_paste_refusals_match_gen3() {
        assert!(parse_paste("no windows here", READ).is_err());
        assert!(parse_paste("5h\nno percent", READ).is_err());
        assert!(parse_paste("5h\n10% used\n5h\n20% used", READ).is_err());
        assert!(
            parse_paste("10% used\n5h", READ).is_err(),
            "a percent before a window refuses"
        );
    }

    /// RUN gen3 (fleetd/usagestated.py `_parse`) on these exact argvs; the message and its ordering are gen3's:
    /// `["foo","--bogus"] -> "unknown option --bogus"`, `["foo","bar"] -> "unexpected word 'foo'"`,
    /// `["--bogus","foo"] -> "unknown option --bogus"`. A positional is refused only after the loop, so an unknown option
    /// wins; the port must order the same way, never refuse the positional first.
    #[test]
    fn parse_refuses_an_unknown_option_before_a_positional_as_gen3_orders_it() {
        let av = |v: &[&str]| -> Vec<String> { v.iter().map(|s| (*s).to_string()).collect() };
        let msg = |args: Vec<String>| -> String {
            match parse(&args, &[], &[], &[]) {
                Err(Body::Refused(e)) => e.0,
                Ok(_) | Err(Body::Unchanged(_)) => panic!("{args:?}: expected a refusal"),
            }
        };
        assert_eq!(msg(av(&["foo", "--bogus"])), "unknown option --bogus");
        assert_eq!(msg(av(&["foo", "bar"])), "unexpected word 'foo'");
        assert_eq!(msg(av(&["--bogus", "foo"])), "unknown option --bogus");
        assert_eq!(msg(av(&["a"])), "unexpected word 'a'");
    }

    #[test]
    fn ts_shape_matches_pk() {
        for ok in ["2026-11-20T18:50:00", "2026-11-20T18:50", "2026-11-20"] {
            assert!(parse_ts_epoch(ok).is_some(), "{ok}");
        }
        for bad in [
            "2026-11-20T18:50:00.5",
            "2026-11-20T18:50:00+00:00",
            "2026-11-20 18:50:00",
            "18:50",
            "",
        ] {
            assert!(parse_ts_epoch(bad).is_none(), "{bad}");
        }
        assert_eq!(parse_ts_epoch("2026-11-20T18:50:00Z"), Some(READ));
        assert_eq!(
            parse_ts_epoch("2026-11-20T24:00"),
            parse_ts_epoch("2026-11-21T00:00")
        );
    }

    #[test]
    fn age_matches_gen3s_units() {
        for (s, want) in [
            (0.0, "0s"),
            (45.0, "45s"),
            (59.0, "59s"),
            (60.0, "1m"),
            (90.0, "1m"),
            (3599.0, "59m"),
            (3600.0, "1h00m"),
            (3660.0, "1h01m"),
            (36000.0, "10h00m"),
            (169200.0, "47h00m"),
            (172800.0, "2d00h"),
            (1411200.0, "16d08h"),
        ] {
            assert_eq!(age_dh(s), want, "{s}");
        }
    }

    #[test]
    fn g_matches_cpython_percent_g() {
        for (v, want) in [
            (12.0, "12"),
            (99.0, "99"),
            (100.0, "100"),
            (1.5, "1.5"),
            (12.345, "12.345"),
            (33.333333, "33.3333"),
            (0.0, "0"),
            (7.0, "7"),
        ] {
            assert_eq!(g(v), want, "{v}");
        }
    }

    fn alice_rows() -> Vec<Reading> {
        let raw = [
            json!({"v":1,"family":"opencode-go","account":"alice","seats":["seat-a","seat-b"],"window":"5h","used_pct":12,"resets_at":"2026-11-20T23:17:00Z","read_at":"2026-11-20T18:50:00Z","source":"owner-paste","by":"owner-seat","note":null}),
            json!({"v":1,"family":"opencode-go","account":"alice","seats":["seat-a","seat-b"],"window":"weekly","used_pct":99,"resets_at":"2026-11-22T23:50:00Z","read_at":"2026-11-20T18:50:00Z","source":"owner-paste","by":"owner-seat","note":null}),
            json!({"v":1,"family":"opencode-go","account":"alice","seats":["seat-a","seat-b"],"window":"monthly","used_pct":100,"resets_at":"2026-12-07T02:50:00Z","read_at":"2026-11-20T18:50:00Z","source":"owner-paste","by":"owner-seat","note":null}),
        ];
        raw.iter().filter_map(clean).collect()
    }

    #[test]
    fn list_lines_match_gen3_at_read_and_ten_hours() {
        let rows = alice_rows();
        assert_eq!(
            list_lines(&rows, READ, 100.0, 12.0 * 3600.0, None, "X"),
            vec![
                "fleet capacity stated - the newest reading per (family, account, window) in X",
                "  opencode-go alice 5h      12% used, resets 2026-11-20T23:17:00Z (in 4h27m); owner-paste by owner-seat, read 0s ago; seats seat-a, seat-b",
                "  opencode-go alice monthly 100% used, resets 2026-12-07T02:50:00Z (in 16d08h); owner-paste by owner-seat, read 0s ago; WALL: its seats are not woken or routed until the reset; seats seat-a, seat-b",
                "  opencode-go alice weekly  99% used, resets 2026-11-22T23:50:00Z (in 2d05h); owner-paste by owner-seat, read 0s ago; seats seat-a, seat-b",
            ]
        );
        assert_eq!(
            list_lines(&rows, READ + 36000.0, 100.0, 12.0 * 3600.0, None, "X"),
            vec![
                "fleet capacity stated - the newest reading per (family, account, window) in X",
                "  opencode-go alice 5h      12% used, reset PASSED 5h33m ago (2026-11-20T23:17:00Z): reads as reset; owner-paste by owner-seat, read 10h00m ago; seats seat-a, seat-b",
                "  opencode-go alice monthly 100% used, resets 2026-12-07T02:50:00Z (in 15d22h); owner-paste by owner-seat, read 10h00m ago; WALL: its seats are not woken or routed until the reset; seats seat-a, seat-b",
                "  opencode-go alice weekly  99% used, resets 2026-11-22T23:50:00Z (in 43h00m); owner-paste by owner-seat, read 10h00m ago; seats seat-a, seat-b",
            ]
        );
    }

    #[test]
    fn json_doc_matches_gen3_at_ten_hours() {
        let rows = alice_rows();
        let got = json_doc(&rows, READ + 36000.0, 100.0, 12.0 * 3600.0, None, "X");
        let reading = |win: &str, resets: &str, passed: bool, wall: bool, used: f64| {
            json!({"account": "alice", "age_s": 36000.0, "by": "owner-seat", "family": "opencode-go",
                   "note": null, "read_at": "2026-11-20T18:50:00Z", "reset_passed": passed,
                   "resets_at": resets, "seats": ["seat-a", "seat-b"], "source": "owner-paste",
                   "unconfirmed": false, "used_pct": used, "wall": wall, "window": win})
        };
        let want = json!({"at": "2026-11-21T04:50:00Z", "path": "X", "why": null, "readings": [
            reading("5h", "2026-11-20T23:17:00Z", true, false, 12.0),
            reading("monthly", "2026-12-07T02:50:00Z", false, true, 100.0),
            reading("weekly", "2026-11-22T23:50:00Z", false, false, 99.0),
        ]});
        assert_eq!(got, want);
    }

    #[test]
    fn wall_text_and_standing_match_gen3() {
        let rows = alice_rows();
        let ws = walls(&rows, READ, 100.0, 12.0 * 3600.0);
        assert_eq!(
            ws.len(),
            1,
            "only the monthly 100% with a reset ahead walls"
        );
        assert_eq!(
            wall_text(&ws[0], READ),
            "stated: opencode-go alice monthly 100% used until 2026-12-07T02:50:00Z (in 16d08h; owner-paste by owner-seat, read 0s ago)"
        );
        let monthly = rows.iter().find(|r| r.window == "monthly").unwrap();
        assert_eq!(
            standing(monthly, READ + 13.0 * 3600.0, 100.0, 12.0 * 3600.0),
            Some(Standing::Unconfirmed)
        );
    }

    #[test]
    fn seat_wall_picks_the_latest_reset_holding_the_seat() {
        let rows = alice_rows();
        let w =
            seat_wall(&rows, "seat-a", READ, 100.0, 12.0 * 3600.0, None).expect("seat-a is held");
        assert_eq!(w.window, "monthly");
        assert!(seat_wall(&rows, "nobody", READ, 100.0, 12.0 * 3600.0, None).is_none());
        assert!(seat_wall(
            &rows,
            "seat-a",
            READ,
            100.0,
            12.0 * 3600.0,
            Some(READ + 1.0)
        )
        .is_none());
    }

    #[test]
    fn make_row_shape_and_refusals_match_gen3() {
        let row = make_row(
            "opencode-go",
            "alice",
            "monthly",
            100.0,
            Some(1_796_611_800.0),
            READ,
            "owner-paste",
            "owner-seat",
            &["seat-b".into(), "seat-a".into()],
            None,
        )
        .unwrap();
        assert_eq!(row["v"], 1);
        assert_eq!(row["used_pct"], 100);
        assert!(
            row["used_pct"].is_i64(),
            "an integer percent stores as an integer"
        );
        assert_eq!(
            row["seats"],
            json!(["seat-a", "seat-b"]),
            "sorted, de-duplicated"
        );
        assert_eq!(row["resets_at"], "2026-12-07T02:50:00Z");
        assert_eq!(row["read_at"], "2026-11-20T18:50:00Z");
        assert_eq!(row["note"], Value::Null);
        assert!(make_row(
            "x",
            "y",
            "fortnightly",
            3.0,
            None,
            READ,
            "owner",
            "o",
            &[],
            None
        )
        .is_err());
        assert!(make_row("x", "y", "weekly", 3.0, None, READ, "bogus", "o", &[], None).is_err());
        assert!(make_row(
            "x",
            "bad seat",
            "weekly",
            3.0,
            None,
            READ,
            "owner",
            "o",
            &["a b".into()],
            None
        )
        .is_err());
    }

    #[test]
    fn prod_panic_audit_parse_paste_handles_multibyte_and_casefold_unicode() {
        let got = parse_paste("5-hour — 40% resets in 2h", READ).expect("parses em-dash line");
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].window, "5h");
        assert_eq!(got[0].used_pct, 40.0);
        assert_eq!(got[0].resets_at, Some(READ + 7200.0));

        let prefix = "İ".repeat(20);
        let got2 = parse_paste(&format!("{prefix} 5-hour 40% resets in 2h"), READ)
            .expect("parses dotted-I line without byte-index shift panic");
        assert_eq!(got2.len(), 1);
        assert_eq!(got2[0].resets_at, Some(READ + 7200.0));
        assert_eq!(resets_group("resets in 2h — ok"), "2h — ok");
    }
}

#[cfg(test)]
mod hardening_tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn lock_bounds_extreme_wait_and_poll_settings_without_panicking() {
        let root = std::env::temp_dir().join(format!("fleet-hardening-stated-lock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let ledger = root.join(".state/usage-stated.jsonl");
        for cfg in [
            r#"{"usagestated.lock_wait_s": 1e30, "usagestated.lock_poll_s": 1e30}"#,
            r#"{"usagestated.lock_wait_s": 1e18, "usagestated.lock_poll_s": 0.005}"#,
        ] {
            std::fs::write(root.join("settings.json"), cfg).unwrap();
            let s = Settings::load(&root).unwrap();
            let guard = lock(&s, &ledger).unwrap();
            drop(guard);
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn load_at_refuses_symlink_ledger() {
        let root = std::env::temp_dir().join(format!("fleet-hardening-stated-link-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let row = make_row(
            "opencode-go",
            "alice",
            "monthly",
            100.0,
            Some(1_796_611_800.0),
            1_795_200_600.0,
            "owner-paste",
            "owner-seat",
            &["seat-a".to_owned()],
            None,
        )
        .unwrap();
        let real = root.join("real.jsonl");
        std::fs::write(&real, format!("{row}\n")).unwrap();
        let link = root.join("link.jsonl");
        symlink(&real, &link).unwrap();

        let (rows, why) = load_at(&link);
        assert!(rows.is_empty(), "symlink ledger must not be read");
        assert!(why.is_some(), "symlink ledger must report an unreadable reason");
        let (ok_rows, ok_why) = load_at(&real);
        assert_eq!(ok_rows.len(), 1);
        assert!(ok_why.is_none());
        let _ = std::fs::remove_dir_all(&root);
    }
}
