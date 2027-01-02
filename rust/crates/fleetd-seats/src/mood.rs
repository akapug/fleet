
use fleetd_infra::filecache::FileStamp;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use fleetd_infra::duty::{CliAnswer, Roster};
use fleetd_infra::fs::{chain, lock_refusal, replace_atomic, ReplaceOptions};
use fleetd_infra::pyjson::{self, PyJson};
use fleetd_infra::time::UtcTimestamp;
use serde_json::{json, Map, Value};

pub const USAGE: &str = "usage: fleet seat mood [SEAT] [--json] [--all]\n       fleet seat mood set <word> [--rating 1-5] [--why \"...\"] [--win \"...\"] [--blocker \"...\"] [--lane NAME]\n                          [--axis <axis>=<1-100> --evidence <axis>=\"<one line>\"]...\n       fleet seat mood kudos <seat> <sticker> [--for <task/N|sha|row>] [--why \"...\"]\n       fleet seat mood rank [--days N] [--json]";

/// Shipped happy mood words (`mood.happy_words`).
pub const HAPPY_WORDS_DEFAULT: &[&str] = &[
    "happy", "great", "good", "glad", "fine", "ok", "okay", "smooth", "flowing", "satisfied",
    "relieved", "productive", "content",
];

/// Shipped unhappy mood words.
pub const UNHAPPY_WORDS_DEFAULT: &[&str] = &[
    "stuck", "blocked", "frustrated", "walled", "annoyed", "angry", "lost", "confused", "unhappy",
    "sad", "tired", "chagrined",
];

/// level -> (word, face): the page's drawing, not policy (`mood.LEVELS`, `NO_READING`). The console's Home tile and Seats
/// column draw the same faces (fleetd-console roster.rs `mood_rollup`).
pub const LEVELS: [(i64, &str, &str); 5] = [
    (5, "happy", "\u{1F604}"),
    (4, "content", "\u{1F642}"),
    (3, "so-so", "\u{1F610}"),
    (2, "unhappy", "\u{1F641}"),
    (1, "very unhappy", "\u{1F623}"),
];

/// level -> its word, [`LEVELS`] with the face dropped: the one table a reader that draws no glyph counts and words by.
pub const LEVEL_PAIRS: [(i64, &str); 5] = [(LEVELS[0].0, LEVELS[0].1), (LEVELS[1].0, LEVELS[1].1), (LEVELS[2].0, LEVELS[2].1), (LEVELS[3].0, LEVELS[3].1), (LEVELS[4].0, LEVELS[4].1)];

const NO_READING: (&str, &str) = ("no reading", "\u{2754}");
const DID_NOT_READ: (&str, &str) = ("did not read", "\u{2754}");
const WORD_MAX: usize = 24;
const LINE_MAX: usize = 200;
const KUDOS_KIND: &str = "kudos";
const LIMIT_KIND: &str = "limit";
/// A `--blocker` that says there is none: recorded as none, so it pages nobody.
const NO_BLOCKER: [&str; 5] = ["none", "no", "nothing", "n/a", "-"];
const NO_BLOCKER_OPENS: [&str; 4] = ["nothing blocking", "nothing is blocking", "no blocker", "no blockers"];
/// One seat file read whole, and one history file (the live one or its `.1` roll), as the hooks' reader bounds them.
const SEAT_FILE_MAX: u64 = 1 << 20;
const HISTORY_MAX: u64 = 32 << 20;
/// The most `mood.ledger_roll_bytes` takes, whatever the catalog allows: a ledger rolls once it is past the setting, so
/// it grows past it by one row at most, and a seat file's worth of room keeps that row under HISTORY_MAX, the bound this
/// verb's readers and the hooks' reader read a history file whole within.
const ROLL_MAX: u64 = HISTORY_MAX - SEAT_FILE_MAX;
const MOOD_HISTORY_CACHE_MAX: usize = 16;
const LOCK_POLL: Duration = Duration::from_millis(5);
const SCORECARD: &str = "fleet seat mood scorecard: not in 0.1 as its own verb; `fleet seat mood` reads every seat's face and `fleet seat mood rank` the causes their blockers name";

/// The `mood.*` settings this verb reads, each at the shipped catalog's default (fleetd/defaults.d/mood.json) when the
/// flat settings hold no value in its range.
pub struct Knobs {
    pub enabled: bool,
    pub fresh_s: f64,
    pub lock_wait: Duration,
    pub roll_bytes: u64,
    pub happy: Vec<String>,
    pub unhappy: Vec<String>,
    pub measured_levels: BTreeMap<String, i64>,
    pub axes: Vec<String>,
    pub stickers: Vec<String>,
}

/// Seconds a seat's mood check-in counts as fresh in fleet's count (one day).
pub const FRESH_S: f64 = 86_400.0;
/// Lock wait timeout in milliseconds for mood ledger writes.
const MOOD_LOCK_WAIT_MS: u64 = 1000;
/// Catalog of kudos stickers accepted by `fleet seat mood kudos`.
const STICKERS_DEFAULT: [&str; 4] = ["gold-star", "rocket", "fixed-the-door", "generalized"];

impl Knobs {
    pub fn read(settings: &Map<String, Value>) -> Knobs {
        let words = |key: &str, default: &[&str]| match settings.get(key).and_then(Value::as_array) {
            Some(items) if items.iter().all(Value::is_string) => items.iter().filter_map(Value::as_str).map(str::to_owned).collect(),
            _ => default.iter().map(|s| (*s).to_owned()).collect::<Vec<String>>(),
        };
        Knobs {
            enabled: settings.get("alive.mood") != Some(&Value::Bool(false)),
            fresh_s: FRESH_S,
            lock_wait: Duration::from_millis(MOOD_LOCK_WAIT_MS),
            roll_bytes: 262_144_u64.min(ROLL_MAX),
            happy: HAPPY_WORDS_DEFAULT.iter().map(|s| (*s).to_owned()).collect(),
            unhappy: UNHAPPY_WORDS_DEFAULT.iter().map(|s| (*s).to_owned()).collect(),
            measured_levels: crate::moodsub::default_measured_levels(),
            axes: words("mood.axes", &["landing", "hooks", "guards", "delegation", "release", "test-speed", "owner-surface", "seat-health", "ledger-reads", "review", "agent-chat", "goal-loop"]),
            stickers: STICKERS_DEFAULT.iter().map(|s| (*s).to_owned()).collect(),
        }
    }
}

/// What one call hands the verb: where the files are, who called, what the register holds and who the front knows.
pub struct Ctx<'a> {
    pub state_dir: PathBuf,
    pub knobs: Knobs,
    pub caller: Option<&'a str>,
    /// Every registered seat with its record's `project`, or why the register did not read.
    pub seats: &'a dyn Fn() -> Result<Vec<(String, Value)>, String>,
    /// The registered seats that have left the list ([`crate::home::left`]), or why their states did not read.
    pub left: &'a dyn Fn() -> Result<BTreeSet<String>, String>,
    pub roster: &'a dyn Roster,
    /// The caller's longest jobs since a time: `(id, seconds, node)` (crate::seatwords::longest_seat_jobs).
    pub longest_jobs: &'a dyn Fn(&str, f64) -> Option<Vec<(String, f64, String)>>,
    pub now: f64,
}

/// `fleet seat mood ...`: the words after `mood`.
pub fn verb(ctx: &Ctx<'_>, args: &[String]) -> CliAnswer {
    if !ctx.knobs.enabled {
        return json_answer(&json!({"status": "disabled", "toggle": "mood"}));
    }
    if asks_help(args) {
        return usage();
    }
    match args.first().map(String::as_str) {
        Some("scorecard") => CliAnswer::refuse(2, SCORECARD.into()),
        Some("rank") => rank_verb(ctx, &args[1..]),
        Some("kudos") => kudos_verb(ctx, &args[1..]),
        Some("set") => set_verb(ctx, args),
        _ => rollup_verb(ctx, args),
    }
}

fn usage() -> CliAnswer {
    CliAnswer { lines: Vec::new(), notes: USAGE.split('\n').map(str::to_owned).collect(), rc: 2 }
}

fn asks_help(words: &[String]) -> bool {
    words.iter().take_while(|w| w.as_str() != "--").any(|w| w == "--help" || w == "-h")
}

fn json_answer(value: &Value) -> CliAnswer {
    CliAnswer::out(0, pyjson::dumps_value(value, Some(2), true).split('\n').map(str::to_owned).collect())
}

enum Parsed {
    Ok(Vec<String>, BTreeMap<String, String>, BTreeSet<String>),
    Usage,
    Unknown(String),
}

fn parse(args: &[String], valued: &[&str], flags: &[&str]) -> Parsed {
    let (mut out, mut values, mut seen) = (Vec::new(), BTreeMap::new(), BTreeSet::new());
    let mut i = 0;
    while i < args.len() {
        let word = args[i].as_str();
        if word == "--help" || word == "-h" {
            return Parsed::Usage;
        }
        if valued.contains(&word) {
            if i + 1 >= args.len() || values.contains_key(word) {
                return Parsed::Usage;
            }
            values.insert(word.to_owned(), args[i + 1].clone());
            i += 2;
        } else if flags.contains(&word) {
            seen.insert(word.to_owned());
            i += 1;
        } else if word.starts_with("--") {
            return if asks_help(&args[i..]) { Parsed::Usage } else { Parsed::Unknown(word.to_owned()) };
        } else {
            out.push(word.to_owned());
            i += 1;
        }
    }
    Parsed::Ok(out, values, seen)
}

fn unknown(flag: &str) -> CliAnswer {
    CliAnswer::refuse(2, format!("fleet seat mood: {flag} is not a flag it takes"))
}


fn is_word(w: &str) -> bool {
    let b = w.as_bytes();
    !b.is_empty() && b.len() <= WORD_MAX && b[0].is_ascii_lowercase() && b.iter().all(|c| c.is_ascii_lowercase() || *c == b'-')
}

fn token(s: &str, extra: &[u8]) -> bool {
    let b = s.as_bytes();
    !b.is_empty() && b.len() <= 64 && b[0].is_ascii_alphanumeric() && b.iter().all(|c| c.is_ascii_alphanumeric() || extra.contains(c))
}

/// `mood._file`'s key: the seat lowercased when it is a seat token. The seat-tools files (crate::toolmix) key by it too.
pub fn seat_key(seat: &str) -> Option<String> {
    let key = seat.to_lowercase();
    token(&key, b"._-").then_some(key)
}

fn is_lane(lane: &str) -> bool {
    token(lane, b"._/-")
}

/// No character of Unicode categories Cc, Cf, Zl or Zp (`mood._one_line`).
fn one_line_char(c: char) -> bool {
    let n = c as u32;
    !(c.is_control()
        || matches!(n, 0x2028 | 0x2029 | 0x00AD | 0x061C | 0x06DD | 0x070F | 0x08E2 | 0x180E | 0xFEFF | 0x110BD | 0x110CD | 0xE0001)
        || (0x0600..=0x0605).contains(&n)
        || (0x0890..=0x0891).contains(&n)
        || (0x200B..=0x200F).contains(&n)
        || (0x202A..=0x202E).contains(&n)
        || (0x2060..=0x2064).contains(&n)
        || (0x2066..=0x206F).contains(&n)
        || (0xFFF9..=0xFFFB).contains(&n)
        || (0x13430..=0x1343F).contains(&n)
        || (0x1BCA0..=0x1BCA3).contains(&n)
        || (0x1D173..=0x1D17A).contains(&n)
        || (0xE0020..=0xE007F).contains(&n))
}

fn one_line(text: &str) -> bool {
    text.chars().all(one_line_char)
}

/// `mood._line`: one printable line, its whitespace runs folded to one space.
fn line(value: Option<&str>, flag: &str) -> Result<Option<String>, String> {
    let Some(raw) = value else { return Ok(None) };
    let text = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.is_empty() || text.chars().count() > LINE_MAX || !one_line(raw) {
        return Err(format!("{flag} is one printable line of {LINE_MAX} characters or fewer"));
    }
    Ok(Some(text))
}

struct Fields {
    word: String,
    why: Option<String>,
    rating: Option<i64>,
    blocker: Option<String>,
    win: Option<String>,
    lane: Option<String>,
    kind: Option<String>,
    axes: BTreeMap<String, (i64, String)>,
}

/// `mood.check`.
fn check(word: &str, rating: Option<&str>, why: Option<&str>, win: Option<&str>) -> Result<Fields, String> {
    let w = word.trim().to_lowercase();
    if !is_word(&w) {
        return Err(format!("the mood is ONE word of {WORD_MAX} letters or fewer (a-z and hyphens), e.g. happy, flowing, fine, grinding, stuck, frustrated"));
    }
    let rating = match rating {
        None => None,
        Some(r) => match r.parse::<i64>() {
            Ok(n) if r.len() == 1 && (1..=5).contains(&n) => Some(n),
            _ => return Err("--rating is a whole number from 1 to 5 (5 is happy, 1 very unhappy)".into()),
        },
    };
    Ok(Fields { word: w, why: line(why, "--why")?, rating, blocker: None, win: line(win, "--win")?, lane: None, kind: None, axes: BTreeMap::new() })
}

/// `mood._PAIR`: `name = value`, the name before the first `=` (non-empty), the value's leading space dropped.
fn pair(spec: &str) -> Option<(&str, &str)> {
    let (name, value) = spec.split_once('=')?;
    (!name.is_empty()).then(|| (name, value.trim_start()))
}

/// `mood.check_axes`: every rating carries its evidence and every evidence its rating.
fn check_axes(axis_specs: &[String], evidence_specs: &[String], slugs: &[String]) -> Result<BTreeMap<String, (i64, String)>, String> {
    let axis = |name: &str| {
        let word = name.trim().to_lowercase().split_whitespace().collect::<Vec<_>>().join("-");
        slugs.contains(&word).then_some(word)
    };
    let (mut ratings, mut evidence) = (BTreeMap::new(), BTreeMap::new());
    for spec in axis_specs {
        let Some((slug, raw)) = pair(spec).and_then(|(name, raw)| axis(name).map(|slug| (slug, raw.trim()))) else {
            return Err(format!("--axis is <axis>=<score>; the axes are: {}", slugs.join(", ")));
        };
        let score = raw.parse::<i64>().ok().filter(|n| (1..=3).contains(&raw.len()) && raw.bytes().all(|b| b.is_ascii_digit()) && (1..=100).contains(n));
        match score {
            Some(n) if !ratings.contains_key(&slug) => ratings.insert(slug, n),
            _ => return Err(format!("--axis {slug}=<score> is given once, a whole number from 1 to 100")),
        };
    }
    for spec in evidence_specs {
        let slug = pair(spec).and_then(|(name, value)| axis(name).map(|slug| (slug, value)));
        let Some((slug, value)) = slug.filter(|(slug, _)| !evidence.contains_key(slug)) else {
            return Err("--evidence is <axis>=<one line>, once per axis, keyed to an --axis rating on the same command".into());
        };
        match line(Some(value), "--evidence")? {
            Some(text) => evidence.insert(slug, text),
            None => return Err("--evidence is one printable line".into()),
        };
    }
    let (r, e): (BTreeSet<&String>, BTreeSet<&String>) = (ratings.keys().collect(), evidence.keys().collect());
    if r != e {
        let odd: Vec<&str> = r.symmetric_difference(&e).map(|s| s.as_str()).collect();
        return Err(format!("every --axis rating carries its --evidence line, and every --evidence line its rating (axes: {})", odd.join(", ")));
    }
    Ok(ratings.into_iter().map(|(slug, n)| { let ev = evidence.remove(&slug).unwrap_or_default(); (slug, (n, ev)) }).collect())
}

// ---- set ----

fn set_verb(ctx: &Ctx<'_>, args: &[String]) -> CliAnswer {
    let (mut rest, mut axis_specs, mut evidence_specs) = (Vec::new(), Vec::new(), Vec::new());
    let mut i = 0;
    while i + 1 < args.len() {
        let word = &args[i + 1];
        let (name, value) = match word.split_once('=') { Some((n, v)) => (n, Some(v)), None => (word.as_str(), None) };
        if name == "--axis" || name == "--evidence" {
            let into = if name == "--axis" { &mut axis_specs } else { &mut evidence_specs };
            if let Some(value) = value {
                into.push(value.to_owned());
                i += 1;
                continue;
            }
            if i + 2 >= args.len() {
                return usage();
            }
            into.push(args[i + 2].clone());
            i += 2;
            continue;
        }
        match value {
            Some(value) if ["--rating", "--why", "--win", "--blocker", "--lane"].contains(&name) => rest.extend([name.to_owned(), value.to_owned()]),
            _ => rest.push(word.clone()),
        }
        i += 1;
    }
    let (words, values) = match parse(&rest, &["--rating", "--why", "--win", "--blocker", "--lane"], &[]) {
        Parsed::Ok(words, values, _) if words.len() == 1 => (words, values),
        Parsed::Unknown(flag) => return unknown(&flag),
        _ => return usage(),
    };
    let get = |k: &str| values.get(k).map(String::as_str);
    let checked = check(&words[0], get("--rating"), get("--why"), get("--win")).and_then(|mut fields| {
        fields.blocker = line(get("--blocker").filter(|b| !b.is_empty()), "--blocker")?.filter(|b| !says_no_blocker(b));
        fields.axes = check_axes(&axis_specs, &evidence_specs, &ctx.knobs.axes)?;
        match get("--lane") {
            Some(lane) if !is_lane(lane) => Err("--lane is one token of 64 characters or fewer (letters, digits, . _ / -)".to_owned()),
            lane => { fields.lane = lane.map(str::to_owned); Ok(fields) }
        }
    });
    let mut fields = match checked {
        Ok(fields) => fields,
        Err(why) => return CliAnswer::refuse(2, format!("fleet seat mood: {why}")),
    };
    let Some(seat) = ctx.caller.filter(|s| !s.is_empty()) else {
        return CliAnswer::refuse(1, "fleet seat mood: not recorded: this call names no seat".into());
    };
    if let Some(blocker) = &mut fields.blocker {
        name_the_jobs(blocker, || (ctx.longest_jobs)(seat, ctx.now - SLOW_JOB_LOOKBACK_S));
    }
    let why = match record(&ctx.state_dir, seat, &fields, &ctx.knobs, ctx.now) {
        Ok(why) => why,
        Err(why) => return CliAnswer::refuse(1, format!("fleet seat mood: not recorded: {why}")),
    };
    let report = Report { word: fields.word.clone(), at: json!(ctx.now), rating: fields.rating, why: None, blocker: None, win: None, lane: None, kind: None };
    let (word, face) = face(level(Some(&report), &ctx.knobs));
    let lane = fields.lane.as_deref().map(|l| format!(" lane {l}")).unwrap_or_default();
    let said = if fields.word != word { format!(" ({})", fields.word) } else { String::new() };
    let mut lines = vec![format!("{face} {seat}{lane}: {word}{said}")];
    if let Some(blocker) = &fields.blocker {
        lines.push(format!("  blocker: {blocker}"));
    }
    if !fields.axes.is_empty() {
        lines.push(format!("  axes: {}", fields.axes.iter().map(|(slug, (n, _))| format!("{slug}={n}")).collect::<Vec<_>>().join(", ")));
    }
    CliAnswer { lines, notes: why.map(|w| vec![format!("fleet seat mood: {w}")]).unwrap_or_default(), rc: 0 }
}

/// How far back a complaint of a slow build looks for the job it means.
const SLOW_JOB_LOOKBACK_S: f64 = 7200.0;

const SLOW_JOB_MIN_S: f64 = 120.0;

/// A `pain:slow-build` blocker that names no job gets the seat's longest ones of the last two hours, as many as the line holds.
fn name_the_jobs(blocker: &mut String, jobs: impl FnOnce() -> Option<Vec<(String, f64, String)>>) {
    if !pains_of(blocker).iter().any(|p| p == "slow-build") || blocker.contains("job_") {
        return;
    }
    // Jobs that did not read prove nothing: the words stay as they were said.
    let Some(jobs) = jobs() else { return };
    let mut held = false;
    for (id, secs, node) in jobs {
        if secs < SLOW_JOB_MIN_S {
            continue;
        }
        let one = format!("{}{id} {:.0} min on {node}", if held { ", " } else { " (fab: " }, secs / 60.0);
        if blocker.chars().count() + one.chars().count() + 1 > LINE_MAX {
            break;
        }
        blocker.push_str(&one);
        held = true;
    }
    if held {
        blocker.push(')');
    } else {
        // The tag goes, the words stay: a tag rings the keeper of slow builds, and here is none.
        let words = |w: &str| if w.to_ascii_lowercase().contains("pain:slow-build") { "slow build".to_owned() } else { w.to_owned() };
        *blocker = blocker.split_whitespace().map(words).collect::<Vec<_>>().join(" ");
        // Keep the line's length limit: the fallback is added only while it fits, as the job names above do.
        let none = " (fab: no job of yours over 2 min in the last 2 h)";
        if blocker.chars().count() + none.chars().count() <= LINE_MAX {
            blocker.push_str(none);
        }
    }
}

fn mood_dir(state_dir: &Path) -> PathBuf {
    state_dir.join("seat-mood")
}

fn ledger_path(state_dir: &Path) -> PathBuf {
    state_dir.join("seat-mood.jsonl")
}

fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

fn epoch_ts(now: f64) -> String {
    UtcTimestamp::from_unix_parts(now.floor() as i64, 0).map(UtcTimestamp::format_utc_seconds).unwrap_or_default()
}

fn event_id() -> String {
    fleetd_infra::crypto::random_bytes::<8>().map(|b| fleetd_infra::crypto::hex_encode(&b)).unwrap_or_default()
}

/// `mood.record`: the seat's latest file (not for a lane's check-in) under `<key>.checkin`'s lock, then the history row.
/// -> a note when the seat's latest file was written but its history row did not land, or why nothing was recorded: a
/// lane's check-in lives only in the history, so its row not landing records nothing.
fn record(state_dir: &Path, seat: &str, f: &Fields, knobs: &Knobs, now: f64) -> Result<Option<String>, String> {
    let key = seat_key(seat).ok_or_else(|| format!("'{seat}' cannot name a mood file"))?;
    let opt = |v: &Option<String>| v.as_deref().map(PyJson::str).unwrap_or(PyJson::Null);
    let mut row = PyJson::obj([
        ("seat", PyJson::str(seat)),
        ("at", PyJson::Float(now)),
        ("word", PyJson::str(&f.word)),
        ("why", opt(&f.why)),
        ("rating", f.rating.map(PyJson::int).unwrap_or(PyJson::Null)),
        ("blocker", opt(&f.blocker)),
        ("win", opt(&f.win)),
    ]);
    if let Some(lane) = f.lane.as_deref().filter(|l| !l.is_empty()) {
        row.set("lane", PyJson::str(lane));
    }
    if let Some(kind) = f.kind.as_deref().filter(|k| !k.is_empty()) {
        row.set("kind", PyJson::str(kind));
    }
    if !f.axes.is_empty() {
        let axes = f.axes.iter().map(|(slug, (n, ev))| (slug.clone(), PyJson::obj([("score", PyJson::int(*n)), ("evidence", PyJson::str(ev))]))).collect();
        row.set("axes", PyJson::Object(axes));
    }
    let dir = mood_dir(state_dir);
    let written = |e: &dyn std::fmt::Display| format!("the seat's mood file could not be written: {e}");
    fleetd_infra::fs::create_private_dirs(&dir).map_err(|e| written(&e))?;
    let lock_deadline = Instant::now()
        .checked_add(knobs.lock_wait.min(Duration::from_secs(86_400)))
        .unwrap_or_else(Instant::now);
    let checkin = dir.join(format!("{key}.checkin"));
    let _held = chain::lock(&checkin, lock_deadline, LOCK_POLL).map_err(|e| {
        lock_refusal(&sibling(&checkin, ".lock"), &e, "the seat's check-in lock is held by another writer; retry the check-in")
    })?;
    if f.lane.as_deref().is_none_or(str::is_empty) {
        let text = pyjson::dumps_indented_utf8(&row, 2) + "\n";
        replace_atomic(&dir.join(format!("{key}.json")), text.as_bytes(), ReplaceOptions { mode: 0o644 }).map_err(|e| written(&e))?;
    }
    if let PyJson::Object(pairs) = &mut row {
        pairs.retain(|(k, _)| k != "at");
    }
    row.set("id", PyJson::str(&event_id()));
    row.set("ts", PyJson::str(&epoch_ts(now)));
    match append(&ledger_path(state_dir), &row, knobs) {
        Ok(()) => Ok(None),
        Err(why) if f.lane.as_deref().is_some_and(|l| !l.is_empty()) => Err(format!("the lane's check-in lives only in the history, and its row did not land: {why}")),
        Err(why) => Ok(Some(format!("recorded as the seat's latest, but the history row did not land: {why}"))),
    }
}

pub fn record_blocker(state_dir: &Path, seat: &str, blocker: &str, knobs: &Knobs, now: f64) -> Result<(), String> {
    if !knobs.enabled {
        return Ok(());
    }
    let clean: String = blocker.chars().map(|c| if one_line_char(c) && !c.is_whitespace() { c } else { ' ' }).collect();
    let folded = clean.split_whitespace().collect::<Vec<_>>().join(" ");
    let clipped: String = folded.chars().take(LINE_MAX).collect();
    let blocker = line(Some(clipped.trim_end()), "blocker")?.ok_or_else(|| "the blocker names no words".to_owned())?;
    let fields = Fields {
        word: "stuck".to_owned(),
        why: None,
        rating: None,
        blocker: Some(blocker),
        win: None,
        lane: None,
        kind: Some(LIMIT_KIND.to_owned()),
        axes: BTreeMap::new(),
    };
    record(state_dir, seat, &fields, knobs, now).map(|_| ())
}

/// `mood._append`: under the ledger's lock, roll it (and its chain) to `.1` past `mood.ledger_roll_bytes`, then append the
/// row and seal it. Err: why the row is not known to have landed. Only the ledger itself rolls, never what a link at its
/// path points to (the append refuses a link as well).
fn append(dest: &Path, row: &PyJson, knobs: &Knobs) -> Result<(), String> {
    let lock_deadline = Instant::now()
        .checked_add(knobs.lock_wait.min(Duration::from_secs(86_400)))
        .unwrap_or_else(Instant::now);
    let _held = chain::lock(dest, lock_deadline, LOCK_POLL)
        .map_err(|e| lock_refusal(&sibling(dest, ".lock"), &e, "the mood ledger's lock is held by another writer"))?;
    if std::fs::symlink_metadata(dest).is_ok_and(|m| m.is_file() && m.len() > knobs.roll_bytes) {
        let rolled = sibling(dest, ".1");
        if std::fs::rename(dest, &rolled).is_ok() {
            let _ = std::fs::rename(chain::chain_path(dest), chain::chain_path(&rolled));
        }
    }
    let line = pyjson::dumps_utf8(row) + "\n";
    chain::append_bytes(dest, &mut None, line.as_bytes()).map_err(|e| format!("the mood ledger did not take the row: {e}"))
}


/// One check-in as the readers see it; `at` keeps the number's spelling (an int from a `ts`, the float a file holds).
#[derive(Clone)]
struct Report {
    word: String,
    at: Value,
    rating: Option<i64>,
    why: Option<String>,
    blocker: Option<String>,
    win: Option<String>,
    lane: Option<String>,
    kind: Option<String>,
}

impl Report {
    fn at_f64(&self) -> f64 {
        self.at.as_f64().unwrap_or(0.0)
    }

    fn to_value(&self) -> Value {
        json!({"word": self.word, "at": self.at, "rating": self.rating, "why": self.why, "blocker": self.blocker, "win": self.win, "lane": self.lane})
    }
}

/// `mood._reading`: a check-in's fields, or None; a field of the wrong shape reads as absent.
fn reading(got: &Map<String, Value>, at: &Value, lane: Option<String>) -> Option<Report> {
    let word = got.get("word").and_then(Value::as_str).filter(|w| is_word(w))?;
    if !at.is_number() {
        return None;
    }
    let text = |key: &str| got.get(key).and_then(Value::as_str).filter(|s| !s.is_empty() && one_line(s)).map(|s| s.chars().take(LINE_MAX).collect::<String>());
    let kind = got.get("kind").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
    Some(Report {
        word: word.to_owned(),
        at: at.clone(),
        rating: got.get("rating").and_then(Value::as_i64).filter(|r| (1..=5).contains(r)),
        why: text("why"),
        blocker: text("blocker"),
        win: text("win"),
        lane,
        kind,
    })
}

fn read_json(path: &Path) -> Option<Value> {
    let bytes = fleetd_infra::filecache::read_bounded(path, SEAT_FILE_MAX).ok()?;
    fleetd_infra::json::decode::<Value>(&bytes).ok()
}

/// `pk.parse_ts_epoch` for the spelling the writers use (`YYYY-MM-DDTHH:MM:SS[Z]`): whole UTC seconds, or None.
fn ts_epoch(text: &str) -> Option<i64> {
    UtcTimestamp::parse_rfc3339(text).or_else(|| UtcTimestamp::parse_iso_utc(text)).map(|t| t.as_unix_f64().floor() as i64)
}

type HistoryKey = [Option<FileStamp>; 2];

struct CachedHistory {
    path: PathBuf,
    key: HistoryKey,
    rows: Arc<Vec<Map<String, Value>>>,
    why: Option<String>,
}

static HISTORY_CACHE: OnceLock<Mutex<Vec<CachedHistory>>> = OnceLock::new();

fn history_cache() -> &'static Mutex<Vec<CachedHistory>> {
    HISTORY_CACHE.get_or_init(|| {
        Mutex::new(Vec::new())
    })
}

/// The history's rows, the rolled `.1` before the live file, each whole JSON line that is an object; and why a file did
/// not read, when one did not. Backed by a racy-clean stat-keyed parsed cache over streaming `Lines` reads so steady-state
/// polls read zero disk bytes while cold or changed files over 32 MiB still stream unbounded.
pub(crate) fn history_rows(state_dir: &Path) -> (Arc<Vec<Map<String, Value>>>, Option<String>) {
    let live = ledger_path(state_dir);
    let paths = [sibling(&live, ".1"), live];
    let (pre_stamps, all_settled) = history_stamps(state_dir);
    if all_settled {
        if let Ok(mut held) = history_cache().lock() {
            if let Some(pos) = held.iter().position(|e| {
                e.path == state_dir && e.why.is_none() && e.key == pre_stamps
            }) {
                let rows = Arc::clone(&held[pos].rows);
                fleetd_infra::filecache::touch(&mut held, pos);
                return (rows, None);
            }
        }
    }
    let (mut rows, mut why) = (Vec::new(), None);
    let mut post_stamps: HistoryKey = [None, None];
    for (idx, path) in paths.iter().enumerate() {
        let file = match fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), true) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                why.get_or_insert_with(|| format!("{} did not read: {e}", path.display()));
                continue;
            }
        };
        let meta = match file.metadata() {
            Ok(m) if m.is_file() => m,
            Ok(_) => {
                why.get_or_insert_with(|| format!("{} did not read: not a regular file", path.display()));
                continue;
            }
            Err(e) => {
                why.get_or_insert_with(|| format!("{} did not read: {e}", path.display()));
                continue;
            }
        };
        let (stamp, _) = fleetd_infra::filecache::meta_stamp(&meta);
        post_stamps[idx] = Some(stamp);
        let read = fleetd_infra::lines::Lines::new(&file, 0).for_each(|line| {
            if !line.terminated || line.over_long {
                return;
            }
            if let Ok(Value::Object(row)) = fleetd_infra::json::decode::<Value>(line.raw()) {
                rows.push(row);
            }
        });
        if meta.len() >= fleetd_infra::fs::COLD_FADVISE_BYTES {
            fleetd_infra::fs::fadvise_dontneed(&file);
        }
        if let Err(e) = read {
            why.get_or_insert_with(|| format!("{} did not read: {e}", path.display()));
        }
    }
    let rows = Arc::new(rows);
    if why.is_none() && all_settled && post_stamps == pre_stamps {
        if let Ok(mut held) = history_cache().lock() {
            fleetd_infra::filecache::hold_newest(&mut held, MOOD_HISTORY_CACHE_MAX, CachedHistory {
                path: state_dir.to_path_buf(),
                key: post_stamps,
                rows: Arc::clone(&rows),
                why: None,
            }, |a, b| a.path == b.path);
        }
    }
    (rows, why)
}

type Checkins = BTreeMap<String, (Map<String, Value>, Value)>;

/// `mood.checkins`: each seat key's last check-in row by append order, with its time. A kudos row is no check-in.
fn checkins(rows: &[Map<String, Value>]) -> Checkins {
    let mut out = BTreeMap::new();
    for row in rows {
        let Some(seat) = row.get("seat").and_then(Value::as_str).filter(|_| !fleetd_infra::json::truthy_opt(row.get("kind"))) else { continue };
        let at = match row.get("ts") {
            Some(Value::String(ts)) => ts_epoch(ts).map(Value::from),
            _ => row.get("at").filter(|v| v.is_number()).cloned(),
        };
        if let Some(at) = at {
            out.insert(seat.to_lowercase(), (row.clone(), at));
        }
    }
    out
}

const MOOD_SEAT_CACHE_MAX: usize = 512;

struct CachedSeatReport {
    path: PathBuf,
    stamp: FileStamp,
    report: Report,
}

enum SeatReportRead {
    Read(Report),
    Absent,
    Failed(String),
}

static SEAT_REPORT_CACHE: OnceLock<Mutex<Vec<CachedSeatReport>>> = OnceLock::new();

fn seat_report_cache() -> &'static Mutex<Vec<CachedSeatReport>> {
    SEAT_REPORT_CACHE.get_or_init(|| {
        Mutex::new(Vec::new())
    })
}

fn evict_seat_report(path: &Path) {
    if let Ok(mut held) = seat_report_cache().lock() {
        held.retain(|e| e.path != path);
    }
}

fn read_seat_report(path: &Path) -> SeatReportRead {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return SeatReportRead::Absent,
        Err(e) => {
            evict_seat_report(path);
            return SeatReportRead::Failed(format!("{} did not read: {e}", path.display()));
        }
    };
    if !meta.file_type().is_file() {
        evict_seat_report(path);
        return SeatReportRead::Failed(format!("{} did not read: not a regular file", path.display()));
    }
    let (pre_stamp, settled) = fleetd_infra::filecache::meta_stamp(&meta);
    if settled {
        if let Ok(mut held) = seat_report_cache().lock() {
            if let Some(pos) = held.iter().position(|e| e.path == path && e.stamp == pre_stamp) {
                let rep = held[pos].report.clone();
                fleetd_infra::filecache::touch(&mut held, pos);
                return SeatReportRead::Read(rep);
            }
        }
    }
    let bytes = match fleetd_infra::filecache::read_bounded(path, SEAT_FILE_MAX) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return SeatReportRead::Absent,
        Err(e) => {
            evict_seat_report(path);
            return SeatReportRead::Failed(format!("{} did not read: {e}", path.display()));
        }
    };
    let rep = match fleetd_infra::json::decode::<Value>(&bytes) {
        Ok(Value::Object(got)) => match reading(&got, got.get("at").unwrap_or(&Value::Null), None) {
            Some(r) => r,
            None => {
                evict_seat_report(path);
                return SeatReportRead::Failed(format!("{} did not read: invalid check-in", path.display()));
            }
        },
        Ok(_) => {
            evict_seat_report(path);
            return SeatReportRead::Failed(format!("{} did not read: expected JSON object", path.display()));
        }
        Err(e) => {
            evict_seat_report(path);
            return SeatReportRead::Failed(format!("{} did not read: {e}", path.display()));
        }
    };
    if settled {
        if let Ok(after) = std::fs::symlink_metadata(path) {
            if after.file_type().is_file() && fleetd_infra::filecache::meta_stamp(&after).0 == pre_stamp {
                if let Ok(mut held) = seat_report_cache().lock() {
                    fleetd_infra::filecache::hold_newest(&mut held, MOOD_SEAT_CACHE_MAX, CachedSeatReport {
                        path: path.to_path_buf(),
                        stamp: pre_stamp,
                        report: rep.clone(),
                    }, |a, b| a.path == b.path);
                }
            }
        }
    }
    SeatReportRead::Read(rep)
}

type FoldedSeriesMap = BTreeMap<String, Vec<(f64, Report)>>;

struct CachedFoldedSeries {
    path: PathBuf,
    key: HistoryKey,
    by_seat: Arc<FoldedSeriesMap>,
}

static FOLDED_SERIES_CACHE: OnceLock<Mutex<Vec<CachedFoldedSeries>>> = OnceLock::new();

fn folded_series_cache() -> &'static Mutex<Vec<CachedFoldedSeries>> {
    FOLDED_SERIES_CACHE.get_or_init(|| {
        Mutex::new(Vec::new())
    })
}

fn history_stamps(state_dir: &Path) -> (HistoryKey, bool) {
    let live = ledger_path(state_dir);
    let paths = [sibling(&live, ".1"), live];
    let mut stamps: HistoryKey = [None, None];
    let mut all_settled = true;
    for (idx, path) in paths.iter().enumerate() {
        match std::fs::symlink_metadata(path) {
            Ok(meta) if meta.file_type().is_file() => {
                let (stamp, settled) = fleetd_infra::filecache::meta_stamp(&meta);
                stamps[idx] = Some(stamp);
                if !settled {
                    all_settled = false;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            _ => {
                all_settled = false;
            }
        }
    }
    (stamps, all_settled)
}

fn folded_series(state_dir: &Path) -> (Arc<FoldedSeriesMap>, Option<String>) {
    let (pre_stamps, all_settled) = history_stamps(state_dir);
    if all_settled {
        if let Ok(mut held) = folded_series_cache().lock() {
            if let Some(pos) = held.iter().position(|e| e.path == state_dir && e.key == pre_stamps) {
                let out = Arc::clone(&held[pos].by_seat);
                fleetd_infra::filecache::touch(&mut held, pos);
                return (out, None);
            }
        }
    }
    let (rows_read, why) = history_rows(state_dir);
    let mut by_seat: FoldedSeriesMap = BTreeMap::new();
    for row in rows_read.iter() {
        if fleetd_infra::json::truthy_opt(row.get("kind")) {
            continue;
        }
        let Some(key) = row.get("seat").and_then(Value::as_str).and_then(seat_key) else { continue };
        let at = match row.get("ts") {
            Some(Value::String(ts)) => ts_epoch(ts).map(|t| t as f64),
            _ => row.get("at").and_then(Value::as_f64),
        };
        let Some(at) = at else { continue };
        let lane = row.get("lane").and_then(Value::as_str).filter(|l| is_lane(l)).map(str::to_owned);
        let Some(rep) = reading(row, &json!(at), lane) else { continue };
        by_seat.entry(key).or_default().push((at, rep));
    }
    for list in by_seat.values_mut() {
        list.sort_by(|a, b| a.0.total_cmp(&b.0));
    }
    let by_seat = Arc::new(by_seat);
    if why.is_none() && all_settled && history_stamps(state_dir).0 == pre_stamps {
        if let Ok(mut held) = folded_series_cache().lock() {
            fleetd_infra::filecache::hold_newest(&mut held, MOOD_HISTORY_CACHE_MAX, CachedFoldedSeries {
                path: state_dir.to_path_buf(),
                key: pre_stamps,
                by_seat: Arc::clone(&by_seat),
            }, |a, b| a.path == b.path);
        }
    }
    (by_seat, why)
}

/// `mood.latest`: the seat's newest reading, lane or not. A lane's check-in leaves the seat's own file alone, so the
/// history's last row decides when it is a lane's and not older than the file. The second value names a failed read.
fn latest(state_dir: &Path, seat: &str, history: &Checkins) -> (Option<Report>, Option<String>) {
    let Some(key) = seat_key(seat) else { return (None, None) };
    let (own, unread) = match read_seat_report(&mood_dir(state_dir).join(format!("{key}.json"))) {
        SeatReportRead::Read(r) => (Some(r), None),
        SeatReportRead::Absent => (None, None),
        SeatReportRead::Failed(why) => (None, Some(why)),
    };
    if let Some((row, at)) = history.get(&key) {
        if let Some(lane) = row.get("lane").and_then(Value::as_str).filter(|l| is_lane(l)) {
            if own.as_ref().is_none_or(|own| at.as_f64().unwrap_or(0.0) >= own.at_f64().trunc()) {
                return (reading(row, at, Some(lane.to_owned())).or(own), unread);
            }
        }
    }
    (own, unread)
}

/// The word and the time of a seat's last check-in.
pub(crate) fn last_checkin(state_dir: &Path, seat: &str) -> Option<(String, f64)> {
    latest(state_dir, seat, &checkins(&history_rows(state_dir).0)).0.map(|r| { let at = r.at_f64(); (r.word, at) })
}

/// The capacity board's mood clause for each seat, over one read of the history: its newest reading's time ([`latest`]),
/// the asks mood-ask marked inside `[since, now]` (the `.asked` file's `asks`, the last 8 kept, each marked only once the
/// ask reached the seat), and how many of those the seat answered: a check-in of its own after the ask and before the
/// next one. Keyed by the seat as given; the second value names a history file that did not read.
pub fn ask_reads(state_dir: &Path, seats: &[String], since: f64, now: f64) -> (BTreeMap<String, Value>, Option<String>) {
    let (rows, mut why) = history_rows(state_dir);
    let history = checkins(&rows);
    let mut times: BTreeMap<String, Vec<f64>> = BTreeMap::new();
    for row in rows.iter().filter(|r| !fleetd_infra::json::truthy_opt(r.get("kind"))) {
        let Some(seat) = row.get("seat").and_then(Value::as_str) else { continue };
        let at = match row.get("ts") {
            Some(Value::String(ts)) => ts_epoch(ts).map(|t| t as f64),
            _ => row.get("at").and_then(Value::as_f64),
        };
        if let Some(at) = at {
            times.entry(seat.to_lowercase()).or_default().push(at);
        }
    }
    let mut out = BTreeMap::new();
    for seat in seats {
        let Some(key) = seat_key(seat) else { continue };
        let (own_rep, own_why) = latest(state_dir, seat, &history);
        if let Some(w) = own_why {
            why.get_or_insert(w);
        }
        let own_checkin = own_rep
            .filter(|r| r.kind.is_none())
            .map(|r| r.at_f64());
        let hist_last = history.get(&key).and_then(|(_, at)| at.as_f64());
        let last = match (own_checkin, hist_last) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        let mut said: Vec<f64> = times.get(&key).cloned().unwrap_or_default();
        said.extend(own_checkin);
        let mut asks: Vec<f64> = read_json(&mood_dir(state_dir).join(format!("{key}.asked")))
            .and_then(|d| d.get("asks").and_then(Value::as_array).cloned())
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_f64())
            .filter(|a| (since..=now).contains(a))
            .collect();
        asks.sort_by(f64::total_cmp);
        let answered = asks.iter().enumerate().filter(|(i, a)| {
            let until = asks.get(i + 1).copied().unwrap_or(now);
            said.iter().any(|t| t > *a && *t <= until)
        }).count();
        out.insert(seat.clone(), json!({"last_report_at": last, "last_report_age_s": last.map(|l| (now - l).max(0.0).round()),
            "asks": asks.len(), "answered": answered}));
    }
    (out, why)
}

pub fn ask_words(got: &Value) -> String {
    let last = got["last_report_age_s"].as_f64().map_or_else(|| "none".to_owned(), |a| format!("{} ago", fleetd_infra::time::ago_words(a)));
    let (answered, asks) = (got["answered"].as_u64().unwrap_or(0), got["asks"].as_u64().unwrap_or(0));
    let unanswered = asks.saturating_sub(answered);
    let tail = if unanswered > 0 { format!(", {unanswered} unanswered") } else { String::new() };
    format!("mood: last report {last}, asks answered {answered}/{asks}{tail}")
}

/// `mood.level`: a rating decides; else a happy word is content, an unhappy one unhappy, any other so-so.
fn level(report: Option<&Report>, knobs: &Knobs) -> Option<i64> {
    let report = report?;
    Some(report.rating.unwrap_or(if knobs.happy.contains(&report.word) { 4 } else if knobs.unhappy.contains(&report.word) { 2 } else { 3 }))
}

fn face(level: Option<i64>) -> (&'static str, &'static str) {
    level.and_then(|l| LEVELS.iter().find(|(n, _, _)| *n == l)).map_or(NO_READING, |(_, word, face)| (*word, *face))
}

/// `mood.measured`: the seat's latest measured reading (`<key>.measured`), when its state is one the levels map.
fn measured(state_dir: &Path, seat: &str, levels: &BTreeMap<String, i64>) -> Option<(i64, Value)> {
    let key = seat_key(seat)?;
    let Some(Value::Object(got)) = read_json(&mood_dir(state_dir).join(format!("{key}.measured"))) else { return None };
    let state = got.get("state").and_then(Value::as_str)?;
    let at = got.get("at").filter(|v| v.is_number())?;
    let lvl = *levels.get(state)?;
    let reason = got.get("reason").and_then(Value::as_str).filter(|r| !r.is_empty() && one_line(r)).map(|r| r.chars().take(LINE_MAX).collect::<String>());
    let score = got.get("score").filter(|s| s.is_i64() || s.is_u64()).cloned().unwrap_or(Value::Null);
    Some((lvl, json!({"state": state, "level": lvl, "at": at, "score": score, "reason": reason})))
}

/// `mood.rollup`: every seat's face and the fleet's count per level. A reading past 24 h (`FRESH_S`) still shows, with its
/// age, and counts as stale; then a fresh measured reading decides. The console reads it too: Home's Fleet mood tile and the
/// Seats page's Mood column (fleetd-console roster.rs `mood_rollup`), so the CLI and the page count one way.
pub fn rollup(state_dir: &Path, seats: &[(String, Value)], knobs: &Knobs, now: f64) -> Value {
    let (rows_read, hist_why) = history_rows(state_dir);
    let history = checkins(&rows_read);
    let (mut rows, mut counts) = (Vec::new(), BTreeMap::<i64, i64>::new());
    let (mut stale, mut none, mut unread_count, mut by_measure) = (0, 0, 0, 0);
    for (seat, project) in seats {
        let (report, unread) = latest(state_dir, seat, &history);
        let mut lvl = level(report.as_ref(), knobs);
        let mut age = report.as_ref().map(|r| (now - r.at_f64()).max(0.0));
        let mut is_stale = age.is_some_and(|a| a > knobs.fresh_s);
        let (mut source, mut meter) = (report.as_ref().map(|_| "check-in"), Value::Null);
        if report.is_none() || is_stale {
            if let Some((m_lvl, m)) = measured(state_dir, seat, &knobs.measured_levels) {
                let m_age = (now - m["at"].as_f64().unwrap_or(0.0)).max(0.0);
                if m_age <= knobs.fresh_s {
                    (lvl, age, is_stale, source) = (Some(m_lvl), Some(m_age), false, Some("measured"));
                    by_measure += 1;
                }
                meter = m;
            }
        }
        let did_not_read = lvl.is_none() && unread.is_some();
        match lvl {
            None if did_not_read => unread_count += 1,
            None => none += 1,
            Some(_) if is_stale => stale += 1,
            Some(l) => *counts.entry(l).or_default() += 1,
        }
        let (word, glyph) = if did_not_read { DID_NOT_READ } else { face(lvl) };
        let mut row = json!({"seat": seat, "project": project, "level": lvl, "mood": word, "face": glyph, "stale": is_stale, "age_s": age,
            "report": report.as_ref().map(Report::to_value), "source": source, "measured": meter});
        if let Some(why) = unread {
            row["unread"] = json!(why);
        }
        rows.push(row);
    }
    rows.sort_by(|a, b| {
        let k = |r: &Value| (r["level"].is_null(), r["stale"].as_bool().unwrap_or(false), r["level"].as_i64().unwrap_or(0), r["seat"].as_str().unwrap_or("").to_owned());
        k(a).cmp(&k(b))
    });
    let counts: Map<String, Value> = LEVELS.iter().map(|(l, _, _)| (l.to_string(), json!(counts.get(l).copied().unwrap_or(0)))).collect();
    let mut out = json!({"at": now, "seats": rows, "counts": counts, "stale": stale, "no_reading": none, "measured": by_measure, "fresh_s": knobs.fresh_s as i64});
    if unread_count > 0 {
        out["unread"] = json!(unread_count);
    }
    if let Some(why) = hist_why {
        out["history_unread"] = json!(why);
    }
    out
}

pub fn day_series(state_dir: &Path, seats: &[String], knobs: &Knobs, now: f64) -> Value {
    const DAY_S: f64 = 86_400.0;
    const LOW_BAR: i64 = 3;
    let since = now - DAY_S;
    let is_verdict = |r: &Report| r.rating.is_some() || knobs.unhappy.contains(&r.word);
    let is_low = |r: &Report| r.rating.map_or_else(|| knobs.unhappy.contains(&r.word), |n| n <= LOW_BAR);
    let (folded, hist_why) = folded_series(state_dir);
    let mdir = mood_dir(state_dir);
    let mdir_state = match std::fs::symlink_metadata(&mdir) {
        Ok(m) if m.is_dir() => Ok(true),
        Ok(_) => Err(format!("{} did not read: not a directory", mdir.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("{} did not read: {e}", mdir.display())),
    };
    let wanted: BTreeMap<String, String> = seats.iter()
        .filter_map(|s| seat_key(s).map(|k| (k, s.clone())))
        .collect();
    let (mut rated, mut fives, mut total) = (0u64, 0u64, 0u64);
    let mut by_seat = Map::new();
    let mut unhappy_since = Map::new();
    let mut unread = Map::new();
    for (key, seat_name) in &wanted {
        let hist = folded.get(key);
        let mut list: Vec<(f64, Report)> = hist.into_iter().flatten()
            .filter(|(at, _)| *at >= since && *at <= now + 60.0)
            .cloned()
            .collect();
        let (own_file, seat_why) = match &mdir_state {
            Ok(true) => match read_seat_report(&mdir.join(format!("{key}.json"))) {
                SeatReportRead::Read(r) => (r.kind.is_none().then_some(r), None),
                SeatReportRead::Absent => (None, None),
                SeatReportRead::Failed(why) => (None, Some(why)),
            },
            Ok(false) => (None, None),
            Err(why) => (None, Some(why.clone())),
        };
        if let Some(why) = seat_why.or_else(|| hist_why.clone()) {
            unread.insert(seat_name.clone(), json!(why));
        }
        let mut first_low: Option<f64> = None;
        let extra_own = own_file.as_ref().filter(|o| {
            let oat = o.at_f64();
            !hist.into_iter().flatten().any(|(t, r)| (t - oat).abs() <= 2.0 && r.word == o.word)
        });
        let mut run_checked = false;
        if let Some(o) = extra_own {
            let oat = o.at_f64();
            if hist.and_then(|v| v.last()).is_none_or(|(hat, _)| oat >= *hat) && is_verdict(o) {
                if is_low(o) {
                    first_low = Some(oat);
                } else {
                    run_checked = true;
                }
            }
        }
        if !run_checked {
            for (at, rep) in hist.into_iter().flatten().rev() {
                if rep.kind.is_some() || !is_verdict(rep) {
                    continue;
                }
                if is_low(rep) {
                    first_low = Some(*at);
                } else {
                    break;
                }
            }
        }
        if let Some(o) = extra_own {
            let oat = o.at_f64();
            if first_low.is_some() && hist.and_then(|v| v.first()).is_some_and(|(hat, _)| oat < *hat) && is_low(o) {
                first_low = Some(oat);
            }
            if oat >= since && oat <= now + 60.0 {
                list.push((oat, o.clone()));
                list.sort_by(|a, b| a.0.total_cmp(&b.0));
            }
        }
        if let Some(at) = first_low {
            unhappy_since.insert(seat_name.clone(), json!(at));
        }
        if list.is_empty() {
            continue;
        }
        let mut out = Vec::with_capacity(list.len());
        for (at, rep) in list {
            total += 1;
            if let Some(r) = rep.rating {
                rated += 1;
                if r >= 5 { fives += 1; }
            }
            let lvl = level(Some(&rep), knobs);
            let (mood_word, glyph) = face(lvl);
            let said = rep.blocker.as_deref().or(rep.why.as_deref()).unwrap_or("");
            out.push(json!({
                "at": at,
                "age_s": (now - at).max(0.0) as u64,
                "level": lvl,
                "mood": mood_word,
                "face": glyph,
                "word": rep.word,
                "rating": rep.rating,
                "said": said,
            }));
        }
        by_seat.insert(seat_name.clone(), Value::Array(out));
    }
    let mut out = json!({
        "window_s": DAY_S as u64,
        "rated": rated,
        "fives": fives,
        "fives_share": (rated > 0).then(|| (fives as f64 / rated as f64 * 100.0).round() / 100.0),
        "checkins": total,
        "seats": by_seat,
        "unhappy_since": unhappy_since,
    });
    if !unread.is_empty() {
        out["unread"] = Value::Object(unread);
    }
    out
}

/// `mood.lines`: one line per seat, unhappiest first, then the fleet's count.
fn rollup_lines(roll: &Value) -> Vec<String> {
    let s = |v: &Value| v.as_str().filter(|s| !s.is_empty()).map(str::to_owned);
    let mut out = Vec::new();
    for row in roll["seats"].as_array().into_iter().flatten() {
        let report = &row["report"];
        let rating = report["rating"].as_i64().filter(|r| *r != 0).map(|r| format!("{r}/5"));
        let lane = s(&report["lane"]).map(|l| format!("lane {l}"));
        let mut said = [s(&report["word"]), rating, lane].into_iter().flatten().collect::<Vec<_>>().join(" ");
        let mut tail = [s(&report["blocker"]).map(|b| format!("blocker: {b}")), s(&report["why"])].into_iter().flatten().collect::<Vec<_>>().join("; ");
        if row["source"] == "measured" {
            said = format!("measured {}", row["measured"]["state"].as_str().unwrap_or(""));
            tail = s(&row["measured"]["reason"]).unwrap_or_default();
        } else if row["source"].is_null() {
            if let Some(why) = s(&row["unread"]) {
                tail = why;
            }
        }
        let age = row["age_s"].as_f64().map(|a| format!(" {} ago{}", fleetd_infra::time::ago_words(a), if row["stale"] == true { ", stale" } else { "" })).unwrap_or_default();
        let tail = if tail.is_empty() { String::new() } else { format!(" - {tail}") };
        out.push(format!("{} {:<28} {:<12} {said}{age}{tail}", row["face"].as_str().unwrap_or(""), row["seat"].as_str().unwrap_or(""), row["mood"].as_str().unwrap_or("")));
    }
    let counts = LEVELS.iter().map(|(l, word, _)| format!("{} {word}", roll["counts"][l.to_string()].as_i64().unwrap_or(0))).collect::<Vec<_>>().join(", ");
    let unread = roll["unread"].as_i64().unwrap_or(0);
    let unread_part = if unread > 0 { format!(", {unread} did not read") } else { String::new() };
    out.push(format!("fleet: {counts}; {} stale, {} no reading{unread_part}; {} of the levels measured, not checked in", roll["stale"], roll["no_reading"], roll["measured"]));
    out
}

fn rollup_verb(ctx: &Ctx<'_>, args: &[String]) -> CliAnswer {
    let (words, flags) = match parse(args, &[], &["--json", "--all"]) {
        Parsed::Ok(words, _, flags) if words.len() <= 1 => (words, flags),
        Parsed::Unknown(flag) => return unknown(&flag),
        _ => return usage(),
    };
    let mut registered = match (ctx.seats)() {
        Ok(seats) => seats,
        Err(why) => return CliAnswer::refuse(1, format!("fleet seat mood: the register did not read: {why}")),
    };
    let (mut left_out, mut notes) = (0, Vec::new());
    let seats: Vec<(String, Value)> = if words.is_empty() {
        if !flags.contains("--all") {
            match (ctx.left)() {
                Ok(left) => {
                    let all = registered.len();
                    registered.retain(|(seat, _)| !left.contains(seat));
                    left_out = all - registered.len();
                }
                Err(why) => notes.push(format!("fleet seat mood: which agents are closed or gone did not read ({why}), so all are listed")),
            }
        }
        registered
    } else {
        let project = registered.iter().find(|(s, _)| *s == words[0]).map_or(Value::Null, |(_, p)| p.clone());
        vec![(words[0].clone(), project)]
    };
    let mut roll = rollup(&ctx.state_dir, &seats, &ctx.knobs, ctx.now);
    let lines = if flags.contains("--json") {
        if left_out > 0 {
            roll["left_out"] = json!(left_out);
        }
        pyjson::dumps_indented_utf8(&PyJson::from(&roll), 2).split('\n').map(str::to_owned).collect()
    } else {
        let mut lines = rollup_lines(&roll);
        if left_out > 0 {
            lines.push(format!("{left_out} closed or gone, left out: fleet seat mood --all"));
        }
        lines
    };
    CliAnswer { lines, notes, rc: 0 }
}


/// `mood.pains_of`: the `pain:<slug>` tags one text names, lower case, each once (`(?<![a-z0-9])pain:([a-z0-9][a-z0-9-]{1,47})\b`,
/// case-insensitive).
fn pains_of(text: &str) -> BTreeSet<String> {
    let chars: Vec<char> = text.chars().collect();
    let word = |c: char| c.is_alphanumeric() || c == '_';
    let mut out = BTreeSet::new();
    let mut i = 0;
    while i + 5 <= chars.len() {
        let head: String = chars[i..i + 5].iter().collect::<String>().to_lowercase();
        if head != "pain:" || (i > 0 && chars[i - 1].is_ascii_alphanumeric()) {
            i += 1;
            continue;
        }
        let start = i + 5;
        let mut end = start;
        while end < chars.len() && end - start < 48 && (chars[end].is_ascii_alphanumeric() || (end > start && chars[end] == '-')) {
            end += 1;
        }
        match (start + 2..=end).rev().find(|&e| word(chars[e - 1]) != chars.get(e).is_some_and(|c| word(*c))) {
            Some(e) => {
                out.insert(chars[start..e].iter().collect::<String>().to_lowercase());
                i = e;
            }
            None => i += 1,
        }
    }
    for word in crate::moodsub::NO_CAUSE_PAINS {
        out.remove(*word);
    }
    out
}

fn says_no_blocker(b: &str) -> bool {
    let lowered = b.to_lowercase();
    let trimmed = lowered.trim_end_matches('.');
    if NO_BLOCKER.contains(&trimmed) {
        return true;
    }
    let starts = NO_BLOCKER_OPENS.iter().any(|p| trimmed.starts_with(p));
    starts && pains_of(trimmed).is_empty()
}

/// `mood.PainRank.rank`: the slugs check-ins named inside [since, now], most first, then by name; and why a history file
/// did not read.
fn pain_rank(state_dir: &Path, since: f64, now: f64) -> (Vec<Value>, Option<String>) {
    let (rows, why) = history_rows(state_dir);
    let mut hits: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for row in rows.iter().filter(|r| r.get("kind").and_then(Value::as_str) != Some(KUDOS_KIND)) {
        let text = ["blocker", "why", "win"].iter().map(|f| match row.get(*f) {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Null) | None => String::new(),
            Some(other) => other.to_string(),
        }).collect::<Vec<_>>().join(" ");
        let at = match row.get("ts") {
            Some(Value::String(ts)) => ts_epoch(ts).map(|t| t as f64),
            Some(Value::Number(n)) => n.as_f64(),
            _ => None,
        };
        let Some(_) = at.filter(|at| since <= *at && *at <= now) else { continue };
        let seat = row.get("seat").and_then(Value::as_str).unwrap_or("").to_owned();
        for slug in pains_of(&text) {
            hits.entry(slug).or_default().push(seat.clone());
        }
    }
    let mut out: Vec<Value> = hits.into_iter().map(|(slug, seats)| {
        let named: BTreeSet<&String> = seats.iter().filter(|s| !s.is_empty()).collect();
        json!({"slug": slug, "count": seats.len(), "seats": named})
    }).collect();
    out.sort_by(|a, b| b["count"].as_u64().cmp(&a["count"].as_u64()).then_with(|| a["slug"].as_str().cmp(&b["slug"].as_str())));
    (out, why)
}

fn rank_verb(ctx: &Ctx<'_>, args: &[String]) -> CliAnswer {
    let (values, flags) = match parse(args, &["--days"], &["--json"]) {
        Parsed::Ok(words, values, flags) if words.is_empty() => (values, flags),
        Parsed::Unknown(flag) => return unknown(&flag),
        _ => return usage(),
    };
    let days_text = values.get("--days").map_or("7", String::as_str);
    let Some(days) = days_text.parse::<i64>().ok().filter(|d| *d >= 1 && days_text.bytes().all(|b| b.is_ascii_digit())) else { return usage() };
    let (rows, why) = pain_rank(&ctx.state_dir, ctx.now - (days * 86400) as f64, ctx.now);
    if flags.contains("--json") {
        return json_answer(&json!({"days": days, "causes": rows, "unreadable": why}));
    }
    let mut lines: Vec<String> = rows.iter().map(|r| {
        let seats = r["seats"].as_array().into_iter().flatten().filter_map(Value::as_str).collect::<Vec<_>>().join(", ");
        format!("{:>4}  pain:{}  ({seats})", r["count"].as_u64().unwrap_or(0), r["slug"].as_str().unwrap_or(""))
    }).collect();
    if lines.is_empty() {
        lines.push(format!("fleet seat mood rank: no check-in named a pain:<slug> in {days} day(s)"));
    }
    CliAnswer { lines, notes: why.map(|w| vec![format!("fleet seat mood rank: {w}")]).unwrap_or_default(), rc: 0 }
}


/// Python's `%r` of a plain string.
fn repr(s: &str) -> String {
    if s.contains('\'') && !s.contains('"') { format!("\"{s}\"") } else { format!("'{}'", s.replace('\'', "\\'")) }
}

fn kudos_verb(ctx: &Ctx<'_>, args: &[String]) -> CliAnswer {
    let (words, values) = match parse(args, &["--for", "--why"], &[]) {
        Parsed::Ok(words, values, _) if words.len() == 2 => (words, values),
        Parsed::Unknown(flag) => return unknown(&flag),
        _ => return usage(),
    };
    match give(ctx, &words[0], &words[1], values.get("--for").map(String::as_str), values.get("--why").map(String::as_str)) {
        Ok((seat, sticker)) => CliAnswer::out(0, vec![format!("{} gave {seat} a {sticker}", ctx.caller.unwrap_or(""))]),
        Err(why) => CliAnswer::refuse(1, format!("fleet seat mood kudos: {why}")),
    }
}

/// -> (the seat as the row names it, the sticker), or why nothing was written.
fn give(ctx: &Ctx<'_>, seat: &str, sticker: &str, for_ref: Option<&str>, why: Option<&str>) -> Result<(String, String), String> {
    let word = sticker.trim().to_lowercase();
    let catalog: Vec<String> = ctx.knobs.stickers.iter().map(|s| s.to_lowercase()).collect();
    if !is_word(&word) || !catalog.contains(&word) {
        let held = if catalog.is_empty() { "nothing, so giving is off".to_owned() } else { catalog.join(", ") };
        return Err(format!("{} is not a sticker: the catalog holds {held}", repr(&word)));
    }
    let mut extra = Vec::new();
    for (key, value) in [("for", for_ref), ("why", why)] {
        if let Some(text) = line(value.filter(|v| !v.is_empty()), &format!("--{key}"))? {
            extra.push((key, text));
        }
    }
    let giver = ctx.caller.filter(|g| !g.is_empty()).ok_or("this call names no giver")?;
    let registered = (ctx.seats)().map_err(|why| format!("the register did not read: {why}"))?;
    let matches: Vec<&String> = registered.iter().map(|(s, _)| s).filter(|s| s.to_lowercase() == seat.to_lowercase()).collect();
    let chosen = match (matches.as_slice(), ctx.roster.seat_label(seat)) {
        ([one], _) => (*one).clone(),
        ([_, _, ..], _) => return Err(format!("the roster holds more than one row for {seat}")),
        ([], Some(Some(label))) if seat_key(&label).is_some() => label,
        ([], None) => return Err("the roster can't be read, so no seat can be named".into()),
        _ => return Err(format!("{seat} is not a seat on the roster")),
    };
    let mut row = PyJson::obj([
        ("v", PyJson::int(1)),
        ("kind", PyJson::str(KUDOS_KIND)),
        ("seat", PyJson::str(&chosen)),
        ("from", PyJson::str(giver)),
        ("sticker", PyJson::str(&word)),
        ("ts", PyJson::str(&epoch_ts(ctx.now))),
        ("id", PyJson::str(&event_id())),
    ]);
    for (key, text) in extra {
        row.set(key, PyJson::str(&text));
    }
    fleetd_infra::fs::create_private_dirs(&ctx.state_dir).map_err(|e| format!("the mood ledger could not be written: {e}"))?;
    append(&ledger_path(&ctx.state_dir), &row, &ctx.knobs).map_err(|why| format!("{why}, so nothing was written"))?;
    Ok((chosen, word))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_roll_ceiling_keeps_the_ledger_readable() {
        let roll = Knobs::read(serde_json::json!({}).as_object().unwrap()).roll_bytes;
        assert_eq!(roll, 262_144);
        assert!(roll + SEAT_FILE_MAX <= HISTORY_MAX, "a roll past HISTORY_MAX leaves a ledger no reader reads");
    }

    #[test]
    fn pain_tags_follow_expected_pattern() {
        let got = |t: &str| pains_of(t).into_iter().collect::<Vec<_>>();
        assert_eq!(got("x pain:replay, and PAIN:Gate-Timeout."), vec!["gate-timeout", "replay"]);
        assert_eq!(got("nopain:replay pain:a pain:ab_c"), Vec::<String>::new());
        assert_eq!(got("pain:release-moves- now"), vec!["release-moves"]);
    }

    #[test]
    fn a_line_folds_its_whitespace_and_refuses_a_control_character() {
        assert_eq!(line(Some(" a    b "), "--why"), Ok(Some("a b".to_owned())));
        assert!(line(Some("a\tb"), "--why").is_err(), "a tab is a Cc control character and must be refused");
        assert!(line(Some(""), "--why").is_err());
        assert!(line(Some("a\u{200B}b"), "--why").is_err());
        assert_eq!(line(None, "--why"), Ok(None));
    }

    #[test]
    fn ages_format_short_units() {
        assert_eq!((fleetd_infra::time::ago_words(59.9), fleetd_infra::time::ago_words(61.0), fleetd_infra::time::ago_words(7200.0), fleetd_infra::time::ago_words(90000.0)), ("59s".into(), "1m".into(), "2h".into(), "1d".into()));
    }
}

#[cfg(test)]
mod hardening_w2_tests {
    use super::*;

    #[test]
    fn record_and_append_handle_duration_max_lock_wait_without_panic() {
        let dir = std::env::temp_dir().join(format!("g5-w2-mood-lock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut knobs = Knobs::read(&Map::new());
        knobs.lock_wait = Duration::MAX;
        let fields = Fields {
            word: "happy".into(),
            why: None,
            rating: Some(5),
            blocker: None,
            win: None,
            lane: None,
            kind: None,
            axes: BTreeMap::new(),
        };
        let res = record(&dir, "alpha", &fields, &knobs, 1_700_000_000.0);
        assert!(res.is_ok(), "record must not panic on Duration::MAX lock_wait: {res:?}");
        // A lock no wait can get names its reason and the act, never "retry".
        let lock = std::fs::read_dir(mood_dir(&dir)).unwrap().flatten().map(|e| e.path())
            .find(|p| p.to_string_lossy().ends_with(".checkin.lock")).unwrap();
        std::fs::hard_link(&lock, dir.join("second-name")).unwrap();
        let why = record(&dir, "alpha", &fields, &knobs, 1_700_000_001.0).unwrap_err();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(why.contains("2 names") && why.contains("-samefile") && !why.contains("retry the check-in"), "{why}");
    }

    #[test]
    fn rollup_caches_warm_history_and_seat_reads_and_invalidates_on_checkin() {
        let dir = std::env::temp_dir().join(format!("g5-mood-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let knobs = Knobs::read(&Map::new());
        let base_ts = 1_700_000_000.0;
        let fields = Fields {
            word: "happy".into(),
            why: Some("steady".into()),
            rating: Some(5),
            blocker: None,
            win: None,
            lane: None,
            kind: None,
            axes: BTreeMap::new(),
        };
        for idx in 0..8 {
            record(&dir, &format!("seat-{idx}"), &fields, &knobs, base_ts + idx as f64).unwrap();
        }
        // Pad history ledger so cold vs warm byte savings are unambiguous.
        let mut pad_line = serde_json::to_string(&json!({
            "seat": "seat-0",
            "word": "happy",
            "rating": 5,
            "why": "x".repeat(160),
            "ts": "2023-11-14T22:13:20Z",
        }))
        .unwrap();
        pad_line.push('\n');
        let mut hist = std::fs::read_to_string(ledger_path(&dir)).unwrap();
        for _ in 0..1024 {
            hist.push_str(&pad_line);
        }
        std::fs::write(ledger_path(&dir), hist).unwrap();
        let _clk = fleetd_infra::time::advance_test_clock(Duration::from_secs(5));

        let seats: Vec<(String, Value)> = (0..8).map(|i| (format!("seat-{i}"), Value::Null)).collect();
        let seat_names: Vec<String> = seats.iter().map(|(s, _)| s.clone()).collect();
        let cold = rollup(&dir, &seats, &knobs, base_ts + 60.0);
        let cold_day = day_series(&dir, &seat_names, &knobs, base_ts + 60.0);
        assert_eq!(cold["counts"]["5"], 8);
        assert_eq!(cold_day["fives"], cold_day["rated"]);

        #[cfg(target_os = "linux")]
        let rchar_now = || -> u64 {
            std::fs::read_to_string("/proc/thread-self/io")
                .expect("read /proc/thread-self/io")
                .lines()
                .find_map(|l| l.strip_prefix("rchar:")?.trim().parse::<u64>().ok())
                .expect("rchar")
        };
        #[cfg(target_os = "linux")]
        let before = rchar_now();
        for _ in 0..10 {
            let warm = rollup(&dir, &seats, &knobs, base_ts + 60.0);
            assert_eq!(warm, cold);
            let warm_day = day_series(&dir, &seat_names, &knobs, base_ts + 60.0);
            assert_eq!(warm_day, cold_day);
        }
        #[cfg(target_os = "linux")]
        {
            let delta = rchar_now().saturating_sub(before);
            assert!(delta < 8192, "10 warm mood::rollup+day_series passes should read ~0 bytes, moved {delta}");
        }

        // A new check-in immediately invalidates the cache.
        let sad = Fields {
            word: "stuck".into(),
            why: Some("blocked".into()),
            rating: Some(2),
            blocker: None,
            win: None,
            lane: None,
            kind: None,
            axes: BTreeMap::new(),
        };
        record(&dir, "seat-0", &sad, &knobs, base_ts + 120.0).unwrap();
        let updated = rollup(&dir, &seats, &knobs, base_ts + 125.0);
        let updated_day = day_series(&dir, &seat_names, &knobs, base_ts + 125.0);
        assert_eq!(updated["counts"]["5"], 7);
        assert_eq!(updated["counts"]["2"], 1);
        assert_eq!(updated_day["unhappy_since"]["seat-0"].as_f64(), Some(base_ts + 120.0));
        let still_sad = Fields { rating: Some(3), word: "soso".into(), ..sad };
        record(&dir, "seat-0", &still_sad, &knobs, base_ts + 3_600.0).unwrap();
        let rerated = day_series(&dir, &seat_names, &knobs, base_ts + 5.0 * 86_400.0);
        assert_eq!(rerated["unhappy_since"]["seat-0"].as_f64(), Some(base_ts + 120.0));

        let bad = "seat-bad".to_owned();
        let bad_path = mood_dir(&dir).join("seat-bad.json");
        std::fs::write(&bad_path, "{broken").unwrap();
        let _clk2 = fleetd_infra::time::advance_test_clock(Duration::from_secs(10));
        let (bs, bn) = (vec![(bad.clone(), Value::Null)], vec![bad.clone()]);
        let (br, bd) = (rollup(&dir, &bs, &knobs, base_ts + 200.0), day_series(&dir, &bn, &knobs, base_ts + 200.0));
        assert_eq!((&br["seats"][0]["mood"], &br["no_reading"], &br["unread"]), (&json!("did not read"), &json!(0), &json!(1)), "{br}");
        assert!(bd["unread"][&bad].as_str().is_some_and(|w| w.contains("did not read")), "{bd}");
        assert!(!seat_report_cache().lock().unwrap().iter().any(|e| e.path == bad_path), "failed read cached");
        std::fs::write(&bad_path, json!({"seat": "seat-bad", "word": "happy", "rating": 5, "at": base_ts + 200.0}).to_string()).unwrap();
        assert_eq!(rollup(&dir, &bs, &knobs, base_ts + 210.0)["seats"][0]["mood"], "happy");
        assert_eq!(day_series(&dir, &bn, &knobs, base_ts + 210.0)["seats"][&bad].as_array().map(Vec::len), Some(1));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bad_path, std::fs::Permissions::from_mode(0o000)).unwrap();
            if std::fs::File::open(&bad_path).is_err() {
                let _clk3 = fleetd_infra::time::advance_test_clock(Duration::from_secs(15));
                assert_eq!(rollup(&dir, &bs, &knobs, base_ts + 220.0)["seats"][0]["mood"], "did not read");
                assert!(!seat_report_cache().lock().unwrap().iter().any(|e| e.path == bad_path));
                std::fs::set_permissions(&bad_path, std::fs::Permissions::from_mode(0o644)).unwrap();
                assert_eq!(rollup(&dir, &bs, &knobs, base_ts + 220.0)["seats"][0]["mood"], "happy");
            } else {
                let _ = std::fs::set_permissions(&bad_path, std::fs::Permissions::from_mode(0o644));
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn history_rows_streams_over_32_mib_cap() {
        use std::io::{Seek as _, SeekFrom, Write as _};
        let dir = std::env::temp_dir().join(format!("t13639-seat-mood-over32m-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let live = ledger_path(&dir);
        let mut f = std::fs::File::create(&live).unwrap();
        f.set_len(32 << 20).unwrap();
        f.seek(SeekFrom::End(0)).unwrap();
        let row = json!({"seat": "alpha", "word": "happy", "ts": "2026-12-17T00:00:00Z"});
        writeln!(f, "\n{row}").unwrap();
        drop(f);

        let (rows, why) = history_rows(&dir);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(why.is_none(), "history_rows over 32 MiB must stream without error: {why:?}");
        assert_eq!(rows.len(), 1, "trailing row past 32 MiB must be read: {rows:?}");
        assert_eq!(rows[0].get("seat").and_then(Value::as_str), Some("alpha"));
    }
}
