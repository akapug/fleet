//! The seat-exemption review: every per-seat off-word an operator wrote into a words setting (`<seat>=off`, `=0`,
//! `=false`; the grammar is `fleetd_infra::seat_exemption`), each with the settings-ledger row that wrote it (who, when,
//! `--because`, `--until`), read RED when the arrangement that justified it is gone:
//!
//!  (a) the word names a seat that is Gone (no record), Archived or renamed: it binds no live seat;
//!  (b) its `--because` rests on a seat that is Gone, Archived or renamed, on a user unit that is not running, or on a
//!   mechanism (`seats.exemption_mechanisms`: an operator agent, a dispatcher) no running unit or recorded seat carries;
//!  (c) it has no end (no `--until`, no `:valid_until=`) and is older than `seats.exemption_review_days`, or no ledger row
//!   says who wrote it or why.
//!
//! The seat doctor (duty 13, `fleet seat doctor`, `fleet doctor`) and the capacity board's seat lines (duty 10) read this
//! one review; it writes nothing.

use fleetd_infra::filecache::FileStamp;
use crate::record::{archive_live_map, archive_phrase, lineage_path, read_lineage_pub};
use fleetd_infra::seat_exemption::{
    off_word, seat_keyed, word_end, DEFAULT_LOOKBACK_DAYS, DEFAULT_MECHANISMS, DEFAULT_NOTICE_H, DEFAULT_REVIEW_DAYS, REVIEW_DAYS_KEY,
};
use fleetd_infra::settings_until::{format_until_iso, parse_until_str, until_view, RECORDS};
use fleetd_infra::time::{self, Zone};
use fleetd_infra::unit_census::{Units, LIVE_UNIT};
use serde_json::{json, Map, Value};
use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

/// Maximum distinct settings-ledger paths held in `SETTERS_CACHE`.
const SETTERS_CACHE_MAX: usize = 16;
const SETTERS_PROBE_BYTES: usize = 64;

type SetByMap = BTreeMap<(String, String), SetBy>;

#[derive(Clone)]
struct CachedSetters {
    path: PathBuf,
    stamp: FileStamp,
    read_to: u64,
    head_probe: Vec<u8>,
    tail_probe: Vec<u8>,
    rows: Arc<SetByMap>,
}

static SETTERS_CACHE: OnceLock<Mutex<Vec<CachedSetters>>> = OnceLock::new();

fn setters_cache() -> &'static Mutex<Vec<CachedSetters>> {
    SETTERS_CACHE.get_or_init(|| Mutex::new(Vec::new()))
}

/// Heap census for the exemption settings-ledger cache.
pub(crate) fn census() -> Vec<fleetd_infra::heap::Reading> {
    vec![fleetd_infra::heap::Reading::new(
        "seats.exemptions.setters_cache",
        "SETTERS_CACHE",
        "capped",
    )
    .bound(SETTERS_CACHE_MAX)
    .read(setters_cache(), |r, held| {
        let bytes: u64 = held
            .iter()
            .map(|e| {
                (e.path.as_os_str().len()
                    + e.rows
                        .iter()
                        .map(|((k, w), s)| {
                            k.len()
                                + w.len()
                                + s.ts.len()
                                + s.who.len()
                                + s.why.len()
                                + s.until.as_ref().map_or(0, String::len)
                                + 96
                        })
                        .sum::<usize>()) as u64
            })
            .sum();
        r.entries(held.len()).bytes(bytes)
    })]
}

/// The settings ledger every settings write appends to, beside the override (fleetd-store's `settings-changes.jsonl`).
const LEDGER: &str = "settings-changes.jsonl";
const OVERRIDES: &str = "settings.json";
/// The owner zone, the planner's own clock keys and shipped defaults (fleetd-planner clock.rs; settings
/// clock.zone / clock.zoneinfo_dir): a date-only `valid_until=YYYY-MM-DD` ends at that zone's next midnight.
const ZONE_KEY: &str = "clock.zone";
const ZONEINFO_KEY: &str = "clock.zoneinfo_dir";
const DEFAULT_ZONE: &str = "America/Los_Angeles";
const DEFAULT_ZONEINFO: &str = "/usr/share/zoneinfo";
const DAY_S: f64 = 86_400.0;
/// A `--because` longer than this is cut in a line (the JSON keeps it whole).
const WHY_CHARS: usize = 140;
const UNIT_SUFFIXES: [&str; 5] = [".service", ".timer", ".socket", ".path", ".target"];

/// The review settings, read: the age bound, the mechanism words, the lapsed and expiring windows, and the owner zone.
#[derive(Debug, Clone)]
pub struct Review {
    pub days: f64,
    pub mechanisms: Vec<String>,
    pub lookback_days: f64,
    pub notice_h: f64,
    /// The owner's zone (clock.zone / clock.zoneinfo_dir, the planner's clock): a date-only end stands through that
    /// zone's day; one that does not load reads UTC, as the planner's clock does.
    zone: Zone,
}

impl Review {
    /// From the caller's settings reader (`get(key)`, Null when unset): a value that is unset or not of the key's type
    /// reads the shipped default.
    pub fn read(get: &dyn Fn(&str) -> Value) -> Review {
        let positive = |key: &str, default: f64| get(key).as_f64().filter(|d| d.is_finite() && *d > 0.0).unwrap_or(default);
        let mechanisms = DEFAULT_MECHANISMS.iter().map(|w| (*w).to_owned()).collect();
        let text = |key: &str, default: &str| -> String {
            get(key).as_str().map(str::trim).filter(|v| !v.is_empty()).unwrap_or(default).to_owned()
        };
        let zone = Zone::load(Path::new(&text(ZONEINFO_KEY, DEFAULT_ZONEINFO)), &text(ZONE_KEY, DEFAULT_ZONE))
            .unwrap_or_else(|_| Zone::utc());
        Review {
            days: positive(REVIEW_DAYS_KEY, DEFAULT_REVIEW_DAYS),
            mechanisms,
            lookback_days: DEFAULT_LOOKBACK_DAYS,
            notice_h: DEFAULT_NOTICE_H,
            zone,
        }
    }
}

/// Where a seat stands, as the review asks it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Standing {
    Recorded,
    Archived(String),
    Renamed(String),
    Gone,
}

impl Standing {
    fn gone_phrase(&self, seat: &str) -> Option<String> {
        match self {
            Standing::Recorded => None,
            Standing::Archived(why) => Some(format!("{seat} is archived ({why})")),
            Standing::Renamed(to) => Some(format!("{seat} was renamed to {to}")),
            Standing::Gone => Some(format!("{seat} is Gone (no seat record holds it)")),
        }
    }
}

/// The seats the estate knows: recorded, archived (a live archive record) and renamed (the actor lineage), by lowercase
/// name.
#[derive(Debug, Clone, Default)]
pub struct Estate {
    recorded: BTreeSet<String>,
    archived: BTreeMap<String, String>,
    renamed: BTreeMap<String, String>,
}

impl Estate {
    /// The register's names (the caller's read) with the archive and the rename lineage under `global`. An archive or a
    /// lineage that does not read fails the whole review: a down seat must not read as Gone, nor a renamed one as live.
    pub fn read(global: &Path, recorded: impl IntoIterator<Item = String>) -> Result<Estate, String> {
        let archived = archive_live_map(global)
            .map_err(|e| format!("the seat archive did not read ({e})"))?
            .unwrap_or_default()
            .into_iter()
            .map(|(seat, rec)| (seat.to_lowercase(), archive_phrase(&rec)))
            .collect();
        let (doc, _) = read_lineage_pub(&lineage_path(global)).map_err(|e| format!("the rename lineage did not read ({e})"))?;
        let mut renamed = BTreeMap::new();
        if let (Some(by_name), Some(actors)) = (doc.get("by_name").and_then(Value::as_object), doc.get("actors").and_then(Value::as_object)) {
            for (name, aid) in by_name {
                let canon = aid.as_str().and_then(|a| actors.get(a)).and_then(|a| a.get("canonical_name")).and_then(Value::as_str);
                if let Some(canon) = canon.filter(|c| !c.eq_ignore_ascii_case(name)) {
                    renamed.insert(name.to_lowercase(), canon.to_owned());
                }
            }
        }
        Ok(Estate { recorded: recorded.into_iter().map(|n| n.to_lowercase()).collect(), archived, renamed })
    }

    /// An estate from its parts (a caller or a tooth that already holds them).
    pub fn of(recorded: &[&str], archived: &[(&str, &str)], renamed: &[(&str, &str)]) -> Estate {
        Estate {
            recorded: recorded.iter().map(|n| n.to_lowercase()).collect(),
            archived: archived.iter().map(|(n, why)| (n.to_lowercase(), (*why).to_owned())).collect(),
            renamed: renamed.iter().map(|(n, to)| (n.to_lowercase(), (*to).to_owned())).collect(),
        }
    }

    pub fn standing(&self, seat: &str) -> Standing {
        let key = seat.to_lowercase();
        if let Some(why) = self.archived.get(&key) {
            Standing::Archived(why.clone())
        } else if self.recorded.contains(&key) {
            Standing::Recorded
        } else if let Some(to) = self.renamed.get(&key) {
            Standing::Renamed(to.clone())
        } else {
            Standing::Gone
        }
    }

    fn knows(&self, name: &str) -> bool {
        let key = name.to_lowercase();
        self.recorded.contains(&key) || self.archived.contains_key(&key) || self.renamed.contains_key(&key)
    }

    /// The recorded seats that are not set aside: the ones a mechanism can be running as.
    fn standing_seats(&self) -> impl Iterator<Item = &String> {
        self.recorded.iter().filter(|n| !self.archived.contains_key(*n))
    }
}

/// The ledger row that wrote one word: when, by whom, why, and the `--until` it named.
#[derive(Debug, Clone, PartialEq)]
pub struct SetBy {
    pub ts: String,
    pub at: Option<f64>,
    pub who: String,
    pub why: String,
    pub until: Option<String>,
}

/// One off-word under review.
#[derive(Debug, Clone, PartialEq)]
pub struct Exemption {
    pub key: String,
    pub word: String,
    pub seat: String,
    /// The end it carries: the key's `--until` dose, else the word's own `:valid_until=`.
    pub until: Option<String>,
    pub set: Option<SetBy>,
    /// Why it reads RED; empty is green.
    pub reds: Vec<String>,
    /// What the review saw that is no fault (a lapsed embedded end, a liveness read that did not answer).
    pub notes: Vec<String>,
}

impl Exemption {
    pub fn is_red(&self) -> bool {
        !self.reds.is_empty()
    }

    /// One line: the word, its ledger row, its end, and its verdict with every reason.
    pub fn line(&self) -> String {
        let set = match &self.set {
            Some(s) => {
                let why: String = s.why.chars().take(WHY_CHARS).collect();
                let cut = if s.why.chars().count() > WHY_CHARS { "..." } else { "" };
                format!("set {} by {}: \"{why}{cut}\"", s.ts, s.who)
            }
            None => "no ledger row".to_owned(),
        };
        let until = self.until.as_deref().map_or_else(|| "no --until".to_owned(), |u| format!("until {u}"));
        let verdict = if self.is_red() { format!("RED: {}", self.reds.join("; ")) } else { "ok".to_owned() };
        let notes = if self.notes.is_empty() { String::new() } else { format!(" (note: {})", self.notes.join("; ")) };
        format!("{} {}: {set}; {until}{notes}: {verdict}", self.key, self.word)
    }

    pub fn to_json(&self) -> Value {
        json!({
            "key": self.key, "word": self.word, "seat": self.seat, "until": self.until, "red": self.is_red(),
            "reds": self.reds, "notes": self.notes,
            "set": self.set.as_ref().map(|s| json!({"ts": s.ts, "who": s.who, "why": s.why, "until": s.until})),
        })
    }
}

/// A seat word with an end near now: lapsed (its end passed within the lookback) or expiring (its end comes within the
/// notice).
#[derive(Debug, Clone, PartialEq)]
pub struct TimedWord {
    pub key: String,
    pub word: String,
    pub seat: String,
    pub end: String,
    /// true: the end has passed and the word grants nothing now; false: it ends within the notice.
    pub lapsed: bool,
    pub set: Option<SetBy>,
    hours: f64,
    /// The instant `end` falls at (a date-only end: the owner zone's day end).
    at: f64,
    hour: String,
}

/// [`owner_hour`] on the zone `settings` name.
pub(crate) fn hour_on_owners_clock(settings: &Map<String, Value>, at: f64) -> String {
    let text = |key: &str, shipped: &str| settings.get(key).and_then(Value::as_str).filter(|v| !v.is_empty()).unwrap_or(shipped).to_owned();
    let zone = Zone::load(Path::new(&text(ZONEINFO_KEY, DEFAULT_ZONEINFO)), &text(ZONE_KEY, DEFAULT_ZONE)).unwrap_or_else(|_| Zone::utc());
    owner_hour(&zone, at)
}

fn owner_hour(zone: &Zone, at: f64) -> String {
    let t = at.floor() as i64;
    let rem = (t + zone.offset_at(t)).rem_euclid(86_400);
    format!("{:02}:{:02} {}", rem / 3600, (rem % 3600) / 60, zone.abbr_at(t))
}

impl TimedWord {
    pub fn line(&self) -> String {
        let at = format_until_iso(self.at).filter(|iso| *iso != self.end).map_or_else(String::new, |iso| format!(" at {iso}"));
        let when = if self.lapsed {
            format!("lapsed {}{at} ({:.0} h ago): it grants nothing now", self.end, self.hours)
        } else {
            format!("expiring {}{at} (in {:.0} h), {} owner time", self.end, self.hours, self.hour)
        };
        let set = match &self.set {
            Some(s) => {
                let why: String = s.why.chars().take(WHY_CHARS).collect();
                let cut = if s.why.chars().count() > WHY_CHARS { "..." } else { "" };
                format!("set {} by {}: \"{why}{cut}\"", s.ts, s.who)
            }
            None => "no ledger row".to_owned(),
        };
        format!("{} {}: {when}; {set}", self.key, self.word)
    }

    pub fn to_json(&self) -> Value {
        json!({
            "key": self.key, "word": self.word, "seat": self.seat, "end": self.end, "ends_at": format_until_iso(self.at),
            "lapsed": self.lapsed,
            "set": self.set.as_ref().map(|s| json!({"ts": s.ts, "who": s.who, "why": s.why, "until": s.until})),
        })
    }
}

/// The review's whole reading: the off-words under review, the seat words whose end is near, and the dated words whose
/// name is no seat under the same windows.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Reading {
    pub exemptions: Vec<Exemption>,
    pub timed: Vec<TimedWord>,
    /// The dated words near their end whose name is no seat (`seat` holds that name): a family, provider, pool or login
    /// word, under the same windows as `timed`. The capacity board prints them; no seat's doctor check reads them.
    pub dated: Vec<TimedWord>,
}

/// A word's end as an instant: a bare date (`YYYY-MM-DD`) stands through the END of that day in the owner's zone
/// (`zone.day_end`, the planner clock's reading), the day the cap words pass; a full instant (RFC3339/ISO) is read
/// as written, UTC; a word clause's compact stamp (`YYYYMMDDTHHMM[Z]`, the form `capacity.mode_words` words carry) reads
/// as UTC ([`time::basic_instant`], the one reader of that grammar). None for text that is none of these.
fn until_instant(end: &str, zone: &Zone) -> Option<f64> {
    let end = end.trim();
    if let Some((y, m, d)) = time::parse_date(end) {
        return zone.day_end(y, m, d).map(|t| t as f64);
    }
    parse_until_str(end).or_else(|| time::basic_instant(end))
}

/// One dated word: (key, word, name, end as written, the instant it falls at, whether its name is a seat).
type Ended = (String, String, String, String, f64, bool);

/// Every word with an end in the raw override map: a word's own `:valid_until=` or `:until=`, or the end of the key's
/// `--until` dose over a seat-keyed key's words (a lapsed dose the clock has not yet written back still names its words).
/// In a seat-keyed key every word's name is a seat; elsewhere the name is a seat when the estate knows it, and any other
/// name (a family, provider, pool or login word) is kept as no seat's. -> (key, word, name, end, at, a seat's).
fn ended_words(overrides: &Map<String, Value>, estate: &Estate, zone: &Zone) -> Vec<Ended> {
    let mut out = Vec::new();
    for (key, value) in overrides.iter().filter(|(k, _)| k.as_str() != RECORDS) {
        for word in written_words(key, value) {
            if let Some((name, end)) = word_end(&word) {
                if let Some(at) = until_instant(&end, zone) {
                    let seat = seat_keyed(key) || estate.knows(&name);
                    out.push((key.clone(), word, name, end, at, seat));
                }
            }
        }
    }
    for (key, dose) in overrides.get(RECORDS).and_then(Value::as_object).into_iter().flatten().filter(|(k, _)| seat_keyed(k)) {
        let Some(at) = dose.get("until").and_then(|u| u.as_f64().or_else(|| u.as_str().and_then(parse_until_str))) else { continue };
        let Some(end) = format_until_iso(at) else { continue };
        for word in dose.get("value").map(|v| written_words(key, v)).unwrap_or_default() {
            let name = word.split([':', '=']).next().unwrap_or("").trim().to_owned();
            if !name.is_empty() && name != "*" && word_end(&word).is_none() {
                out.push((key.clone(), word, name, end.clone(), at, true));
            }
        }
    }
    out
}

/// The words whose end is near (the caller kept those inside the lookback and the notice), each lapsed or expiring,
/// with the ledger row that wrote it and the hour its end falls at on the owner's clock.
fn timed(ended: Vec<Ended>, set_by: &BTreeMap<(String, String), SetBy>, zone: &Zone, now: f64) -> Vec<TimedWord> {
    ended
        .into_iter()
        .map(|(key, word, seat, end, at, _)| TimedWord {
            set: set_by.get(&(key.clone(), word.clone())).cloned(),
            lapsed: at <= now,
            hours: (now - at).abs() / 3600.0,
            hour: owner_hour(zone, at),
            at,
            key,
            word,
            seat,
            end,
        })
        .collect()
}

/// Every off-word in the override map (its effective, `--until`-resolved values): in a seat-keyed setting
/// (`*_seats`, `*_seat_words`) every off-word, elsewhere only one whose name is a seat the estate knows.
fn off_words(overrides: &Map<String, Value>, estate: &Estate) -> Vec<(String, String, fleetd_infra::seat_exemption::OffWord)> {
    let mut out = Vec::new();
    for (key, value) in overrides.iter().filter(|(k, _)| k.as_str() != RECORDS) {
        for word in written_words(key, value) {
            if let Some(off) = off_word(&word).filter(|o| seat_keyed(key) || estate.knows(&o.seat)) {
                out.push((key.clone(), word, off));
            }
        }
    }
    out
}

/// The words `key`'s written value holds: a list as it stands, and `{add, drop}` over the shipped list.
fn written_words(key: &str, v: &Value) -> Vec<String> {
    match fleetd_infra::settings_keyed::parse_delta(v) {
        Some((add, drop)) => fleetd_infra::settings_keyed::apply_delta(&fleetd_infra::settings_read::fleet_default_words(key), &add, &drop),
        None => v.as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect(),
    }
}

fn words_of(key: &str, v: &Value) -> BTreeSet<String> {
    written_words(key, v).into_iter().collect()
}

fn read_setters_probes(file: &std::fs::File, read_to: u64) -> std::io::Result<(Vec<u8>, Vec<u8>)> {
    let take = (read_to as usize).min(SETTERS_PROBE_BYTES);
    if take == 0 {
        return Ok((Vec::new(), Vec::new()));
    }
    let mut head = vec![0u8; take];
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt as _;
        file.read_exact_at(&mut head, 0)?;
        if read_to <= SETTERS_PROBE_BYTES as u64 {
            return Ok((head.clone(), head));
        }
        let mut tail = vec![0u8; take];
        file.read_exact_at(&mut tail, read_to - take as u64)?;
        Ok((head, tail))
    }
    #[cfg(not(unix))]
    {
        use std::io::{Read as _, Seek as _, SeekFrom};
        let mut f = file;
        f.seek(SeekFrom::Start(0))?;
        f.read_exact(&mut head)?;
        if read_to <= SETTERS_PROBE_BYTES as u64 {
            return Ok((head.clone(), head));
        }
        let mut tail = vec![0u8; take];
        f.seek(SeekFrom::Start(read_to - take as u64))?;
        f.read_exact(&mut tail)?;
        Ok((head, tail))
    }
}

fn fold_setter_line(all: &mut SetByMap, trimmed: &str) {
    if trimmed.is_empty() {
        return;
    }
    let Ok(row) = serde_json::from_str::<Value>(trimmed) else { return };
    let Some(key) = row.get("key").and_then(Value::as_str) else { return };
    if row.get("phase").and_then(Value::as_str) == Some("refused") {
        return;
    }
    let Some([old, new]) = row.get("change").and_then(Value::as_array).map(Vec::as_slice) else { return };
    let (old, new) = (words_of(key, old), words_of(key, new));
    let text = |a: &str, b: &str| row.get(a).or_else(|| row.get(b)).and_then(Value::as_str).unwrap_or("").to_owned();
    let ts = text("ts", "ts");
    let until = match row.get("until") {
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        Some(Value::Number(n)) => n.as_f64().and_then(format_until_iso),
        _ => None,
    };
    let set = SetBy { at: parse_until_str(&ts), ts, who: text("who", "by"), why: text("why", "because"), until };
    for gone in old.difference(&new) {
        all.remove(&(key.to_owned(), gone.clone()));
    }
    for word in new.difference(&old) {
        all.insert((key.to_owned(), word.clone()), set.clone());
    }
}

/// The ledger row that introduced each (key, word) still standing, read a line at a time: a row's `change` [old, new] introduces every word of new not in old and retires every word of old not in new; a refused row changes nothing.
fn setters(ledger: &Path, keys: &BTreeSet<String>) -> Result<BTreeMap<(String, String), SetBy>, String> {
    let filter = |all: &SetByMap| -> SetByMap {
        all.iter()
            .filter(|((k, _), _)| keys.contains(k))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    };
    let (pre_stamp, pre_settled) = match std::fs::symlink_metadata(ledger) {
        Ok(meta) if meta.file_type().is_file() => {
            let (stamp, settled) = fleetd_infra::filecache::meta_stamp(&meta);
            (Some(stamp), settled)
        }
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(BTreeMap::new()),
        _ => (None, false),
    };
    let existing = setters_cache().lock().ok().and_then(|mut held| {
        let pos = held.iter().position(|e| e.path == ledger)?;
        let entry = held[pos].clone();
        fleetd_infra::filecache::touch(&mut held, pos);
        Some(entry)
    });
    if let (Some(stamp), true, Some(cached)) = (pre_stamp, pre_settled, existing.as_ref()) {
        if cached.stamp == stamp {
            return Ok(filter(&cached.rows));
        }
    }

    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    let mut file = match fleetd_infra::fs::open_no_follow(ledger, &mut opts, true) {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(e) => return Err(format!("the settings ledger {} did not read ({e})", ledger.display())),
    };
    let meta = file
        .metadata()
        .map_err(|e| format!("the settings ledger {} did not read ({e})", ledger.display()))?;
    if !meta.is_file() {
        return Err(format!("the settings ledger {} did not read (not a regular file)", ledger.display()));
    }
    let (post_stamp, _) = fleetd_infra::filecache::meta_stamp(&meta);

    let (mut all, start_off) = match existing.as_ref() {
        Some(c)
            if c.read_to > 0
                && c.stamp.dev == post_stamp.dev
                && c.stamp.ino == post_stamp.ino
                && post_stamp.len >= c.read_to
                && (post_stamp.len > c.read_to || post_stamp == c.stamp)
                && read_setters_probes(&file, c.read_to)
                    .ok()
                    .is_some_and(|(h, t)| h == c.head_probe && t == c.tail_probe) =>
        {
            if post_stamp.len == c.read_to {
                return Ok(filter(&c.rows));
            }
            ((*c.rows).clone(), c.read_to)
        }
        _ => (BTreeMap::new(), 0),
    };

    if start_off > 0 {
        use std::io::{Seek as _, SeekFrom};
        file.seek(SeekFrom::Start(start_off))
            .map_err(|e| format!("the settings ledger {} did not seek ({e})", ledger.display()))?;
    }
    let mut read_to = start_off;
    let mut tail_unterminated: Option<String> = None;
    let mut lines = fleetd_infra::lines::Lines::new(&file, start_off);
    loop {
        match lines.next_line() {
            Ok(Some(line)) => {
                let text = String::from_utf8_lossy(line.bytes());
                let trimmed = text.trim();
                if line.terminated {
                    read_to = line.at.saturating_add(line.len);
                    fold_setter_line(&mut all, trimmed);
                } else if !trimmed.is_empty() {
                    tail_unterminated = Some(trimmed.to_owned());
                }
            }
            Ok(None) => break,
            Err(e) => return Err(format!("the settings ledger {} did not read to its end ({e})", ledger.display())),
        }
    }
    if meta.len() >= fleetd_infra::fs::COLD_FADVISE_BYTES && start_off == 0 {
        fleetd_infra::fs::fadvise_dontneed(&file);
    }
    if let Ok((head_probe, tail_probe)) = read_setters_probes(&file, read_to) {
        if let Ok(mut held) = setters_cache().lock() {
            fleetd_infra::filecache::hold_newest(&mut held, SETTERS_CACHE_MAX, CachedSetters {
                path: ledger.to_path_buf(),
                stamp: post_stamp,
                read_to,
                head_probe,
                tail_probe,
                rows: Arc::new(all.clone()),
            }, |a, b| a.path == b.path);
        }
    }
    if let Some(last) = tail_unterminated {
        fold_setter_line(&mut all, &last);
    }
    Ok(filter(&all))
}

/// The tokens a reason names, lowercase: runs of name characters, end punctuation trimmed.
fn tokens(why: &str) -> BTreeSet<String> {
    why.split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '@')))
        .map(|t| t.trim_matches(|c| matches!(c, '.' | '-' | '_')).to_lowercase())
        .filter(|t| !t.is_empty())
        .collect()
}

/// Whether `word` starts a word of `text` (both lowercase): "operator" in "an operator agent", not in "cooperator".
fn names_word(text: &str, word: &str) -> bool {
    text.match_indices(word).any(|(i, _)| text[..i].chars().next_back().is_none_or(|c| !c.is_ascii_alphanumeric()))
}

/// The review of every off-word in `overrides` (the raw override map; its `--until` doses are resolved at `now`)
/// against the ledger rows that wrote them, the estate's seats and the user manager's units. `units` is called at most
/// once, and only when a reason names a unit or a mechanism.
pub fn review(
    overrides: &Map<String, Value>,
    set_by: &BTreeMap<(String, String), SetBy>,
    estate: &Estate,
    units: &dyn Fn() -> Units,
    review: &Review,
    now: f64,
) -> Vec<Exemption> {
    let effective = until_view(overrides, now);
    let doses = overrides.get(RECORDS).and_then(Value::as_object);
    let census: OnceCell<Units> = OnceCell::new();
    let live_unit = |name: &str| -> Result<Option<String>, String> {
        let units = census.get_or_init(units).as_ref().map_err(Clone::clone)?;
        Ok(match units.get(name) {
            None => Some("the user manager holds no such unit".to_owned()),
            Some((_, active, _)) if !LIVE_UNIT.contains(&active.as_str()) => Some(format!("it is {active}")),
            Some(_) => None,
        })
    };
    let mut out = Vec::new();
    for (key, word, off) in off_words(&effective, estate) {
        let set = set_by.get(&(key.clone(), word.clone())).cloned();
        let dose = doses
            .and_then(|d| d.get(&key))
            .and_then(|r| r.get("until"))
            .and_then(|u| u.as_f64().or_else(|| u.as_str().and_then(parse_until_str)))
            .filter(|u| *u > now)
            .and_then(format_until_iso);
        let mut ex = Exemption { key, word, seat: off.seat.clone(), until: dose.or(off.until.clone()), set, reds: Vec::new(), notes: Vec::new() };
        // (a) the seat the word names.
        if let Some(gone) = estate.standing(&off.seat).gone_phrase(&off.seat) {
            ex.reds.push(format!("{gone}: the word binds no live seat"));
        }
        // (b) what its reason rests on.
        if let Some(set) = &ex.set {
            let why = set.why.to_lowercase();
            for tok in tokens(&why) {
                if UNIT_SUFFIXES.iter().any(|s| tok.ends_with(s)) {
                    match live_unit(&tok) {
                        Ok(Some(dead)) => ex.reds.push(format!("its reason rests on {tok}, and {dead}")),
                        Ok(None) => {}
                        Err(unread) => ex.notes.push(format!("whether {tok} runs is UNKNOWN ({unread})")),
                    }
                } else if !tok.eq_ignore_ascii_case(&off.seat) && estate.knows(&tok) {
                    if let Some(gone) = estate.standing(&tok).gone_phrase(&tok) {
                        ex.reds.push(format!("its reason rests on {gone}"));
                    }
                }
            }
            for mech in review.mechanisms.iter().filter(|m| names_word(&why, m)) {
                let seat = estate.standing_seats().any(|s| s.contains(mech.as_str()));
                let unit = census.get_or_init(units).as_ref().map(|u| {
                    u.iter().any(|(n, (_, active, _))| n.to_lowercase().contains(mech.as_str()) && LIVE_UNIT.contains(&active.as_str()))
                });
                match (seat, unit) {
                    (true, _) | (_, Ok(true)) => {}
                    (false, Ok(false)) => ex.reds.push(format!(
                        "its reason rests on an {mech}, and no running user unit or recorded seat carries that name"
                    )),
                    (false, Err(unread)) => ex.notes.push(format!("whether an {mech} runs is UNKNOWN ({unread})")),
                }
            }
        }
        // (c) its end, or its age.
        match (&ex.until, &ex.set) {
            (Some(u), _) => {
                if until_instant(u, &review.zone).is_some_and(|end| end <= now) {
                    ex.notes.push(format!("its own end {u} has passed, so the word binds nothing; take it out"));
                }
            }
            (None, None) => ex.reds.push("no ledger row says who wrote it or why (fleet settings history KEY)".to_owned()),
            (None, Some(set)) => match set.at {
                Some(at) if (now - at) / DAY_S > review.days => ex.reds.push(format!(
                    "no --until, written {:.0} d ago, past seats.exemption_review_days ({} d)",
                    (now - at) / DAY_S,
                    review.days
                )),
                Some(_) => {}
                None => ex.reds.push(format!("its ledger row's time {:?} does not read, so its age is unknown", set.ts)),
            },
        }
        out.push(ex);
    }
    out
}

/// The review over the estate under `global`: its override file and its settings ledger, the register's names
/// (`recorded`, the caller's read) and the user manager's units. Nothing is written.
pub fn read_estate(
    global: &Path,
    recorded: impl IntoIterator<Item = String>,
    rules: &Review,
    units: &dyn Fn() -> Units,
    now: f64,
) -> Result<Reading, String> {
    let path = global.join(OVERRIDES);
    let overrides = match fleetd_infra::fs::read_regular(&path) {
        Ok(raw) => match serde_json::from_slice::<Value>(&raw) {
            Ok(Value::Object(map)) => map,
            Ok(_) => return Err(format!("{} is not a JSON object", path.display())),
            Err(e) => return Err(format!("{} is not JSON ({e})", path.display())),
        },
        Err(e) if e.kind() == ErrorKind::NotFound => Map::new(),
        Err(e) => return Err(format!("{} did not read ({e})", path.display())),
    };
    let estate = Estate::read(global, recorded)?;
    let (ended, dated): (Vec<Ended>, Vec<Ended>) = ended_words(&overrides, &estate, &rules.zone)
        .into_iter()
        .filter(|(.., at, _)| *at > now - rules.lookback_days * DAY_S && *at <= now + rules.notice_h * 3600.0)
        .partition(|(.., seat)| *seat);
    let mut keys: BTreeSet<String> = off_words(&until_view(&overrides, now), &estate).into_iter().map(|(k, _, _)| k).collect();
    keys.extend(ended.iter().chain(&dated).map(|(k, ..)| k.clone()));
    if keys.is_empty() {
        return Ok(Reading::default());
    }
    let set_by = setters(&global.join(LEDGER), &keys)?;
    Ok(Reading {
        exemptions: review(&overrides, &set_by, &estate, units, rules, now),
        timed: timed(ended, &set_by, &rules.zone, now),
        dated: timed(dated, &set_by, &rules.zone, now),
    })
}

#[cfg(all(test, target_os = "linux"))]
mod setters_incremental_tests {
    use super::*;
    use std::io::Write as _;

    /// danger: stuck: exemptions::setters re-reads the entire 10+ MB settings-changes.jsonl from byte 0 on every append, burning capacity-board read rate
    #[test]
    fn setters_appends_incrementally_without_rereading_whole_ledger() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("g5-exemptions-inc-{}-{nanos}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ledger = dir.join(LEDGER);
        let pad = "x".repeat(400);
        {
            let mut f = std::fs::File::create(&ledger).unwrap();
            for i in 0..700 {
                let row = json!({
                    "ts": "2026-12-20T00:00:00Z", "op": "set", "key": "other.words",
                    "change": [[], [format!("w{i}=off")]], "who": "tester", "why": pad,
                });
                writeln!(f, "{row}").unwrap();
            }
            let row = json!({
                "ts": "2026-12-21T00:00:00Z", "op": "set", "key": "stopguard.off",
                "change": [[], ["seat-a=off"]], "who": "tester", "why": "initial reason",
            });
            writeln!(f, "{row}").unwrap();
        }
        let file_len = std::fs::metadata(&ledger).unwrap().len();
        assert!(file_len > 300_000, "fixture must exceed 300 KiB (got {file_len})");
        let _clock = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(5));
        let keys = BTreeSet::from(["stopguard.off".to_owned()]);

        let first = setters(&ledger, &keys).unwrap();
        assert_eq!(first.get(&("stopguard.off".into(), "seat-a=off".into())).map(|s| s.why.as_str()), Some("initial reason"));

        // Append one new row and verify incremental tail read (< 16 KiB vs > 300 KiB full reread).
        {
            let mut opts = std::fs::OpenOptions::new();
            opts.append(true);
            let mut f = fleetd_infra::fs::open_no_follow(&ledger, &mut opts, false).unwrap();
            let row = json!({
                "ts": "2026-12-22T00:00:00Z", "op": "set", "key": "stopguard.off",
                "change": [["seat-a=off"], ["seat-a=off", "seat-b=off"]], "who": "tester", "why": "appended reason",
            });
            writeln!(f, "{row}").unwrap();
        }
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let second = setters(&ledger, &keys).unwrap();
        let delta = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert_eq!(second.get(&("stopguard.off".into(), "seat-b=off".into())).map(|s| s.why.as_str()), Some("appended reason"));

        // Truncate/rewrite must reset and reflect removed words.
        std::fs::write(&ledger, format!("{}\n", json!({
            "ts": "2026-12-23T00:00:00Z", "op": "set", "key": "stopguard.off",
            "change": [[], ["seat-c=off"]], "who": "tester", "why": "rewritten",
        }))).unwrap();
        let third = setters(&ledger, &keys).unwrap();
        assert!(!third.contains_key(&("stopguard.off".into(), "seat-a=off".into())));
        assert_eq!(third.get(&("stopguard.off".into(), "seat-c=off".into())).map(|s| s.why.as_str()), Some("rewritten"));

        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            delta < 16 * 1024,
            "append to {file_len}-byte ledger read {delta} B (expected < 16 KiB incremental tail read)"
        );
    }
}
