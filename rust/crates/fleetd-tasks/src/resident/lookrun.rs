//! THE CLASS: a cure is on the live version and somebody has to look by hand and write the SEEN; five of the first
//! twelve looks proved something else (a git-only answer, the door's own refusal, a command with nothing to do with
//! the criterion). The one who WRITES the row can: he names the look when he writes the criterion. So the look is asked
//! at filing time (`fab task add --look ... --look-must ...`), and this runner runs it — not the builder — so the
//! builder never chooses what proves him right.
//!
//! NO SHELL, NO ROW TEXT IN A COMMAND (fleet-democc-codex's READ FIRST, right on every point): a look is ONE OF A SHORT LIST
//! OF NAMED READINGS, run by the program itself with checked arguments, never by `sh -c` and never from a string the
//! row carries. A row names a reading with `--look 'KIND ARG'` (the KIND's own checked arguments after it) and the words
//! its answer must hold with `--look-must WORDS`. The reading is parsed and checked WHEN THE ROW IS WRITTEN; a
//! `--look` that is not one of the named readings is refused there, with the list in the answer, and never reaches the
//! runner. The list grows only by a landing (the readings are this file's `READINGS`, one entry each).
//!
//! READ ONLY, CONFINED: the setting reading runs a child with no seat name and no key, so every write that needs an
//! identity is refused by the server itself; the question reading never leaves the process and asks the reader that
//! answers `fleet q`; the ledger readings read the named ledger files under the estate root and open them read only.
//! All four read only. The child runs under `tasks.liveseen.look_timeout_s` in a CLEAN environment
//! (only PATH and HOME, as `fleetd-infra child.rs` gives a child elsewhere); its output is capped, and the SEEN keeps only the lines that hold the must-words (at most
//! [`KEEP_LINES`], each at most [`KEEP_LINE_CHARS`] characters) — on a miss only the reason, never the answer's text
//! (a `fleet q` answer can name other projects). Owner rows are never looked.
//!
//! ONCE: a row is looked once per live version; the look's marks live in `.state/liveseen/told.json` beside the
//! liveseen tell. A row whose answer already holds a proved SEEN is not looked again. A look that answers otherwise
//! opens the reason on the row and closes nothing; the seat closes on it only after a real look. A look that COULD NOT
//! RUN says "the look could not run: REASON" with the reason whole, is never told, and stands owed for the next version.
//!
//! A LOOK CANNOT SEE AN ACT (a restart, a switch at a wall): such a row carries no look and keeps "NOT SEEN because".
//!
//! OFF: `tasks.liveseen.enabled` false (the rollback), shared with the liveseen tell.

use crate::settings::Settings;
use fleetd_infra::child::capped;
use serde_json::{Map, Value};
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

/// The machine author of a look the resident ran.
pub const LOOK_BY_PUB: &str = "liveseen";
/// The most of each stream a look keeps.
const OUTPUT_CAP: usize = 1 << 20;
/// The most lines of a look's answer that hold the must-words and go into the SEEN.
const KEEP_LINES: usize = 3;
/// The most characters of one such line the SEEN keeps.
const KEEP_LINE_CHARS: usize = 300;

/// One named reading: its kind and its checked arguments (the kind's own, parsed from the row's `--look` words).
#[derive(Clone, Debug, PartialEq)]
pub struct Look {
    pub id: String,
    /// The reading's kind: `setting` or `question`.
    pub kind: String,
    /// The reading's checked arguments (the kind's own; never a shell line, never row text run as a command).
    pub args: Vec<String>,
    /// The words the answer must hold (from `--look-must`).
    pub must: String,
}

/// The named readings, in the order the list is said. A `--look` whose first word is not one of these is refused when
/// the row is WRITTEN, with this list in the answer; the list grows only by a landing (one entry per reading here).
pub const READINGS: [&str; 4] = ["setting", "question", "count", "event"];

const MOMENT_QUESTIONS: [&str; 2] = ["idle-seat", "lane-fill"];

/// The SHORT FIXED LIST OF LEDGERS a `count` or `event` reading may read, each under the estate root: one entry per
/// ledger, and the list grows only by a landing. A ledger is a file the estate already writes, with a time on every
/// row; nothing here writes one, and no row text names a path.
pub const LEDGERS: [(&str, &str); 4] = [
    ("friction", ".state/friction.jsonl"),
    ("start-history", ".state/start-history.jsonl"),
    ("events", ".state/events.jsonl"),
    ("unanswered", "fleetd-front/hooks-unanswered.jsonl"),
];

/// The ledger a named ledger reads, or None when the name is not one of [`LEDGERS`].
pub fn ledger_of(name: &str) -> Option<&'static str> {
    LEDGERS.iter().find(|(n, _)| *n == name).map(|(_, path)| *path)
}

/// The most of one ledger file a reading reads back: the scan stops at the window's first moment well before this on
/// every row of the four ledgers above. A file too big to reach back that far is UNKNOWN, never a zero.
const LEDGER_TAIL_BYTES: u64 = 8 << 20;
/// The most of one ledger file a reading parses, so one look cannot spend the whole estate's disk on a count.
const LEDGER_MAX_LINES: usize = 200_000;

/// One ledger reading's checked arguments: which ledger, which field must equal which value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LedgerRead {
    /// The ledger's name in [`LEDGERS`].
    pub ledger: String,
    /// The row field whose value must equal [`Self::value`] (a top-level field, or one under `facts`).
    pub field: String,
    /// The value the field must hold, exactly.
    pub value: String,
}

/// The instant of one ledger row, epoch seconds, when the row carries one. A number is read as seconds, or as
/// milliseconds past 1e11 (the hooks-unanswered ledger's own shape); a string is read by the estate's own stamp
/// reader ([`fleetd_infra::time::parse_ts_epoch`]). Anything else is UNKNOWN and the row does not count.
fn row_epoch(row: &Value) -> Option<f64> {
    match row.get("ts")? {
        Value::Number(n) => {
            let s = n.as_f64()?;
            (s.is_finite() && s > 0.0).then(|| if s > 1e11 { s / 1000.0 } else { s })
        }
        Value::String(s) => fleetd_infra::time::parse_ts_epoch(s),
        _ => None,
    }
}

/// Whether one ledger row holds `field`=`value`: the top-level field, or the one under `facts` (the friction ledger's
/// own home for the refusal's shape), and a FIELD may be a dotted path (`facts.cell`), walked segment by segment.
/// An exact equality on strings; nothing else matches. A path that does not resolve holds NOTHING — but a field that
/// cannot resolve at all is refused at write time ([`field_token`]), so no look counts 0 on a field it cannot read.
fn row_holds(row: &Value, field: &str, value: &str) -> bool {
    let holds = |home: &Value| {
        let mut cur = Some(home);
        for seg in field.split('.') {
            cur = cur.and_then(|c| c.get(seg));
        }
        cur.and_then(Value::as_str).is_some_and(|held| held == value)
    };
    holds(row) || row.get("facts").filter(|f| f.is_object()).is_some_and(holds)
}

/// The last [`LEDGER_TAIL_BYTES`] of a ledger file as text, from a whole line: a cut in the middle of a row is not a
/// row, so the first partial line of a truncated read is dropped. An error carries out; nothing here fails open.
fn read_tail(handle: &mut std::fs::File, size: u64) -> Result<String, String> {
    use std::io::{Read, Seek, SeekFrom};
    let skip = size.saturating_sub(LEDGER_TAIL_BYTES);
    let mut buf = Vec::new();
    handle
        .seek(SeekFrom::Start(skip))
        .and_then(|_| handle.by_ref().take(LEDGER_TAIL_BYTES).read_to_end(&mut buf))
        .map_err(|e| format!("the ledger did not read ({e})"))?;
    if skip > 0 {
        match buf.iter().position(|b| *b == b'\n') {
            Some(at) => {
                buf.drain(..=at);
            }
            None => buf.clear(),
        }
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// How many rows of one ledger hold `FIELD=VALUE` with their stamp in `[from, to]`, and the newest such stamp.
///
/// READ ONLY, and bounded: each file is read back at most [`LEDGER_TAIL_BYTES`], and the scan stops at the first row
/// older than `from`. A file whose tail cannot reach back that far is an `Err` — UNKNOWN, never a zero, so a look
/// over a ledger too large to read COULD NOT RUN rather than answering "0 cases" on a count it never finished.
pub fn ledger_count(root: &Path, read: &LedgerRead, from: f64, to: f64) -> Result<(usize, Option<f64>), String> {
    let rel = ledger_of(&read.ledger).ok_or_else(|| format!("{}: not one of the named ledgers", read.ledger))?;
    let base = root.join(rel);
    let files: Vec<std::path::PathBuf> = if read.ledger == "friction" {
        // The refusal census's own generation grammar (fleetd-infra friction.rs), so a window that spans a day
        // boundary counts the rows of every generation it covers, not only the live file.
        let days = (((to - from) / 86_400.0).ceil() as i64).clamp(1, 400);
        fleetd_infra::friction::read_generations(&base, days, to, fleetd_infra::friction::MAX_RETAIN_DAYS)
    } else {
        vec![base]
    };
    let mut seen = std::collections::BTreeSet::new();
    let (mut cases, mut newest) = (0usize, None);
    for file in files {
        if !seen.insert(file.clone()) {
            continue;
        }
        // fleetd-infra's own regular-file opener: no follow, and the metadata the tail bound reads.
        let Some((mut handle, meta)) = fleetd_infra::fs::open_regular(&file).map_err(|e| format!("{}: {e}", file.display()))? else { continue };
        let size = meta.len();
        let text = read_tail(&mut handle, size)?;
        let mut lines = text.split('\n').filter(|l| !l.is_empty());
        let Some(first) = lines.next() else { continue };
        // The tail could not reach back to the window's first moment: every row before it is UNKNOWN and may match,
        // so this is UNKNOWN and the look COULD NOT RUN, never a zero.
        if size > LEDGER_TAIL_BYTES && row_epoch(&serde_json::from_str::<Value>(first).unwrap_or(Value::Null)).is_none_or(|at| at >= from) {
            return Err(format!("{}: its tail is too small to read the window back", file.display()));
        }
        let mut held = 0;
        for line in std::iter::once(first).chain(lines) {
            held += 1;
            if held > LEDGER_MAX_LINES {
                return Err(format!("{}: the window holds more rows than one look reads", file.display()));
            }
            let Ok(row) = serde_json::from_str::<Value>(line) else { continue };
            let Some(at) = row_epoch(&row) else { continue };
            if at < from {
                // Append-only ledgers run in time order: everything before this line is older than the window, so
                // the whole window has been read and the count is exact.
                break;
            }
            if !row_holds(&row, &read.field, &read.value) {
                continue;
            }
            cases += 1;
            newest = Some(newest.map_or(at, |prev: f64| prev.max(at)));
        }
    }
    Ok((cases, newest))
}

/// Whether `kind` is one of the named readings.
pub fn is_reading(kind: &str) -> bool {
    READINGS.contains(&kind)
}

/// The words a refused `--look` answers with: the named readings, one per line of its own.
pub fn readings_list() -> String {
    READINGS.join(", ")
}

/// The arguments of one reading, checked when the row is WRITTEN. `setting` and `question` take ONE argument (the
/// kind's own checked value); `count` and `event` take the ledger's checked words (see [`checked_reading`]).
/// `--look-must` is required everywhere — an empty must passes every answer, so a row written without one is refused.
pub fn check_at_write(look: &str, must: &str) -> Result<(), String> {
    check_at_write_in(look, must, &culture_names())
}

fn check_at_write_in(look: &str, must: &str, names: &[String]) -> Result<(), String> {
    over_max(look, must)?;
    let kind = check_reading_at_write(look)?;
    if must.trim().is_empty() {
        return Err("--look needs --look-must WORDS: an empty must passes every answer, so a row written without one is refused".to_owned());
    }
    check_must_at_write(&kind, look, must, names)
}

/// The bound on the words of a look and of its must, ONE check for both doors that write or show a reading.
fn over_max(look: &str, must: &str) -> Result<(), String> {
    if look.trim().chars().count() > crate::text::TEXT_MAX || must.trim().chars().count() > crate::text::TEXT_MAX {
        return Err(format!("--look and --look-must each take at most {} characters", crate::text::TEXT_MAX));
    }
    Ok(())
}

/// The reading's own arguments, checked when the row is WRITTEN, and the reading's kind back. Its own step, so a call
/// that validates a row's reading to SHOW it can judge the reading alone, without the row's must ([`check_at_write_row`]).
fn check_reading_at_write(look: &str) -> Result<String, String> {
    let mut words = look.split_whitespace();
    let kind = words.next().unwrap_or("").to_owned();
    if !is_reading(&kind) {
        return Err(format!(
            "--look must name one of the named readings ({}), with its checked arguments; a shell line is never a look",
            readings_list()
        ));
    }
    if checked_reading(&kind, words).is_none() {
        return Err(match kind.as_str() {
            "count" => "--look 'count LEDGER FIELD=VALUE since live SPAN [at most N]' needs one of the named ledgers, a FIELD=VALUE, a span and a bound".to_owned(),
            "event" => "--look 'event LEDGER FIELD=VALUE since live' needs one of the named ledgers, a FIELD=VALUE and `since live`".to_owned(),
            _ => format!("--look '{kind} ARG' needs exactly one valid argument: a setting key or a served question name"),
        });
    }
    Ok(kind)
}

/// The must, judged against the reading it is written for. ONE function, asked by the door that writes a row
/// ([`check_at_write`]) and by the door that shows one ([`check_at_write_row`]), so the same must is judged the same
/// way at both doors.
fn check_must_at_write(kind: &str, look: &str, must: &str, names: &[String]) -> Result<(), String> {
    if let Some(why) = moment_look_right_form(kind, look.split_whitespace().nth(1).unwrap_or(""), must.trim()) {
        return Err(why);
    }
    if let Some(why) = unholdable_setting_right_form(kind, look.split_whitespace().nth(1).unwrap_or(""), must.trim(), names) {
        return Err(why);
    }
    Ok(())
}

/// A call that validates a row's reading to SHOW it, not to run it (planlead's page), judges the READING's own arguments and the row's OWN must when it has one — never a must of its own.
pub fn check_at_write_row(look: &str, must: &str) -> Result<(), String> {
    check_at_write_row_in(look, must, &culture_names())
}

fn check_at_write_row_in(look: &str, must: &str, names: &[String]) -> Result<(), String> {
    over_max(look, must)?;
    let kind = check_reading_at_write(look)?;
    if must.trim().is_empty() {
        return Ok(());
    }
    check_must_at_write(&kind, look, must, names)
}

fn is_seat_word(must: &str) -> bool {
    !must.is_empty() && !must.contains(char::is_whitespace) && must.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn moment_look_is_a_state(kind: &str, name: &str, must: &str) -> bool {
    kind == "question" && MOMENT_QUESTIONS.contains(&name) && is_seat_word(must.trim())
}

/// The right form a moment look with a seat's own name is told: the reading answers who is idle or has room at this moment, so its must is a STATE that proves the clock, not the work.
fn moment_look_right_form(kind: &str, name: &str, must: &str) -> Option<String> {
    if !moment_look_is_a_state(kind, name, must) {
        return None;
    }
    Some(format!(
        "--look 'question {name}' answers who is idle or has room at this moment, so --look-must '{must}' passes only when \
         that seat happens to be idle and fails when it is at work: it proves the clock, not the work. Prove the row with a \
         reading that answers what happened — --look 'count LEDGER FIELD=VALUE since live SPAN', --look 'event LEDGER \
         FIELD=VALUE since live' or --look 'setting KEY' — or must a phrase of the answer (more than one word)."
    ))
}

pub fn moment_look_not_run_text(look: &Look) -> Option<String> {
    let name = look.args.first().map(String::as_str).unwrap_or("");
    let must = look.must.trim();
    let right_form = moment_look_right_form(&look.kind, name, must)?;
    Some(format!(
        "NOT SEEN: the look was not run: {right_form} (the look as written: {})",
        describe(look)
    ))
}

fn setting_look_is_unanswerable(kind: &str, key: &str, must: &str, names: &[String]) -> bool {
    kind == "setting" && setting_must_unholdable(key.trim(), must.trim(), names)
}

/// A piece of the one line `fleet settings get KEY` answers — `{key} = {value} ({where it came
/// from}{, read at start})` (`fleetd-store/src/settings/cli.rs:367`): fixed text, or a run the
/// type or the moment shapes but does not fix.
#[derive(Clone, Debug)]
enum Seg {
    /// Fixed text, already lowercase: the must is matched lowercase, as `answer_holds` does.
    Lit(String),
    /// A run the answer fills one way or another.
    Hole(Hole),
}

fn culture_names() -> Vec<String> {
    let global = fleetd_infra::fabhome::fleet_home_in(&|k| std::env::var(k).ok()).map(|home| home.join("_global"));
    fleetd_store::settings::products::culture_names(global.as_deref(), None)
}

/// The runs of an answer that are shaped but not one fixed word.
#[derive(Clone, Copy, Debug)]
enum Hole {
    /// An `int` value: the stored integer's own digits, a sign allowed (`val::repr_py` gives it whole).
    Int,
    /// A `number` value: a Python float repr — digits, `.`, `e`, a sign.
    Num,
    /// A timed write's end, ISO 8601 (`override until <when>`, `; its timed words ended <when>`):
    /// digits, the `t`/`z` marks, and `:.,-+` — never a word, so a must of letters cannot hide in it.
    Ts,
}

impl Hole {
    /// Whether `c` (already lowercase, as the must is matched) can stand inside this run. NO run
    /// holds a space: a must is one phrase, and a hole that took one would let two answerable
    /// words pass for a phrase no answer ever says — the very failure this check exists to refuse.
    fn holds(&self, c: char) -> bool {
        match self {
            Hole::Int => c.is_ascii_digit() || c == '-' || c == '+',
            Hole::Num => c.is_ascii_digit() || matches!(c, 'e' | '+' | '-' | '.'),
            Hole::Ts => c.is_ascii_digit() || matches!(c, 't' | 'z' | ':' | '.' | '-' | '+'),
        }
    }
}

/// Whether the key is one the shipped catalogs know, and the answers its own type can give cannot hold `must`.
///
/// A key the catalogs do not know is never judged: a project's or a host's own key may answer any
/// words. A key only fab's catalog knows IS judged — `fleet settings get` resolves the fleet
/// catalog alone, so it answers "not a settings key" (rc 1, nothing on stdout) and no must can
/// ever hold. A `was` alias reads as its canon's line, which never carries the alias's own name.
/// A type that answers open words (`text`, `words`, `ranks`, `object`), a key with shipped rows,
/// and a keyed merge are never judged either. Only a type whose answer is a CLOSED set is: `bool`
/// answers `True` or `False`, `int` and `number` answer digits, `choice` answers one of the reprs
/// its own entry names.
///
/// THE WHOLE MUST IS JUDGED AS ONE PHRASE, the same `contains` [`answer_holds`] runs on the live
/// answer (`lookrun.rs`): the must holds only where it sits CONTIGUOUS in some answer the key can
/// give, so a must of answerable words no answer ever says adjacently — `30 default`,
/// `enabled liveseen`, `True default`, `True (override by delta)` — is refused here, with the
/// right form in the answer, and never written: the look would miss at every live version and the
/// row would reopen on it, which is the very failure this check exists to prevent.
fn setting_must_unholdable(key: &str, must: &str, names: &[String]) -> bool {
    if key.is_empty() || must.is_empty() {
        return false;
    }
    let (fleet, fab) = fleetd_store::settings::catalog::Catalog::shipped_merged_arcs();
    let Some(canon) = fleet.resolve_key(key) else {
        return fab.resolve_key(key).is_some();
    };
    let Some(entry) = fleet.entry(canon) else {
        return false;
    };
    // A key with no default of its own, a table of shipped rows, or a keyed merge answers words
    // this file cannot enumerate, so it is never judged.
    if entry.get("default").is_none()
        || entry.get("shipped_rows").is_some()
        || matches!(entry.get("keyed"), Some(fleetd_store::settings::val::Value::Bool(true)))
    {
        return false;
    }
    let values: Vec<Vec<Seg>> = match entry.get("type").and_then(|t| t.as_str()).unwrap_or("") {
        // A bool answers True or False, whole.
        "bool" => vec![vec![Seg::Lit("true".to_owned())], vec![Seg::Lit("false".to_owned())]],
        // A number answers digits.
        "int" => vec![vec![Seg::Hole(Hole::Int)]],
        "number" => vec![vec![Seg::Hole(Hole::Num)]],
        // A choice answers one of the reprs its own entry names (`'browser'`, quotes and all);
        // an entry with no choices answers nothing checkable.
        "choice" => {
            let said = entry.get("choices").and_then(|c| fleetd_store::settings::val::as_list(c)).unwrap_or(&[]);
            if said.is_empty() {
                return false;
            }
            said.iter().map(|w| vec![Seg::Lit(fleetd_store::settings::val::repr_py(w).to_lowercase())]).collect()
        }
        _ => return false,
    };
    !answer_can_hold(
        canon,
        must,
        &values,
        // A culture's layer never replaces an authority key's value, and never `fleet.culture` itself.
        fleet.authority_of(canon).is_none() && canon != "fleet.culture",
        fleet.is_cross_read(canon),
        fleet.other.as_deref().unwrap_or("fab"),
        fleet.read_at_start(canon),
        names,
    )
}

/// Whether some answer `fleet settings get KEY` can give holds `must` as ONE phrase — the same
/// `contains` [`answer_holds`] runs on the live answer, run here against every shape the answer
/// can take. Each shape is a template of fixed text and typed holes; the must holds when it
/// embeds in one contiguously, anywhere in the line — exactly what `answer_holds` asks of the
/// real answer.
fn answer_can_hold(key: &str, must: &str, values: &[Vec<Seg>], takes_culture: bool, cross_read: bool, other: &str, at_start: bool, names: &[String]) -> bool {
    let must = must.to_lowercase();
    let key = key.to_lowercase();
    for value in values {
        for src in source_variants(takes_culture, cross_read, other, values, names) {
            let mut template = vec![Seg::Lit(key.clone()), Seg::Lit(" = ".to_owned())];
            template.extend(value.iter().cloned());
            template.push(Seg::Lit(" (".to_owned()));
            template.extend(src.iter().cloned());
            if at_start {
                template.push(Seg::Lit(", read at start".to_owned()));
            }
            template.push(Seg::Lit(")".to_owned()));
            if holds(&template, &must) {
                return true;
            }
        }
    }
    false
}

/// Every `({source})` the answer can carry, as segments: the layer's own words (`default`,
/// `override`, `culture <name>` — the last only for a key no authority steers — and, for a key
/// the fleet catalog cross-reads, `<other> override`), the end a live timed write names
/// (` until <when>`), what stands after it (`, then ...`, `products.rs:685` — the same closed
/// set of values reprs it), and the note an ended timed write leaves on the layer beneath
/// (`; its timed words ended <when>, these stand`, `timed.rs:172`). `project <name> override`
/// is never one: the look's argv names no project.
fn source_variants(takes_culture: bool, cross_read: bool, other: &str, values: &[Vec<Seg>], names: &[String]) -> Vec<Vec<Seg>> {
    let mut out: Vec<Vec<Seg>> = Vec::new();
    // The note an expired timed write leaves on the layer beneath (`timed::ENDED`): it can stand
    // on `default`, `culture <name>` and `override` alike, never beside a live `until` (one
    // record is either live or ended, never both — `timed::view`).
    let with_ended = |base: Vec<Seg>| -> Vec<Seg> {
        let mut v = base;
        v.extend([
            Seg::Lit("; its timed words ended ".to_owned()),
            Seg::Hole(Hole::Ts),
            Seg::Lit(", these stand".to_owned()),
        ]);
        v
    };
    let timed = |base: &str| -> Vec<Vec<Seg>> {
        // `override` and `<other> override`: plain, with the ended note, a live `until`, and the
        // `until` that also says what stands after it (`, then the default <v>` or `, then <v>`).
        let mut v = vec![vec![Seg::Lit(base.to_owned())], with_ended(vec![Seg::Lit(base.to_owned())])];
        for then in [", then the default ", ", then "] {
            for value in values {
                let mut u = vec![Seg::Lit(format!("{base} until ")), Seg::Hole(Hole::Ts), Seg::Lit(then.to_owned())];
                u.extend(value.iter().cloned());
                v.push(u);
            }
        }
        v.push(vec![Seg::Lit(format!("{base} until ")), Seg::Hole(Hole::Ts)]);
        v
    };
    out.extend([vec![Seg::Lit("default".to_owned())], with_ended(vec![Seg::Lit("default".to_owned())])]);
    out.extend(timed("override"));
    if takes_culture {
        for name in names {
            out.push(vec![Seg::Lit("culture ".to_owned()), Seg::Lit(name.clone())]);
            out.push(with_ended(vec![Seg::Lit("culture ".to_owned()), Seg::Lit(name.clone())]));
        }
    }
    if cross_read {
        // The source names the sibling product the key is read from (`{other} override`).
        out.extend(timed(&format!("{other} override")));
    }
    out
}

/// Whether `must` embeds in one template: fixed text atom by atom, a hole taking one or more
/// characters of its own shape. The must may begin and end anywhere — `answer_holds` is a
/// substring test — so every position of the template is a place the must may start, a hole's
/// rest included (a must may begin inside the run a hole emits).
fn holds(template: &[Seg], must: &str) -> bool {
    // A literal is one atom per character; a hole is a first character it must take and a rest
    // it may keep taking or leave.
    enum Atom {
        Ch(char),
        HoleFirst(Hole),
        HoleRest(Hole),
    }
    let mut atoms = Vec::new();
    for seg in template {
        match seg {
            Seg::Lit(s) => atoms.extend(s.chars().map(Atom::Ch)),
            Seg::Hole(h) => {
                atoms.push(Atom::HoleFirst(*h));
                atoms.push(Atom::HoleRest(*h));
            }
        }
    }
    // states[p]: the must's next character may be emitted by atom p. A hole's rest may also be
    // left without emitting, so every position just past a HoleRest is live as well — the
    // ε-close is folded into each step by marking all positions a run of rests leads to.
    let n = atoms.len() + 1;
    let mut states = vec![true; n];
    for c in must.chars() {
        let mut next = vec![false; n];
        for (p, atom) in atoms.iter().enumerate() {
            if !states[p] {
                continue;
            }
            let takes = match atom {
                Atom::Ch(ch) => *ch == c,
                Atom::HoleFirst(h) | Atom::HoleRest(h) => h.holds(c),
            };
            if !takes {
                continue;
            }
            // A hole's rest that takes a character may keep the run or leave it: landing back on
            // the rest itself covers both (its ε-close marks the exit too). Anything else lands
            // just past its atom.
            let mut q = match atom {
                Atom::HoleRest(_) => p,
                _ => p + 1,
            };
            loop {
                next[q] = true;
                if q < atoms.len() && matches!(atoms[q], Atom::HoleRest(_)) {
                    q += 1;
                } else {
                    break;
                }
            }
        }
        states = next;
        if !states.iter().any(|s| *s) {
            return false;
        }
    }
    states.iter().any(|s| *s)
}

/// The right form a `setting` look whose must its own setting can never answer is told, or None for any look whose
/// setting CAN answer it. ONE wording, asked by the writer ([`check_at_write`]) and by the runner
/// ([`unholdable_look_not_run_text`]), so a stored look is told the same right form at run as at write.
fn unholdable_setting_right_form(kind: &str, key: &str, must: &str, names: &[String]) -> Option<String> {
    if !setting_look_is_unanswerable(kind, key, must, names) {
        return None;
    }
    Some(format!(
        "--look 'setting {key}' answers one line, `{key} = ` and then the value its own type allows, so --look-must \
         '{must}' can never be held: the look misses at every live version and the row reopens on it. Must a phrase \
         the answer CAN hold, or prove the row with a reading that answers what happened — --look 'count LEDGER \
         FIELD=VALUE since live SPAN' or --look 'event LEDGER FIELD=VALUE since live'."
    ))
}

pub fn unholdable_look_not_run_text(look: &Look) -> Option<String> {
    unholdable_look_not_run_text_in(look, &culture_names())
}

fn unholdable_look_not_run_text_in(look: &Look, names: &[String]) -> Option<String> {
    let key = look.args.first().map(String::as_str).unwrap_or("");
    let must = look.must.trim();
    let right_form = unholdable_setting_right_form(&look.kind, key, must, names)?;
    Some(format!(
        "NOT SEEN: the look was not run: {right_form} (the look as written: {})",
        describe(look)
    ))
}

/// The look a row carries, when it carries one: its kind, its checked arguments, and the words its answer must hold.
///
/// A row's `look` field holds the kind as its first word and the reading's arguments after it (written at filing or
/// correction from `--look 'KIND ARG'`). The kind must be one of [`READINGS`]; anything else reads as no look, so the
/// liveseen pass never runs it and the row keeps its own look by an agent.
pub fn look_of(row: &Map<String, Value>) -> Option<Look> {
    let id = row.get("id").and_then(Value::as_str)?.trim();
    let raw = row.get("look").and_then(Value::as_str)?.trim();
    if id.is_empty() || raw.is_empty() {
        return None;
    }
    let mut words = raw.split_whitespace();
    let kind = words.next()?.to_owned();
    if !is_reading(&kind) {
        return None;
    }
    let args: Vec<String> = words.map(str::to_owned).collect();
    let must = row.get("look_must").and_then(Value::as_str).unwrap_or("").trim().to_owned();
    Some(Look { id: id.to_owned(), kind, args, must })
}

/// The look a row carries, in the words the row was given it in: `KIND ARG`, or `KIND ARG holding "MUST"`.
///
/// `look_of` reads the row's own field, so its `kind` is whatever the row says, checked or not. This prints what the
/// row NAMES (`is_reading` and the reading's arguments are what [`check_at_write`] judged when the row was written),
/// so the surface shows the same words the reader will run, never a reading this program invented.
pub fn look_words(row: &Map<String, Value>) -> Option<String> {
    let look = look_of(row)?;
    let mut line = format!("{} {}", look.kind, look.args.join(" "));
    if !look.must.is_empty() {
        line.push_str(&format!(" holding \"{}\"", look.must));
    }
    Some(line)
}

/// Whether a row is the owner's own ask: the owner's rows are never looked, never closed by this runner.
pub fn is_owner_row(row: &Map<String, Value>, owners: &[String]) -> bool {
    let owner = row.get("owner").and_then(Value::as_str).map(str::trim).unwrap_or("");
    !owner.is_empty() && owners.iter().any(|o| o.eq_ignore_ascii_case(owner))
}

/// Every reading is either a CLI argv the program builds itself, an in-process question, or a read of one named
/// ledger over a checked window.
#[derive(Debug, PartialEq)]
pub(super) enum Reading {
    Cli(Vec<String>),
    /// A `fleet q` question, asked of the reader the mount hands in (see [`QuestionReader`]), never run as a child.
    Question(String),
    /// How many rows of a named ledger hold FIELD=VALUE in a window ending now. The window's length is checked;
    /// its first moment is the row's own live commit time, which the runner hands in at run time.
    Count(LedgerRead, Window),
    /// Whether anything happened on a named ledger since the row's commit went live. No fixed length: the window
    /// runs from the row's own live commit time to now.
    Event(LedgerRead),
}

/// A `count` reading's checked window: how long it is, and (when the row says `at most N`) the most cases that
/// answer "seen". The window's FIRST moment is not here: it is the row's own live commit time, which only the runner
/// knows, so a window that is not yet full is owed rather than answered.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Window {
    /// Seconds long.
    pub span: f64,
    /// The most cases the row says are seen (`at most N`); None when the row names no bound.
    pub at_most: Option<usize>,
}

/// A checked span word: `300s`, `24h`, `7d`, or a bare number of seconds ([`fleetd_infra::time::span_secs`]).
fn span_word(word: &str) -> Option<f64> {
    fleetd_infra::time::span_secs(word).filter(|s| *s <= 30.0 * 86_400.0)
}

/// A checked field name: [A-Za-z0-9_.-] only, at most 64 characters. No path, no shell word, no row text.
fn field_token(word: &str) -> Option<&str> {
    let b = word.as_bytes();
    let ok = (1..=64).contains(&b.len())
        && b[0].is_ascii_alphanumeric()
        && b.iter().all(|c| c.is_ascii_alphanumeric() || b".-_".contains(c));
    ok.then_some(word)
}

pub(super) fn reading_of(look: &Look) -> Option<Reading> {
    reading_of_in(look, &culture_names())
}

fn reading_of_in(look: &Look, names: &[String]) -> Option<Reading> {
    if look.must.trim().is_empty() {
        return None;
    }
    let name = look.args.first().map(String::as_str).unwrap_or("");
    if moment_look_is_a_state(&look.kind, name, &look.must) {
        return None;
    }
    if setting_look_is_unanswerable(&look.kind, name, &look.must, names) {
        return None;
    }
    checked_reading(&look.kind, look.args.iter().map(String::as_str))
}

fn checked_reading<'a>(kind: &str, mut args: impl Iterator<Item = &'a str>) -> Option<Reading> {
    let first = args.next()?;
    if matches!(kind, "setting" | "question") && args.next().is_some() {
        return None;
    }
    if matches!(kind, "count" | "event") {
        return ledger_reading(kind, first, &args.collect::<Vec<_>>());
    }
    match kind {
        // (1) setting KEY is VALUE: `fleet settings get KEY`, read live.
        "setting" => {
            let key = first;
            // A setting key is [a-z0-9_.] only (fault 4): no dash, no other letters.
            if key.is_empty() || !key.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'_') {
                return None;
            }
            Some(Reading::Cli(vec!["fleet".into(), "settings".into(), "get".into(), key.into()]))
        }
        // (2) question NAME of "fleet q" holds "TEXT": only a question `fleet q` already serves.
        "question" => {
            let name = first;
            // A question name is [a-z0-9-] only (fault 4): no other letters, and it must be one fleet q serves.
            if name.is_empty() || !name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-') {
                return None;
            }
            // Only questions fleet q already serves (fault 4): the list below is what fleet q answers today.
            const SERVED: &[&str] = &["asks", "bnw", "code-mode", "dissent", "feedback", "idle-seat", "lands", "lane-end", "lane-fill", "latch", "main", "mood", "orca-roll", "outbound", "pieces", "pulse", "pushes", "rapid-melds", "relaunch-watch", "reserve-park", "retro-complete", "seat-affects", "seat-harness", "seat-health", "seat-memory", "seat-wake", "sensors", "sessions", "stack", "stepins", "tagged", "threads", "trace", "waits", "width"];
            if !SERVED.contains(&name) {
                return None;
            }
            // The question is asked of its reader IN THE PROCESS, not run as `fleet q`: a child asks the server for a
            // seat key this look never carries (go/client/cmd/fleet/main.go:936-939), so a child can never answer one.
            Some(Reading::Question(name.into()))
        }
        _ => None,
    }
}

/// (3) and (4): the checked words of a `count` or `event` reading.
///
///   count LEDGER FIELD=VALUE since [live] SPAN [at most N]
///   event LEDGER FIELD=VALUE since live
///
/// Every word is checked here and nowhere else: the ledger is one of [`LEDGERS`], the FIELD is [`field_token`], the
/// VALUE is any words up to `since` (a refusal's own cell holds spaces), the SPAN is
/// [`span_word`], and `at most N` is a bounded count. No word ever reaches a shell, and no path is ever named by a
/// row: the row names a LEDGER and this file names its path.
fn ledger_reading(kind: &str, ledger: &str, rest: &[&str]) -> Option<Reading> {
    ledger_of(ledger)?;
    let at = rest.iter().position(|w| *w == "since")?;
    if at == 0 {
        return None;
    }
    let clause = &rest[..at];
    let split = clause.iter().position(|w| w.contains('='))?;
    // The FIELD=VALUE is ONE word (`reason=bypass:cant-tell.hub-cost`), and further words belong to the VALUE: a
    // refusal's own cell holds spaces: a cell of three words is still one VALUE.
    let (head, first_value) = clause[split].split_once('=').unwrap_or_default();
    let value = std::iter::once(first_value).chain(clause[split + 1..].iter().copied()).collect::<Vec<_>>().join(" ").trim().to_owned();
    let field = field_token(head)?;
    if value.is_empty() || value.chars().count() > crate::text::TEXT_MAX || !value.chars().all(|c| !c.is_control()) {
        return None;
    }
    let read = LedgerRead { ledger: ledger.to_owned(), field: field.to_owned(), value: value.to_owned() };
    let tail: &[&str] = &rest[at + 1..];
    let tail = if tail.first() == Some(&"live") { &tail[1..] } else { tail };
    match kind {
        "event" => (tail.is_empty()).then_some(Reading::Event(read)),
        "count" => {
            let (span, bound) = tail.split_first()?;
            let span = span_word(span)?;
            let at_most = match bound {
                [] => None,
                ["at", "most", n] => Some(n.parse::<usize>().ok().filter(|n| *n <= 1_000_000)?),
                _ => return None,
            };
            Some(Reading::Count(read, Window { span, at_most }))
        }
        _ => None,
    }
}

/// The answer of a run: (rc, stdout, stderr).
#[derive(Clone)]
pub struct Ran {
    pub rc: i32,
    pub out: String,
    pub err: String,
}

/// Why a question cannot be asked at all: the mount handed in no reader of it. Its own line, so the reason stays whole.
pub const NO_READER: &str = "no reader of this question is bound in this process";

/// The reader of one `fleet q` question, IN THE PROCESS: the very reader `fleet q` is served by (`fleetd_bones::Bones::cli`),
/// handed in at the mount beside the other seams. It reads only and needs no seat key, because it never leaves the
/// process. An `Err` is a look that COULD NOT RUN; an `Ok(Ran)` whose `rc` is not 0 is a run that RAN AND FAILED, and
/// never a miss of the row's words (fleet-democc-codex: native rc 4 carries no error text, so the code alone is not the verdict).
pub type QuestionReader = std::sync::Arc<dyn Fn(&str) -> Result<Ran, String> + Send + Sync>;

/// Ask the reader under `timeout`, the same bound a spawned child runs under: the read runs on ONE bounded worker the
/// look shares, so a projection that will not answer cannot hold the tick and the daemon cannot accumulate orphan
/// reads. Past the bound the look COULD NOT RUN with that reason whole, and the row stands owed for the next version.
///
/// The worker is fleetd-infra's own bounded-reader shape (`fleetd-infra/src/http.rs:137-159`): one thread, a bounded
/// request queue, an expired request dropped by the worker rather than queued forever, and a caller that waits its own
/// deadline and no longer.
pub fn ask_question(reader: &QuestionReader, name: &str, timeout: Duration) -> Result<Ran, String> {
    type Query = (QuestionReader, String, std::time::Instant, std::sync::mpsc::Sender<Result<Ran, String>>);
    static WORKER: std::sync::OnceLock<Result<std::sync::mpsc::SyncSender<Query>, std::io::Error>> =
        std::sync::OnceLock::new();
    let worker = WORKER.get_or_init(|| {
        let (send, requests) = std::sync::mpsc::sync_channel::<Query>(12);
        let spawned = std::thread::Builder::new().name("look-question".into()).spawn(move || {
            for (reader, name, end, reply) in requests {
                if std::time::Instant::now() >= end {
                    continue;
                }
                let _ = reply.send(reader(&name));
            }
        });
        spawned.map(|_| send).map_err(|e| std::io::Error::other(e.to_string()))
    });
    let send = match worker {
        Ok(send) => send,
        Err(e) => return Err(format!("the question worker is unavailable ({e})")),
    };
    let (reply_send, reply) = std::sync::mpsc::channel();
    let end = std::time::Instant::now() + timeout;
    send.try_send((reader.clone(), name.to_owned(), end, reply_send))
        .map_err(|_| "the question worker is unavailable or busy".to_owned())?;
    let left = (end - std::time::Instant::now()).max(Duration::ZERO);
    match reply.recv_timeout(left) {
        Ok(Ok(ran)) => Ok(ran),
        Ok(Err(why)) => Err(why),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Err(format!("the read overran its bound of {} s", timeout.as_secs())),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Err("the question worker ended mid-read".to_owned()),
    }
}

/// Whether the counting window is FULL at `now` for a row whose commit went live at `at`: the lead's keep — "a window
/// not yet full stays owed". A look whose window has not run its whole length says nothing, so it is left out and
/// tried again on a later pass.
pub fn window_full(now: f64, at: f64, window: &Window) -> bool {
    now.is_finite() && at.is_finite() && now >= at && now - at >= window.span
}

/// The words a `count` reading answers with: HOW MANY CASES THERE WERE, over the window it counted. The count is
/// always named, so "0 cases" reads as what it is — how many there were — and never as "good" (the lead's keep).
pub fn count_answer_text(window: &Window, from: f64, to: f64, cases: usize) -> String {
    format!(
        "cases: {cases} (window {} to {})",
        crate::clock::iso(from.max(to - window.span)),
        crate::clock::iso(to)
    )
}

/// The words an `event` reading answers with: how many cases there were since the row's commit went live, and the
/// minute of the newest. ZERO CASES IS NEVER A PASS: nothing having happened is not seen, never good.
pub fn event_answer_text(cases: usize, newest: Option<f64>) -> String {
    match (cases, newest) {
        (0, _) => "cases: 0 (nothing has happened since the row's commit went live)".to_owned(),
        (_, Some(at)) => format!("cases: {cases} (newest {})", crate::clock::iso(at)),
        (_, None) => format!("cases: {cases}"),
    }
}

/// The text of a look that COULD NOT RUN, with the reason whole: never the answer of a run that worked, and never a
/// verdict on what the row's question would have said. Such a look leaves the row owed and is tried again.
pub fn could_not_run_text(look: &Look, why: &str) -> String {
    format!("NOT SEEN: the look could not run: {why}: ran {}", describe(look))
}

/// A run that happened but answered nothing: its `rc` is not 0, so it is an execution failure, never a miss of the
/// row's words. The reason is the child's own words whole (`err`, then `out`), never the answer of a run that worked.
pub fn failed_run_text(look: &Look, ran: &Ran) -> String {
    let said = if ran.err.trim().is_empty() { ran.out.trim() } else { ran.err.trim() };
    let said = if said.is_empty() { "it said nothing".to_owned() } else { said.to_owned() };
    format!("NOT SEEN: the look could not run: exit {}: {said}: ran {}", ran.rc, describe(look))
}

/// Run one look through `argv`, confined to `cwd` and read only, under `timeout`. A look that cannot start or overruns
/// is a failed run with its reason. The child has no seat name and no key: every write that needs an identity is
/// refused by the server itself.
pub(super) fn run_look(argv: &[String], cwd: &Path, timeout: Duration) -> Result<Ran, String> {
    let Some((program, args)) = argv.split_first() else {
        return Err("the look is empty: nothing was run".into());
    };
    let mut cmd = Command::new(program);
    cmd.args(args);
    cmd.current_dir(cwd);
    // Fault 5: env_clear with PATH and HOME, as child.rs does elsewhere.
    cmd.env_clear();
    if let Ok(path) = std::env::var("PATH") {
        cmd.env("PATH", path);
    }
    if let Ok(home) = std::env::var("HOME") {
        cmd.env("HOME", home);
    }
    match capped(&mut cmd, None, timeout, OUTPUT_CAP) {
        Ok(ran) => {
            let rc = ran.status.map_or(124, |s| s.code().unwrap_or_else(|| -s.signal().unwrap_or(0)));
            Ok(Ran { rc, out: ran.out_text(), err: ran.err_text() })
        }
        Err(e) => Err(format!("cannot start the look: {e}")),
    }
}

/// Whether the answer holds `must` as ONE phrase (case-insensitive). An empty answer or a failed command is never a
/// pass: `rc` must be 0 and the answer must not be empty.
pub fn answer_holds(out: &str, rc: i32, must: &str) -> bool {
    if rc != 0 {
        return false;
    }
    let trimmed = out.trim();
    if trimmed.is_empty() {
        return false;
    }
    let must = must.trim();
    if must.is_empty() {
        return false; // fault 3: an empty must is refused, not a pass
    }
    trimmed.to_lowercase().contains(&must.to_lowercase())
}

/// The SEEN text the runner writes when the look answered: what was typed and what came back.
pub fn seen_text(look: &Look, ran: &Ran) -> String {
    let tail = ran.out.trim();
    let said = if tail.is_empty() { ran.err.trim() } else { tail };
    let must = look.must.trim().to_lowercase();
    let held: Vec<String> = said
        .lines()
        .filter(|line| !must.is_empty() && line.to_lowercase().contains(&must))
        .take(KEEP_LINES)
        .map(|line| line.trim().chars().take(KEEP_LINE_CHARS).collect())
        .collect();
    let said = if held.is_empty() {
        // A hold is a phrase anywhere in the answer, not necessarily on one line: keep the first bounded slice.
        said.chars().take(KEEP_LINE_CHARS).collect()
    } else {
        held.join("\n")
    };
    format!("SEEN: I ran {}, it said \"{}\"", describe(look), said)
}

/// The reason text the runner writes when the look did not answer: what was typed and why it did not hold.
pub fn reason_text(look: &Look, ran: &Option<Ran>, why: &str) -> String {
    let _ = ran;
    format!("NOT SEEN: the look did not answer: ran {}, {why}", describe(look))
}

/// The reading as the SEEN and the reason name it: its kind and its arguments, never a shell line.
fn describe(look: &Look) -> String {
    let mut s = look.kind.clone();
    if !look.args.is_empty() {
        s.push(' ');
        s.push_str(&look.args.join(" "));
    }
    s
}

/// The state root's temp folder for one look, created and returned. A look writes nothing outside it.
pub fn look_dir(root: &Path) -> std::io::Result<std::path::PathBuf> {
    let dir = root.join(".state/liveseen/look");
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Written {
    /// A comment was pushed: the answer is new on the row.
    Wrote,
    /// The row's newest `liveseen` comment already holds these exact words: nothing was written.
    Same,
    /// A guard refused the write (the row moved, ended, is an owner row, or already holds a proved SEEN): nothing was
    /// written and the look stands unmarked.
    Refused,
}

/// Append only to the same eligible native revision selected before the run. A repeat of the newest `liveseen` words
/// is not written again ([`Written::Same`]); a guard refusal leaves the look unmarked ([`Written::Refused`]).
/// native-only: the look's own write: the SEEN and the reason ride on the row as a comment, and only the native record stamps a row's rev and carries the comment under the record's writer lock (`r.full`/`publish`), as `notwhole.rs::reopen_stale` does; the pass's rows are `Tasks`' union view
pub(super) fn write_comment(root: &Path, settings: &Settings, owed: &super::liveseen::OwedLook, text: &str, now: f64) -> Result<Written, String> {
    use crate::record::{Expect, Record};
    use serde_json::json;
    let id = &owed.look.id;
    let by = LOOK_BY_PUB;
    let store = crate::custody::Store::open(root, settings);
    store.task_write(id, by, "comment", || {
        let mut rec = Record::open(root, settings.clone())?;
        rec.locked(|r| {
            let Some(current) = r.full(id)? else { return Ok((Written::Refused, false)) };
            if crate::union::task_row(&current).get("native_revision").and_then(Value::as_str) != Some(owed.revision.as_str())
                || super::row_ended(&current)
                || current.get("state").and_then(Value::as_str) == Some("ended")
                || is_owner_row(&current, &settings.owner_names)
                || look_of(&current).as_ref() != Some(&owed.look)
                || super::liveseen::has_proved_seen(&current, owed.at)
            {
                return Ok((Written::Refused, false));
            }
            // The same answer for the same row is written ONCE: when the newest `liveseen` comment already holds these
            // exact words, a new comment would only repeat it and push the row's real comments out of the five shown.
            if current
                .get("comments")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .rev()
                .find(|c| c.get("by").and_then(Value::as_str).unwrap_or("").trim() == by)
                .and_then(|c| c.get("text").and_then(Value::as_str))
                .is_some_and(|last| last == text)
            {
                return Ok((Written::Same, false));
            }
            // An identical answer before this commit or close is not evidence for this look.
            let mut next = current.clone();
            let comments = next.entry("comments").or_insert_with(|| json!([]));
            comments.as_array_mut().ok_or_else(|| format!("{id}: malformed comments"))?
                .push(json!({"by": by, "text": text, "at": now}));
            crate::verbs::stamp(&mut next, "comment", by, json!(text), now);
            let rev = next.get("rev").and_then(Value::as_u64).unwrap_or(0);
            next.insert("rev".into(), Value::from(rev + 1));
            next.insert("touched".into(), Value::from(now));
            r.publish(next, Expect::Row(&current))?;
            Ok((Written::Wrote, true))
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn row(id: &str, look: &str, must: &str) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("id".into(), json!(id));
        m.insert("look".into(), json!(look));
        m.insert("look_must".into(), json!(must));
        m
    }

    #[test]
    fn a_look_reads_its_kind_and_arguments_and_never_a_shell_line() {
        let look = look_of(&row("task/1", "setting tasks.work_default", "probe")).expect("a look");
        assert_eq!(look.kind, "setting");
        assert_eq!(look.args, vec!["tasks.work_default".to_string()]);
        assert_eq!(look.must, "probe");
        // A kind that is not one of the named readings reads as no look, so nothing runs it.
        assert!(look_of(&row("task/2", "sh -c rm -rf /", "x")).is_none(), "a shell line is not a reading");
        assert!(look_of(&row("task/3", "", "x")).is_none(), "an empty look reads as none");
    }

    #[test]
    fn argv_is_built_by_the_program_never_from_row_text() {
        let setting = look_of(&row("task/2", "setting tasks.work_default", "probe")).expect("a look");
        assert_eq!(reading_of(&setting), Some(Reading::Cli(vec!["fleet".into(), "settings".into(), "get".into(), "tasks.work_default".into()])));
        let question = look_of(&row("task/3", "question main", "GREEN")).expect("a look");
        assert_eq!(reading_of(&question), Some(Reading::Question("main".to_owned())));
        for valid in [&setting, &question] {
            let raw = format!("{} {}", valid.kind, valid.args[0]);
            assert!(check_at_write(&raw, &valid.must).is_ok(), "{raw}");
        }
        for (raw, must) in [
            ("setting", "x"), ("question", "x"), ("version", "x"),
            ("setting tasks.work_default-dash", "x"), ("question not-a-real-question", "x"),
            ("version not-a-sha", "x"), ("version 608e0b471d5a830b9308555164c9eb454787d26g", "x"),
            ("setting tasks.work_default extra", "x"), ("question main extra", "x"),
            ("version 608e0b471d5a830b9308555164c9eb454787d266 extra", "x"),
            ("question main", "  "), ("", "x"), ("unknown main", "x"),
            ("version 608e0b471d5a830b9308555164c9eb454787d266", "live"),
        ] {
            assert!(check_at_write(raw, must).is_err(), "accepted at write: {raw:?} {must:?}");
            let look = look_of(&row("task/5", raw, must));
            assert!(look.as_ref().and_then(reading_of).is_none(), "ran: {raw:?} {must:?}");
        }
        assert!(check_at_write("question idle-seat", "fleet-demoxc-qwen-2").is_err(), "a seat name on a moment reading is a state");
        assert!(check_at_write("question lane-fill", "fleet-demoxc-qwen-2").is_err());
        assert!(check_at_write("question idle-seat", "seat idle now").is_ok());
        assert!(check_at_write("question main", "fleet-demoxc-qwen-2").is_ok(), "all other looks are unchanged");
    }

    #[test]
    fn a_stored_moment_look_with_a_seat_name_is_not_run() {
        // The writer refuses it (the check the row's own must gets at write).
        assert!(check_at_write("question idle-seat", "fleet-demoxc-qwen-2").is_err());
        assert!(check_at_write("question lane-fill", "fleet-demoxc-qwen-2").is_err());
        // The runner does NOT run it: reading_of reads as no reading, so the look is never asked of the reader.
        let moment = look_of(&row("task/1", "question idle-seat", "fleet-demoxc-qwen-2")).expect("a look");
        assert!(reading_of(&moment).is_none(), "a stored moment look with a seat name must not run");
        let moment2 = look_of(&row("task/2", "question lane-fill", "fleet-demoxc-qwen-2")).expect("a look");
        assert!(reading_of(&moment2).is_none(), "a stored moment look with a seat name must not run");
        // must not change: rows written rightly still run.
        let phrase = look_of(&row("task/3", "question idle-seat", "seat idle now")).expect("a look");
        assert_eq!(reading_of(&phrase), Some(Reading::Question("idle-seat".to_owned())), "a phrase must still run");
        let other = look_of(&row("task/4", "question main", "fleet-demoxc-qwen-2")).expect("a look");
        assert_eq!(reading_of(&other), Some(Reading::Question("main".to_owned())), "an all-other look is unchanged");
        let setting = look_of(&row("task/5", "setting tasks.work_default", "probe")).expect("a look");
        assert_eq!(reading_of(&setting), Some(Reading::Cli(vec!["fleet".into(), "settings".into(), "get".into(), "tasks.work_default".into()])));
    }

    #[test]
    fn an_empty_answer_or_a_failed_command_is_never_a_pass() {
        assert!(!answer_holds("", 0, "x"), "an empty answer is no pass");
        assert!(!answer_holds("anything", 1, "anything"), "a failed command is no pass");
        assert!(answer_holds("it said True", 0, "True"));
        assert!(answer_holds("it said TRUE", 0, "true"), "case-insensitive");
        // Fault 3: an empty must is refused, not a pass.
        assert!(!answer_holds("it said True", 0, ""), "an empty must is refused");
        assert!(!answer_holds("it said False", 0, "True"));
        assert!(!answer_holds("green then red", 0, "green red"));
    }

    #[test]
    fn the_seen_and_the_reason_name_the_reading_not_a_shell_line() {
        let look = look_of(&row("task/1", "setting tasks.work_default", "probe")).expect("a look");
        let ran = Ran { rc: 0, out: "tasks.work_default = probe".into(), err: String::new() };
        let seen = seen_text(&look, &ran);
        assert!(seen.starts_with("SEEN: I ran setting tasks.work_default, it said"), "{seen}");
        assert!(seen.contains("tasks.work_default = probe"), "{seen}");
        let reason = reason_text(&look, &None, "the answer did not hold");
        assert!(reason.starts_with("NOT SEEN: the look did not answer: ran setting tasks.work_default"), "{reason}");
        let mood = look_of(&row("task/6", "question mood", "project-b")).expect("a look");
        let long_line = "project-b ".repeat(80);
        let ran = Ran {
            rc: 0,
            out: format!("other project noise\n{long_line}\nproject-b again\nmore noise\nthird project-b line\nfourth project-b line"),
            err: String::new(),
        };
        let seen = seen_text(&mood, &ran);
        assert!(seen.contains("project-b again"), "{seen}");
        assert!(seen.contains("third project-b line"), "{seen}");
        assert!(!seen.contains("other project noise") && !seen.contains("more noise") && !seen.contains("fourth"), "{seen}");
        assert!(seen.chars().count() < long_line.chars().count() + 40, "one line is capped at 300: {}", seen.chars().count());
        // On a MISS only the reason: never any text of the answer, which can name other projects.
        let ran = Ran { rc: 0, out: "another project's news".into(), err: String::new() };
        let reason = reason_text(&mood, &Some(ran), "the answer did not hold the words its row names");
        assert!(reason.starts_with("NOT SEEN: the look did not answer: ran question mood"), "{reason}");
        assert!(!reason.contains("another project"), "{reason}");
    }

    #[test]
    fn a_setting_looks_must_is_judged_by_the_answer_the_setting_really_gives() {
        let names: Vec<String> = ["arc", "newsroom", "plain"].iter().map(|s| s.to_string()).collect();
        // (look, must, should the door that writes the row take it?)
        let rows: &[(&str, &str, bool)] = &[
            // The plant the cure is for: a bool answers True or False, and never these words.
            ("setting tasks.liveseen.enabled", "planted-miss-15221", false),
            // What the answer really says, and what the old door took and the look really held: `tasks.liveseen.enabled
            // = True (default)` measured on live, `stack.look_s = 30 (default)` from the product's own answer shape.
            ("setting tasks.liveseen.enabled", "True", true),
            ("setting tasks.liveseen.enabled", "true", true),
            ("setting tasks.liveseen.enabled", "tasks.liveseen.enabled = True", true),
            ("setting tasks.liveseen.enabled", "True (default)", true),
            ("setting tasks.liveseen.enabled", "(default)", true),
            ("setting tasks.liveseen.enabled", "False", true),
            ("setting tasks.liveseen.enabled", "False (default)", true),
            // A word of the key itself: the answer line always carries the key, so `enabled` is held by it
            // (`answer_holds` holds a must as a phrase anywhere in the answer).
            ("setting tasks.liveseen.enabled", "enabled", true),
            ("setting tasks.liveseen.enabled", "liveseen.enabled", true),
            ("setting tasks.liveseen.enabled", "tasks.liveseen", true),
            ("setting stack.look_s", "look_s", true),
            // A multi-word must with one answerable word beside a word the answer cannot carry: `answer_holds` holds
            // the WHOLE phrase, so this never holds and the row would reopen forever — refused at write.
            ("setting tasks.liveseen.enabled", "True planted-miss", false),
            ("setting stack.look_s", "30 planted-miss", false),
            ("setting stack.look_s", "30", true),
            ("setting stack.look_s", "30 (default)", true),
            // The must is ONE PHRASE the whole answer holds, never a bag of words it carries
            // somewhere: `30 default` needs the two words ADJACENT, and no answer of this key ever
            // says them so — `30 (default)` yes, `30 default` never (the look missed at every live
            // version and the row reopened on it: the failure this check exists to prevent).
            ("setting stack.look_s", "30 default", false),
            // What DOES hold beside it: the key's own line, the `=` and the value, a lone tag, and
            // the `, then the default 30` a live end's answer says after its `until`.
            ("setting stack.look_s", "= 30", true),
            ("setting stack.look_s", "(default)", true),
            ("setting stack.look_s", "default", true),
            ("setting stack.look_s", "default 30", true),
            ("setting stack.look_s", "then the default 30", true),
            ("setting stack.look_s", "stack.look_s = 30 (default)", true),
            ("setting stack.look_s", "stack.look_s", true),
            // An `int` answers integer digits, but a timed end's own ISO text can carry a `.`
            // (a fractional second), so `30.5` is a phrase SOME answer can hold — the safe side
            // is to stand it, never to refuse what a hole could carry.
            ("setting stack.look_s", "30.5", true),
            ("setting stack.look_s", "-30", true),
            // A bool's value is ONE word: `True default` and `true false` need two value words
            // adjacent, which no answer of this key ever says.
            ("setting tasks.liveseen.enabled", "True default", false),
            ("setting tasks.liveseen.enabled", "true false", false),
            ("setting tasks.liveseen.enabled", "enabled liveseen", false),
            ("setting tasks.liveseen.enabled", "= True", true),
            ("setting tasks.liveseen.enabled", "then true", true),
            // A key only fab's catalog knows: `fleet settings get` answers "not a settings key"
            // (rc 1, nothing on stdout), so no must can ever hold it.
            ("setting disk.work_refuse_pct", "97", false),
            // A `was` alias resolves to its canon's line, which never carries the alias's own name:
            // `carry.hook_chars_max` reads as `compaction.block_chars = 14000 (default)`.
            ("setting carry.hook_chars_max", "compaction.block_chars = 14000", true),
            ("setting carry.hook_chars_max", "14000", true),
            ("setting carry.hook_chars_max", "carry.hook_chars_max", false),
            // A non-authority key can answer `culture <name>` — `inject.enabled` answers
            // `inject.enabled = True (culture arc)` live — so a must of the culture's name stands.
            ("setting inject.enabled", "culture arc", true),
            ("setting inject.enabled", "inject.enabled = True (culture arc)", true),
            // An authority key takes no culture layer, so the same words are unholdable there.
            ("setting tasks.work_default", "culture arc", false),
            // A `choice` key quotes its value (`console.voice_tts = 'auto'` measured live): the
            // quotes are marks the answer puts around a word, not part of the word, so a must of the
            // quoted value — or of any choice it names — is held. A word no choice names is not.
            ("setting console.voice_tts", "'auto'", true),
            ("setting console.voice_tts", "voice_tts = 'auto'", true),
            ("setting console.voice_tts", "'auto' (default)", true),
            ("setting console.voice_tts", "kokoro", true),
            ("setting console.voice_tts", "'browser'", false),
            // `override by delta` needs a keyed or words merge no judged type has, so the whole
            // phrase can never hold even though every word of it is a word an answer carries.
            ("setting tasks.liveseen.enabled", "True (override by delta)", false),
            // `, read at start` is said only of a key read once at start; this one is not.
            ("setting stack.look_s", "read at start", false),
            // A key the catalogs do not know, and a type that answers open words: never judged.
            ("setting some.project.key", "planted-miss-15221", true),
            ("setting land.next.projects", "fleet", true),
            // The other readings are untouched by this check.
            ("question main", "GREEN", true),
            ("count friction reason=x since live 24h", "1 cases", true),
        ];
        let mut wrong: Vec<String> = Vec::new();
        for (look, must, want) in rows {
            let got = check_at_write_in(look, must, &names).is_ok();
            if got != *want {
                wrong.push(format!("check_at_write({look:?}, {must:?}) took it: {got}, the answer wants: {want}"));
            }
            // A look the door takes must still RUN: reading_of answers it, so it is never read as no reading.
            if *want {
                let l = look_of(&row("task/1", look, must)).expect("a look");
                if reading_of_in(&l, &names).is_none() {
                    wrong.push(format!("reading_of({look:?} holding {must:?}) reads as no reading, so it is never run"));
                }
            }
        }
        // A refused look reads as no reading at run too, so the runner never runs it and never writes a plain NOT SEEN.
        let plant = look_of(&row("task/2", "setting tasks.liveseen.enabled", "planted-miss-15221")).expect("a look");
        assert!(reading_of(&plant).is_none(), "a look its setting can never answer must not run");
        // What stands right beside it, right before and after: every other reading is untouched.
        assert!(check_at_write("question idle-seat", "seat idle now").is_ok(), "a moment look with a phrase still stands");
        assert!(check_at_write("question idle-seat", "fleet-demoxc-qwen-2").is_err(), "a moment look with a seat name is still refused");
        assert!(check_at_write("setting tasks.work_default", "probe").is_ok(), "all other looks are unchanged");
        assert!(check_at_write_row("setting tasks.liveseen.enabled", "").is_ok(), "a row with no must keeps its look");
        assert!(check_at_write_row("question idle-seat", "").is_ok(), "a moment look with no must keeps its look");
        assert!(check_at_write_row("setting tasks.liveseen.enabled", "True (default)").is_ok());
        assert!(check_at_write_row("setting tasks.liveseen.enabled", "planted-miss-15221").is_err(), "a row's own must is still judged");
        assert!(check_at_write_row("sh -c rm -rf /", "").is_err(), "the reading itself is always judged");
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    #[test]
    fn a_must_of_a_culture_the_release_lists_holds_and_an_unlisted_one_still_widens_nothing() {
        let d = std::env::temp_dir().join(format!("lookrun-culture-names-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let release = d.join("release");
        let global = d.join("_global");
        for dir in [
            release.join("culture").join("plain"),
            release.join("contrib").join("cultures").join("arc"),
            release.join("contrib").join("cultures").join("night-shift"),
            // Installed on this host under the fleet home's `cultures/`, likewise in no hand list.
            global.join("cultures").join("installed-culture"),
        ] {
            std::fs::create_dir_all(&dir).unwrap();
        }
        let names = fleetd_store::settings::products::culture_names(Some(&global), Some(&release));
        assert!(names.iter().any(|n| n == "night-shift"), "the release's own list names it: {names:?}");
        assert!(names.iter().any(|n| n == "installed-culture"), "the home's installed layer names it: {names:?}");
        // The write door takes a must of either, at both doors, and the runner still runs the look it wrote.
        for must in ["culture night-shift", "culture installed-culture", "inject.enabled = True (culture night-shift)"] {
            assert!(check_at_write_in("setting inject.enabled", must, &names).is_ok(), "held: {must}");
            assert!(check_at_write_row_in("setting inject.enabled", must, &names).is_ok(), "held at the row door: {must}");
            let l = look_of(&row("task/9", "setting inject.enabled", must)).expect("a look");
            assert!(reading_of_in(&l, &names).is_some(), "still runs: {must}");
        }
        // A culture NO dir answers is still refused: the hole did not widen to any word. (`culture night` would
        // hold — it is a phrase of `culture night-shift`'s own answer — so the refused ones name nothing real.)
        for must in ["culture not-a-culture", "culture midnight", "night-shift (culture)"] {
            assert!(check_at_write_in("setting inject.enabled", must, &names).is_err(), "widened: {must}");
            let l = look_of(&row("task/9", "setting inject.enabled", must)).expect("a look");
            assert!(reading_of_in(&l, &names).is_none(), "ran an unholdable must: {must}");
        }
        let refused = look_of(&row("task/9", "setting inject.enabled", "culture not-a-culture")).expect("a look");
        assert!(unholdable_look_not_run_text_in(&refused, &names).is_some(), "the row is told the right form");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_stored_setting_look_its_own_setting_can_never_answer_is_not_run_and_is_told_the_right_form() {
        let plant = look_of(&row("task/2", "setting tasks.liveseen.enabled", "planted-miss-15221")).expect("a look");
        let told = unholdable_look_not_run_text(&plant).expect("the row is told the right form");
        assert!(told.starts_with("NOT SEEN: the look was not run:"), "{told}");
        assert!(told.contains("--look-must 'planted-miss-15221' can never be held"), "{told}");
        assert!(told.contains("the look as written: setting tasks.liveseen.enabled"), "{told}");
        // What stands right beside it: a look whose setting CAN answer is never told it can never be held.
        for must in ["True", "True (default)", "(default)", "False"] {
            let l = look_of(&row("task/3", "setting tasks.liveseen.enabled", must)).expect("a look");
            assert!(unholdable_look_not_run_text(&l).is_none(), "told it can never be held: {must}");
        }
        let num = look_of(&row("task/4", "setting stack.look_s", "30 (default)")).expect("a look");
        assert!(unholdable_look_not_run_text(&num).is_none(), "a number setting's own answer is told it can never be held");
        // The same judgment at run as at write: `30 default` is a bag of two answerable words that no ONE
        // answer ever holds as a phrase, so a stored look carrying it is told the right form, not run.
        let phrase = look_of(&row("task/6", "setting stack.look_s", "30 default")).expect("a look");
        let told = unholdable_look_not_run_text(&phrase).expect("told the right form");
        assert!(told.contains("--look-must '30 default' can never be held"), "{told}");
        // Every other reading is untouched: the runner keeps its generic reason for them.
        let other = look_of(&row("task/5", "question main", "GREEN")).expect("a look");
        assert!(unholdable_look_not_run_text(&other).is_none());
    }

    #[test]
    fn owner_rows_are_never_looked() {
        let owners = vec!["owner-seat".to_string()];
        let mut mine = row("task/1", "setting tasks.work_default", "probe");
        mine.insert("owner".into(), json!("owner-seat"));
        assert!(is_owner_row(&mine, &owners));
        let mut other = row("task/2", "setting tasks.work_default", "probe");
        other.insert("owner".into(), json!("other-seat"));
        assert!(!is_owner_row(&other, &owners));
    }
}