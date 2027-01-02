//! The gc loop's `his-asks` step: the file behind the console page of what the owner asked, written by a clock.
//!
//! THE FILE. `<global>/.state/his-asks.jsonl`, mode 600, one JSON row per ask, the last row of an id winning. A row is
//! `{v, id, at, records, project, seat, gist, state, task, evidence, missing, by, ts}`. `state` is one of seven words:
//! `works`, `built`, `work`, `waits`, `answered`, `dropped`, `nobody`.
//!
//! WHAT GOES IN IT, AND WHAT DOES NOT. His words stay in the record of his words and on the hub. The file carries the
//! GIST — at most 15 plain words — and never a test, a commit, a job or a room; nothing of his words leaves the hub.
//!
//! THE SEED. The step begins with the rows of the newest `his-asks*.tsv` of the fleet dir's journal dir, one row each,
//! its word mapped by the contract's own key: SEEN works, LANDED built, WORK work, HIS waits, OFF and DROPPED dropped,
//! FORGOTTEN and UNKNOWN nobody. The seed runs once, when the file is missing, empty or does not read; after that the
//! file is the record and the clock keeps it true.
//!
//! NOTHING IS FILED WITHOUT A JUDGEMENT. A word is an ask only when a model of another family says so, and the gist is
//! the model's, never his own first words: the file carries the gist only. The judgement goes through the routes of
//! `inject.aftlog_model` and the front's own composition (`superfan::ask_route`, the aftlog judge's door), which holds
//! no key of its own. TWO CALLS: the words alone are asked whether it is an ask, and only a yes is given the OPEN gists
//! already on the page, so that one on an ask that is there comes back as `same ID` and joins that row. No route or no
//! answer: the cursor stays before that word and the next pass asks again, at most `ASK_PER_PASS` words a pass.

use crate::atomic_write_bytes;
use fleetd_infra::ownerwords::{of_another, private, record_path};
use fleetd_tasks::record;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// The step's name in `ALL_STEPS` and the gc verb's `--step` list.
pub const STEP: &str = "his-asks";
/// The file, beside the rest of the global state.
pub const FILE_NAME: &str = "his-asks.jsonl";
/// The cursor, beside the file it reads.
pub const CURSOR_NAME: &str = "his-asks-cursor.json";
/// What every judged word got, beside the cursor: one appended row per ask of the model — `ask`, `remark`, `same` or `no-answer` — with the route that answered.
pub const VERDICTS_NAME: &str = "his-asks-verdicts.jsonl";
/// What a row's `by` says when a hand filed it or read it onto a task, and not the clock.
const HAND: &str = "read-by-hand";
/// The journal dir this step begins with, under the fleet dir (`<global>`'s parent), and the name rule of the file in
/// it: the newest `his-asks*.tsv`. The rule, not one day's file: a new census of his asks lands beside the old one and
/// the step reads the newest.
pub const SEED_JOURNAL_DIR: &str = "journal";
pub const SEED_PREFIX: &str = "his-asks";
/// One row's shape.
pub const V: u32 = 1;
/// A gist is at most this many plain words.
pub const GIST_WORDS: usize = 15;

/// The seven words; the first six are the census's.
pub const STATES: [&str; 7] = ["works", "built", "work", "waits", "dropped", "nobody", "answered"];

/// The journal tsv's word for a row, to the contract's six.
pub fn word(tsv_state: &str) -> &'static str {
    match tsv_state.trim() {
        "SEEN" => "works",
        "LANDED" => "built",
        "WORK" => "work",
        "HIS" => "waits",
        "OFF" | "DROPPED" => "dropped",
        // FORGOTTEN and UNKNOWN, and any word this step has not been told: nobody has it, said plainly.
        _ => "nobody",
    }
}

/// The stable 12-hex id of one ask: the record ids it was filed from, in order. The same words always name the same id,
/// so a second reading of the same record joins the row instead of adding one.
pub fn ask_id(records: &[String]) -> String {
    let joined = records.join(",");
    fleetd_infra::crypto::sha256_hex(joined.as_bytes()).chars().take(12).collect()
}

/// How much of a record id joins a census token: the census's own column holds the first eight characters of the
/// id.
pub const JOIN_PREFIX: usize = 8;

/// Whether two names of a record mean the same one: a row holds the whole id or the census's first eight characters.
fn joins(one: &str, other: &str) -> bool {
    one.get(..JOIN_PREFIX).is_some_and(|p| other.get(..JOIN_PREFIX) == Some(p))
}

/// Whether a gist says nothing: every word of it is a bare token of eight or more hex characters, as an id is.
///
/// THE WHOLE CLASS: the writer refuses to file one ( [`parse_verdict`] ), and the reader never shows one ( [`token_gist`]
/// in fleetd-console): a gist filed before that refusal — by a live release that predates it — is not his ask to read,
/// so the page hides it rather than print an id where the ask belongs. One predicate, read by both, so the writer never
/// files what the reader hides.
pub fn token_gist(gist: &str) -> bool {
    let words: Vec<&str> = gist.split_whitespace().collect();
    !words.is_empty()
        && words.iter().all(|w| w.len() >= 8 && w.chars().all(|c| c.is_ascii_hexdigit()))
}

/// Whether a gist is the prompt's own placeholder echoed back: the question says "answer: ask <at most 15 plain words saying what he wants>" and the reader answered the angle brackets instead of the words.
///
/// NOT the reader's class: fleetd-console hides only what [`token_gist`] holds, so a placeholder is repaired by the
/// clock where it stands rather than hidden from the page.
fn placeholder_gist(gist: &str) -> bool {
    let words: Vec<&str> = gist.split_whitespace().collect();
    // THE WHOLE GIST STANDS INSIDE ONE PAIR OF BRACKETS: "<30-40 lanes should be active right now; report as bug>"
    // held the prompt's own words with his inside them, and the reader answered the brackets and not the words.
    if words.len() > 1
        && words.first().is_some_and(|w| w.starts_with('<'))
        && words.last().is_some_and(|w| w.ends_with('>'))
        && gist.matches('<').count() == 1 && gist.matches('>').count() == 1
    {
        return true;
    }
    // AND A BRACKET THAT STANDS AT THE FRONT OF THE GIST, or after the reader's own `same`, and closes at a word break.
    let bracket = |w: &str| {
        let Some(rest) = w.strip_prefix('<') else { return false };
        let Some(close) = rest.find('>') else { return false };
        !rest[..close].contains('<') && (close + 1 == rest.len() || rest[close + 1..].starts_with(char::is_whitespace))
    };
    if words.first().is_some_and(|w| bracket(w)) || (words.first() == Some(&"same") && words.get(1).is_some_and(|w| bracket(w))) {
        return true;
    }
    // And the prompt's own shape deeper in the gist: `the <at most 15 plain words saying the ask>`, a `<` at a token
    // start immediately followed by an ASCII letter and closed by `>` with no nested `<` between.
    let bytes = gist.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if b != b'<' { continue; }
        let at_word_start = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
        let next_is_alpha = bytes.get(i + 1).is_some_and(u8::is_ascii_alphabetic);
        if at_word_start && next_is_alpha {
            let rest = &gist[i + 1..];
            if let Some(close) = rest.find('>') {
                if !rest[..close].contains('<') {
                    return true;
                }
            }
        }
    }
    false
}

/// The words of an ask, with the id a reader baked in front of them taken off.
fn gist_words(gist: &str) -> String {
    let mut words = gist.split_whitespace();
    let Some(first) = words.next() else { return String::new() };
    // The id the reader was shown, whether it stands apart from the words or has the colon of the prompt glued to it.
    let head: String = first.chars().take_while(|c| c.is_ascii_hexdigit()).collect();
    let after: &str = &first[head.len()..];
    let is_id = head.len() >= JOIN_PREFIX && after.chars().all(|c| ",:;-=–—".contains(c));
    if !is_id {
        return gist.trim().to_string();
    }
    // The reader writes the id and the words of the ask it was shown apart by a colon, a dash or a comma.
    let mut rest: Vec<&str> = words.collect();
    if matches!(rest.first(), Some(sep) if matches!(*sep, ":" | "," | "-" | "—" | "–")) {
        rest.remove(0);
    }
    let stripped = rest.join(" ");
    if stripped.is_empty() { gist.trim().to_string() } else { stripped }
}

/// Whether a gist says nothing of what he asked: a bare token (an id where a sentence belongs) or the prompt's own
/// placeholder. Both go back to a reader, and neither is offered as an ask to be the same as.
fn says_nothing(gist: &str) -> bool {
    token_gist(gist) || placeholder_gist(gist)
}

/// The stamp the clock begins at: the end of the UTC day the census covers, which is the newest date of its rows. What
/// lies before is the census's, not the clock's: a first pass that began at byte 0 would file every older word of his
/// as an ask nobody has.
pub fn census_from(dates: &[String]) -> String {
    match dates.iter().filter(|d| d.len() == 10).map(|d| d.as_str()).max() {
        Some(newest) => format!("{newest}T23:59:59Z"),
        None => String::new(),
    }
}

/// One row of the file, as the page reads it.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Row {
    pub v: u32,
    pub id: String,
    /// His first word on it, or the one that opened it again after it was over ([`join_word`]).
    pub at: String,
    /// Every record id of his words that make this one ask.
    pub records: Vec<String>,
    pub project: String,
    pub seat: String,
    pub gist: String,
    pub state: String,
    /// `task/N`, or empty when no task names it.
    pub task: String,
    pub evidence: String,
    pub missing: String,
    /// Who wrote the row: `gc:his-asks` for a seeded row, and what a new row was filed by.
    pub by: String,
    pub ts: f64,
    #[serde(default)]
    pub card: String,
    #[serde(default)]
    pub same: String,
    /// What must be finished before all he ordered is done; empty where he asked for one thing ([`stand_whole`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parts: Vec<Part>,
}

/// One part of an order: what it is in plain words, and the task that does it, empty while none does.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Part {
    pub what: String,
    #[serde(default)]
    pub task: String,
}

impl Part {
    fn new(what: String) -> Self { Self { what, task: String::new() } }
}

impl Row {
    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or_else(|_| json!({}))
    }
}

/// The file's path.
pub fn file_path(global: &Path) -> PathBuf {
    global.join(".state").join(FILE_NAME)
}

fn cursor_path(global: &Path) -> PathBuf {
    global.join(".state").join(CURSOR_NAME)
}

/// Every row the file holds, in the order it wrote them. Empty when the file is missing or does not read.
pub fn read(global: &Path) -> Vec<Row> {
    // fail-open-allow: the file is this step's own output; a file that does not read means it holds nothing to restate.
    let Ok(bytes) = fleetd_infra::fs::read_regular(&file_path(global)) else { return Vec::new() };
    String::from_utf8_lossy(&bytes)
        .lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(|l| serde_json::from_str::<Row>(l).ok())
        .collect()
}

/// Write the rows, the last row of an id winning, mode 600.
pub fn write(global: &Path, rows: &[Row]) -> Result<(), String> {
    let mut last: BTreeMap<String, Row> = BTreeMap::new();
    for row in rows {
        last.insert(row.id.clone(), row.clone());
    }
    let mut body = String::new();
    for row in last.values() {
        body.push_str(&row.to_value().to_string());
        body.push('\n');
    }
    atomic_write_bytes(&file_path(global), body.as_bytes()).map_err(|e| format!("{}: {e}", file_path(global).display()))
}

/// The newest `his-asks*.tsv` under a project's journal dir of the fleet dir, and its bytes. The walk is two levels and
/// no deeper: each project of the fleet dir, its `journal` dir, the census files in it. The read carries its own error
/// out: a journal dir that does not read is named, never taken for an empty one.
fn seed_source(global: &Path) -> Result<(PathBuf, String), String> {
    let fleet = global.parent().unwrap_or(global);
    let mut best: Option<(PathBuf, std::time::SystemTime)> = None;
    let projects = std::fs::read_dir(fleet).map_err(|e| format!("{STEP}: the fleet dir {} does not read: {e}", fleet.display()))?;
    for project in projects.flatten() {
        if !project.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            continue;
        }
        let dir = project.path().join(SEED_JOURNAL_DIR);
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if !(name.starts_with(SEED_PREFIX) && name.ends_with(".tsv")) {
                continue;
            }
            let path = entry.path();
            let mtime = entry.metadata().ok().and_then(|m| m.modified().ok()).unwrap_or(std::time::SystemTime::UNIX_EPOCH);
            if best.as_ref().map(|(_, m)| mtime > *m).unwrap_or(true) {
                best = Some((path, mtime));
            }
        }
    }
    let (path, _) = best.ok_or_else(|| format!("{STEP}: no {SEED_PREFIX}*.tsv under a {SEED_JOURNAL_DIR} dir of {}", fleet.display()))?;
    let bytes = fleetd_infra::fs::read_regular(&path).map_err(|e| format!("{STEP}: {} does not read: {e}", path.display()))?;
    Ok((path, String::from_utf8_lossy(&bytes).into_owned()))
}

/// The journal tsv's rows, header dropped, each split into its fields. A row that does not hold seven fields is skipped
/// and named, so a malformed line never silently drops an ask.
fn seed_rows(global: &Path, bad: &mut Vec<String>) -> Vec<Value> {
    let (_seed, text) = match seed_source(global) {
        Ok(found) => found,
        Err(why) => {
            bad.push(why);
            return Vec::new();
        }
    };
    let mut lines = text.lines().filter(|l| !l.trim().is_empty());
    lines.next(); // the header: date, records, project, ask, state, evidence, missing
    let mut out = Vec::new();
    for (n, line) in lines.enumerate() {
        let f: Vec<&str> = line.split('\t').collect();
        if f.len() != 7 {
            bad.push(format!("{STEP}: journal line {} holds {} fields, not 7; not filed", n + 2, f.len()));
            continue;
        }
        let records: Vec<String> = f[1].split(|c: char| c.is_whitespace() || c == ',').filter(|t| !t.is_empty()).map(str::to_string).collect();
        out.push(json!({
            "date": f[0], "records": records, "project": f[2], "gist": f[3],
            "state": word(f[4]), "tsv_state": f[4], "evidence": f[5], "missing": f[6],
        }));
    }
    out
}

/// A journal date to an ISO stamp, the year taken from the newest row's date when it is short.
fn iso_date(day: &str, year: &str) -> String {
    let d = day.trim();
    if d.len() == 10 && d.starts_with("20") {
        return format!("{d}T00:00:00Z");
    }
    format!("{year}-{d}T00:00:00Z")
}

/// Seed the file from the journal tsv when it holds nothing. Returns the rows written, and the lines it could not read.
pub fn seed(global: &Path, now: f64) -> Result<(usize, Vec<String>), String> {
    let mut bad = Vec::new();
    let rows = seed_rows(global, &mut bad);
    if rows.is_empty() {
        return Err(format!("{STEP}: the journal tsv held no row"));
    }
    let year = rows.iter().filter_map(|r| r["date"].as_str()).filter(|d| d.len() == 10).max().map(|d| &d[0..4]).unwrap_or("2026");
    let mut out = Vec::with_capacity(rows.len());
    for r in &rows {
        let records = r["records"].as_array().cloned().unwrap_or_default();
        let records: Vec<String> = records.iter().filter_map(Value::as_str).map(str::to_string).collect();
        let day = r["date"].as_str().unwrap_or_default();
        out.push(Row {
            v: V,
            id: ask_id(&records),
            at: iso_date(day, year),
            records,
            project: r["project"].as_str().unwrap_or("").to_string(),
            seat: String::new(),
            gist: r["gist"].as_str().unwrap_or("").to_string(),
            state: r["state"].as_str().unwrap_or("nobody").to_string(),
            task: String::new(),
            evidence: r["evidence"].as_str().unwrap_or("").to_string(),
            missing: r["missing"].as_str().unwrap_or("").to_string(),
            by: format!("gc:{STEP}"),
            ts: now,
            card: String::new(),
            same: String::new(),            parts: Vec::new(),
        });
    }
    let n = out.len();
    write(global, &out)?;
    // The clock begins at the end of the day the census covers: what lies before its newest date is the census's own.
    let dates: Vec<String> = rows.iter().filter_map(|r| r["date"].as_str()).map(str::to_string).collect();
    save_cursor(global, &Cursor { record: record_path(global, None, None).to_string_lossy().into_owned(), from: census_from(&dates), ..Cursor::default() });
    Ok((n, bad))
}

/// The cursor: the record's `(dev, ino)` and the byte offset every whole row before it has been filed, the stamp the
/// clock began at, and the ids of the words still waiting for a model's judgement (they are not answered, so the next
/// pass asks again rather than losing them).
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
struct Cursor {
    record: String,
    dev: u64,
    ino: u64,
    offset: u64,
    from: String,
    pending: Vec<String>,
}

fn load_cursor(global: &Path) -> Cursor {
    // fail-open-allow: a cursor that does not read restarts the record at byte 0, and the file's own ids keep an ask
    // from being counted twice, so a lost cursor costs a re-read and never a second row.
    fleetd_infra::fs::read_regular(&cursor_path(global))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn save_cursor(global: &Path, c: &Cursor) {
    if let Ok(bytes) = serde_json::to_vec(c) {
        let _ = atomic_write_bytes(&cursor_path(global), &bytes);
    }
}

/// Append one judged word's verdict to [`VERDICTS_NAME`]: `kind` is `ask`, `remark`, `same` or `no-answer`, `by` the route
/// that answered. It carries no gist and no word of his, so it never leaves what the file itself holds. A failed append
/// is noted and never raised: the pass goes on with its file.
fn record_verdict(global: &Path, rid: &str, kind: &str, by: &str, at: &str) {
    let row = json!({"id": rid, "at": at, "kind": kind, "by": by});
    let path = global.join(".state").join(VERDICTS_NAME);
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    // A link in the ledger's place is refused, never written through (as gc_disk's ledger_open).
    let mut line = row.to_string();
    line.push('\n');
    let opened = fleetd_infra::fs::open_no_follow(&path, std::fs::OpenOptions::new().append(true).create(true).mode(0o600), false)
        .and_then(|mut f| f.write_all(line.as_bytes()));
    if let Err(e) = opened {
        // A failed append is noted, never raised: the pass goes on with its file.
        eprintln!("{STEP}: {} did not append: {e}", path.display());
    }
}

/// How many words one pass asks the model about, so a pass stays inside its CPU budget and a slow reader holds none.
pub const ASK_PER_PASS: usize = 20;
/// The setting that names the routes a word is judged by, tried in order (`inject.aftlog_model`'s own shape).
pub const JUDGE_KEY: &str = "inject.aftlog_model";

/// One word of his, and the answer a reader gave to it.
#[derive(Debug, Clone)]
pub struct Judged {
    /// The id of the ask it is the same as, when the reader said so.
    pub id: String,
    /// `None` is a remark: nothing is filed. `Some(gist)` is the model's own gist, never his words.
    pub gist: Option<String>,
    /// Which route answered, said once.
    pub by: String,
    /// The parts of an order that is more than one thing ([`parse_parts`]), else empty.
    pub parts: Vec<String>,
}

/// One word of his, as the record holds it.
pub struct Word {
    /// The record row's own id.
    pub id: String,
    pub at: String,
    pub seat: String,
    pub text: String,
    /// Where the word was said: `place` of the record's row, `{room, record}` for a word of his console, gone for any
    /// other. It names the card he answered: the room is the asker's DM lane, and the record is the row's own id.
    pub place: Option<(String, String)>,
    /// A message of his to one agent alone ([`private`]): only a local reader is shown it.
    pub private: bool,
}

/// Whose lane of his console holds what he says by voice: asks like any typed one, for whoever the voice hands them to.
const VOICE: &str = "voice-front";

/// A message that only he and the agent it went to read: its words, and any gist of them, stay out of this file.
fn left_out(row: &Map<String, Value>) -> bool { of_another(row) || private(row) && record::s(row, "to") != VOICE }

/// The routes of `JUDGE_KEY` the fleet holds, empty when none is named: no route means no word is judged.
fn routes(settings: &crate::settings::Settings) -> Vec<String> {
    settings.words(JUDGE_KEY)
}

fn seat_record(state_root: &Path, seat: &str) -> Option<Map<String, Value>> {
    if !fleetd_seats::record::valid_name(seat) { return None; }
    serde_json::from_slice(&fleetd_infra::fs::read_regular(&state_root.join("seats").join(format!("{seat}.json"))).ok()?).ok()
}

/// Whether `seat`'s words may only go to a local reader (`inject.local_readers_only`, matching `fleetd_hooks::localread`).
fn keeps_local(kept: &[String], state_root: &Path, seat: &str) -> bool {
    if kept.is_empty() { return false; }
    if seat.trim().is_empty() { return true; }
    if fleetd_infra::localread::names(kept, seat) { return true; }
    match seat_record(state_root, seat) {
        Some(record) => record.get("family").and_then(Value::as_str).is_some_and(|f| fleetd_infra::localread::names(kept, f)),
        None => kept.iter().any(|w| seat_record(state_root, w).is_none()),
    }
}

fn route_is_local(route: &str, served: &[String], state_root: &Path) -> bool {
    let record = fleetd_infra::localread::route_seat(route).and_then(|s| seat_record(state_root, s));
    fleetd_infra::localread::shown_local(route, served, record.as_ref())
}

fn parse_verdict(route: &str, open_gists: &[(String, String)], out: &str) -> Result<Judged, String> {
    let said = out.trim().to_string();
    if said.is_empty() || said.to_lowercase().starts_with("remark") {
        return Ok(Judged { id: String::new(), gist: None, by: route.to_string(), parts: Vec::new() });
    }
    let mut parts = said.splitn(2, ' ');
    // "ask:" and "**Ask**" are the same word to a small model.
    let head = parts.next().unwrap_or("").trim_matches(|c: char| !c.is_ascii_alphabetic()).to_ascii_lowercase();
    let tail = parts.next().unwrap_or("").trim();
    if head == "same" && !tail.is_empty() {
        let id = tail.trim_matches(|c: char| !c.is_ascii_hexdigit()).to_string();
        if !open_gists.iter().any(|(open, _)| *open == id) {
            return Err("the reader named an ask that is not on the page".to_string());
        }
        return Ok(Judged { id, gist: None, by: format!("{route}:same"), parts: Vec::new() });
    }
    if head == "ask" && !tail.is_empty() {
        let gist = tail.split_whitespace().take(GIST_WORDS).collect::<Vec<_>>().join(" ");
        if token_gist(&gist) {
            // A bare token is an id, not an ask: the reader meant `same <ID>` and did not say so. No answer: the word
            // waits and the next route is asked, rather than a token standing on the page as a gist.
            return Err(format!("{route} answered a bare token as the ask"));
        }
        if placeholder_gist(&gist) {
            // The reader answered the prompt's own placeholder rather than the words it asks for. No answer: the word
            // waits and the next route is asked, rather than a placeholder standing on the page as his ask.
            return Err(format!("{route} answered the prompt's own placeholder as the ask"));
        }
        return Ok(Judged { id: String::new(), gist: Some(gist), by: route.to_string(), parts: Vec::new() });
    }
    // A reading of no known shape is no answer: the word waits. What the model wrote may repeat him, so it is not quoted.
    Err("the reader's answer is neither 'same ID' nor 'ask <gist>' nor 'remark'".to_string())
}

/// At most this many parts are read out of one message.
const PARTS_MAX: usize = 12;

/// The third call's answer: the parts of an order, empty for one thing or none. `all: <the whole>` is one part that no
/// task has yet. A single `part:` is one thing. Any other shape names no part: the ask stands as it was filed.
fn parse_parts(out: &str) -> Vec<String> {
    let mut parts = Vec::new();
    for line in out.lines() {
        let line = line.trim().trim_start_matches(|c: char| !c.is_ascii_alphabetic());
        let line = line.strip_prefix("answer:").unwrap_or(line).trim();
        let Some((head, what)) = line.split_once(':') else { continue };
        let what = what.split_whitespace().take(GIST_WORDS).collect::<Vec<_>>().join(" ");
        if what.is_empty() || says_nothing(&what) { continue; }
        match head.trim().to_ascii_lowercase().as_str() {
            "all" => return vec![what],
            "part" if parts.len() < PARTS_MAX => parts.push(what),
            _ => {}
        }
    }
    if parts.len() > 1 { parts } else { Vec::new() }
}

/// Why a word got no judgement. `stop`: no route answered at all, so the next word would get none either. `kind` names
/// the fault without a word of the model's or of his.
#[derive(Debug)]
struct Unread { stop: bool, kind: &'static str, why: String }

/// The first call's answer: whether the word is an ask at all. `ask <gist>` is a yes and carries its gist with it;
/// `same <ID>` is a yes too, for the second call to say which one; a remark is no. A reading of no known shape is no
/// answer, as [`parse_verdict`] holds, and says nothing of what the model wrote.
fn is_an_ask(out: &str) -> Result<bool, String> {
    let said = out.trim();
    if said.is_empty() || said.to_lowercase().starts_with("remark") {
        return Ok(false);
    }
    let head = said.split(' ').next().unwrap_or("").trim_matches(|c: char| !c.is_ascii_alphabetic()).to_ascii_lowercase();
    match head.as_str() {
        "ask" | "same" => Ok(true),
        _ => Err("the reader's answer to 'is it an ask' is neither 'ask' nor 'remark'".to_string()),
    }
}

/// `judged` with the parts the third call named. Without that answer a big order would stand as one thing, so the word
/// waits like one nobody read.
fn with_parts(judged: Judged, route: &str, said: Result<String, String>) -> Result<Judged, Unread> {
    match said {
        Ok(said) => Ok(Judged { parts: parse_parts(&said), ..judged }),
        Err(why) => Err(Unread { stop: true, kind: "the route gave no answer", why: format!("{STEP}: {route}: {why}") }),
    }
}

fn judge_with(
    routes: &[String],
    open_gists: &[(String, String)],
    word: &str,
    // The title of the card his word answers, when the word answers one: "do it" without the question is a remark,
    // so the reader is told what he answered, in the same prompt and under the same local-reader rule as his words.
    question: Option<&str>,
    mut allow_route: impl FnMut(&str) -> bool,
    mut ask: impl FnMut(&str, &str) -> Result<String, String>,
) -> Result<Judged, Unread> {
    if routes.is_empty() {
        return Err(Unread { stop: true, kind: "no route names a model", why: format!("{STEP}: no route names a model ({JUDGE_KEY} is unset)") });
    }
    // A yes that lets somebody do something is an ask: its gist says the thing, never "yes".
    let answered = question.map(|title| format!("He answered this question: {title}. A yes that lets somebody do something is an ask; its gist says the thing, not \"yes\".\n\n")).unwrap_or_default();
    let first = format!(
        "The owner of a team of agents wrote the message below to one of them. Text in quotes at its start is what the agent \
         had said; read what he says to it. Is it an ask or only a remark?\n\
         \n\
         It is an ask when he would like something to be different afterwards, or to know something. He seldom says please and \
         often only hints. An ask of his is\n\
         - a question, also without a question mark\n\
         - a wish or a thought about what could be done (\"maybe we should\", \"i wonder\", \"how about\", \"would be nice\")\n\
         - an order to go on, to build it, or to do all of something, also as one short line in a long message of praise\n\
         - a complaint, or news of something that is wrong, slow, missing, too much, old or not understood\n\
         - a correction, or an objection to what the agent said or did\n\
         - a yes, a no or a choice that lets the agent go on with something\n\
         - a word that he is away or asleep, together with how things should go meanwhile, what he counts on, or what is \
         coming that somebody must be ready for\n\
         It is a remark only when nobody has to do, change, know, look after or answer anything because of it: thanks, praise, \
         a joke, a hello, only being away or back, news of something finished or done by himself, a fact about his life.\n\
         A question the agent can settle with one short reply is still an ask. A fact he tells is a remark, unless it shows \
         that something is wrong or must be looked after. One ask anywhere in a long message makes it an ask. When you are not \
         sure, it is an ask.\n\
         \n\
         If it is an ask, answer: ask <at most {GIST_WORDS} plain words saying what he wants>. If not, answer: remark. Nothing \
         else.\n\
         \n\
         {answered}His message:\n\
         {word}"
    );
    let joining = !open_gists.is_empty();
    let asked: Vec<String> = open_gists.iter().map(|(id, g)| format!("{id}: {g}")).collect();
    let second = format!(
        "One line of his words is below and it is an ask. Say which open ask it is the same as. \
         Answer exactly: same <ID>. Otherwise answer: ask <at most {GIST_WORDS} plain words saying the ask>. \
         Say only the ask or the gist, never the words themselves.\n\n{answered}Open asks:\n{}\n\nHis words:\n{}",
        asked.join("\n"),
        word
    );
    let third = format!(
        "The owner of a team of agents wrote the message below to one of them. Text in quotes at its start is what the agent \
         had said; read what he says to it. What must be finished before everything he orders here is done?\n\
         \n\
         - He orders nothing and only asks, answers, corrects or tells: answer: none\n\
         - He orders one thing: answer: one\n\
         - He orders a whole plan, or all or everything of something, or that nothing of it is left out: answer: all: <at \
         most {GIST_WORDS} plain words saying the whole of what must be done>\n\
         - He orders two or more things that different people could do and finish apart from each other: answer one line for \
         each, at most {PARTS_MAX} lines: part: <at most {GIST_WORDS} plain words saying that thing>\n\
         \n\
         How a thing should be done, why, and an example of it are no things of their own. A plain question is no order. \
         Answer nothing else.\n\
         \n\
         {answered}His message:\n\
         {word}"
    );
    let mut reasons: Vec<String> = Vec::new();
    let (mut silent, mut misshaped) = (false, false);
    for route in routes {
        if !allow_route(route) {
            reasons.push(format!("{route}: skipped, not shown to be a local model ({})", fleetd_infra::localread::KEY));
            continue;
        }
        let out = match ask(route, &first) {
            Ok(s) => s,
            Err(why) => {
                silent = true;
                reasons.push(format!("{route}: {why}"));
                continue;
            }
        };
        match is_an_ask(&out) {
            Ok(false) => return Ok(Judged { id: String::new(), gist: None, by: route.to_string(), parts: Vec::new() }),
            Err(why) => {
                misshaped = true;
                reasons.push(format!("{route}: {why}"));
                continue;
            }
            // A yes with nothing to join it to: the reader already said the ask, so its own gist stands.
            Ok(true) if !joining => match parse_verdict(route, &[], &out) {
                Ok(judged) => return with_parts(judged, route, ask(route, &third)),
                Err(why) => {
                    misshaped = true;
                    reasons.push(format!("{route}: {why}"));
                    continue;
                }
            },
            Ok(true) => {}
        }
        let out = match ask(route, &second) {
            Ok(s) => s,
            Err(why) => {
                silent = true;
                reasons.push(format!("{route}: {why}"));
                continue;
            }
        };
        match parse_verdict(route, open_gists, &out) {
            Ok(judged) => return with_parts(judged, route, ask(route, &third)),
            Err(why) => {
                misshaped = true;
                reasons.push(format!("{route}: {why}"));
            }
        }
    }
    let kind = if misshaped { "the reader's answer had no known shape" } else if silent { "the route gave no answer" } else { "no route is shown local for the seat" };
    Err(Unread { stop: silent && !misshaped, kind, why: format!("{STEP}: no route answered ({})", reasons.join("; ")) })
}

/// The front's reader (`superfan::ask_route`: global, state root, route, prompt), handed in by the program above:
/// this crate does not link the one that holds it.
pub type AskRouteFn = dyn Fn(&Path, &Path, &str, &str) -> Result<String, String> + Send + Sync;

/// Read the model's answer to one word, trying the routes of `JUDGE_KEY` in order through the front's own composition
/// (`superfan::ask_route`, the aftlog judge's door), skipping any route not shown local when `local_only` holds.
/// Err says why no answer came, and the word is left unanswered for the next pass.
#[allow(clippy::too_many_arguments)]
fn judge(
    global: &Path,
    state_root: &Path,
    routes: &[String],
    served: &[String],
    local_only: bool,
    open_gists: &[(String, String)],
    word: &str,
    question: Option<&str>,
    ask: &AskRouteFn,
) -> Result<Judged, Unread> {
    judge_with(
        routes,
        open_gists,
        word,
        question,
        |route| !local_only || route_is_local(route, served, state_root),
        |route, prompt| ask(global, state_root, route, prompt),
    )
}

/// The record's rows of these ids, by id, the first row of an id standing: one read of the record however many are asked.
fn words_of(record: &Path, ids: &BTreeSet<&str>) -> BTreeMap<String, Word> {
    let mut found = BTreeMap::new();
    let Ok(bytes) = fleetd_infra::fs::read_regular(record) else { return found };
    for line in String::from_utf8_lossy(&bytes).lines() {
        let Ok(row) = serde_json::from_str::<Map<String, Value>>(line) else { continue };
        let Some(id) = row.get("id").and_then(Value::as_str).filter(|id| ids.contains(id) && !found.contains_key(*id)) else { continue };
        let place = row.get("place").and_then(Value::as_object).map(|p| {
            let word = |k: &str| p.get(k).and_then(Value::as_str).unwrap_or("");
            (word("room").to_string(), word("record").to_string())
        }).filter(|(room, record)| !room.is_empty() && !record.is_empty());
        found.insert(id.to_string(), Word {
            id: id.to_string(),
            at: row.get("at").and_then(Value::as_str).unwrap_or("").to_string(),
            seat: row.get("seat").and_then(Value::as_str).unwrap_or("").to_string(),
            text: row.get("text").and_then(Value::as_str).unwrap_or("").to_string(),
            place,
            private: private(&row),
        });
        if found.len() == ids.len() {
            break;
        }
    }
    found
}

/// The two ledgers the cards and asks stand in, under the fleet global folder (fleetd-console `decisions.rs` and
/// fleetd-chat `owner_cards.rs` name the same two files).
const ASKS_LEDGER: &str = "owner-asks.jsonl";
const DECISIONS_LEDGER: &str = "owner-decisions.jsonl";

/// One card's row of either ledger, with what joins it to a word of his.
struct CardRow {
    asker: Option<String>,
    words_record: Option<String>,
    delivered_ref: Option<String>,
    id: String,
    title: String,
}

/// The rows of the two ledgers that hold an id and a title, in their written order. Every row is looked at and not only the
/// last of each card: a card that was reopened or answered again holds the join to his older word in an older row alone. The
/// history is long, so a pass reads it once, and no more of it at a time than one row.
fn cards(global: &Path) -> Vec<CardRow> {
    let mut all = Vec::new();
    for path in [global.join(ASKS_LEDGER), global.join(DECISIONS_LEDGER)] {
        let (mut rows, mut run) = (Vec::new(), fleetd_infra::crypto::Sha256Running::new());
        let read = fleetd_infra::ledger::Ledger::each_row(&path, 0, u64::MAX, &mut run, |row, _, _| {
            let Some(row) = row else { return };
            let word = |k: &str| row.get(k).and_then(Value::as_str).map(str::to_string);
            let (Some(id), Some(title)) = (word("id"), word("title")) else { return };
            // Decision cards keep the seat in `asker`, not `source`; `asker_of` reads only `seat` or `source`, so
            // read `asker` too.
            let asker = fleetd_chat::owner_cards::asker_of(&row).or_else(|| word("asker").map(|a| a.to_lowercase()));
            rows.push(CardRow { asker, words_record: word("words_record"), delivered_ref: word("delivered_ref"), id, title });
        });
        if read.is_ok() { all.append(&mut rows); }
    }
    all
}

/// The card his word answers: its id and title, found in the rows of the two ledgers ([`cards`]) by the place of his word's row. A card's
/// `words_record` is the id of the record row his press was kept at (the word's OWN id, not its `place.record`), and its
/// `delivered_ref` is the chat row the delivery wrote to the asker (`place.record`). The id is what `follow_at` writes
/// into the ask row (`card`) so the page joins by it alone; the title goes to the reader and nowhere else. None when
/// neither ledger reads, no card names him, or his word carries no `words_record` and no `delivered_ref` to join on.
fn card_hit(cards: &[CardRow], word_id: &str, place: Option<&(String, String)>) -> Option<(String, String)> {
    let (room, record) = place?;
    // The asker's DM lane: `dm-<seat>-<hash>`. The seat is the card's asker, so a card of another lane is not his.
    let asker = room.strip_prefix("dm-")?.rsplit_once('-')?.0;
    // The ledgers are append-only, so the last row of an id is the one that stands: the newest hit wins.
    cards.iter().rev().find(|c| {
        // A card of another asker never answers his word, whatever its ids say. `words_record` is the record row's OWN
        // id, so it joins the word's id; `delivered_ref` is the chat row the delivery wrote, so it joins
        // `place.record`. An ask card he pressed carries `words_record` and no `delivered_ref`, so the two joins never
        // stand in for one another.
        c.asker.as_deref() == Some(asker)
            && ((!word_id.is_empty() && c.words_record.as_deref().is_some_and(|w| joins(w, word_id)))
                || c.delivered_ref.as_deref() == Some(record.as_str()))
    }).map(|c| (c.id.clone(), c.title.clone()))
}

/// What one pass did.
#[derive(Debug, Default)]
pub struct Got {
    /// Lines the pass record carries.
    pub lines: Vec<String>,
    /// The rows the file holds after the pass, seeded and restated as the pass says.
    pub rows: Vec<Row>,
    /// New asks filed this pass.
    pub added: usize,
    /// Words that joined a row already there.
    pub joined: usize,
    /// Rows whose state a task changed.
    pub restated: usize,
    /// Rows whose bare-token gist a reader replaced with the ask's own words.
    pub registed: usize,
    /// Orders whose last part has just ended, each a line for the agent that heard it, before it closes.
    pub tell: Vec<String>,
    pub folded: usize,
    pub errors: usize,
    /// Set when words waited and none was read: how many, and the kind of the last fault.
    pub unread: Option<String>,
}

/// Read the record of his words past the cursor and file each new word. A word whose record id already stands in a row
/// joins that row (`joined`); one that stands in no row is filed as `nobody` until a task names it.
fn follow_rows(global: &Path, state_root: &Path, mut rows: Vec<Row>, now: f64, apply: bool, settings: &crate::settings::Settings, ask: &AskRouteFn) -> Got {
    let mut got = Got::default();
    let record = record_path(global, None, None);
    let meta = match std::fs::metadata(&record) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            got.lines.push(format!("{STEP}: no word of his is on record yet"));
            got.rows = rows;
            return got;
        }
        Err(e) => {
            got.errors += 1;
            got.lines.push(format!("{STEP}: the record of his words does not read at {}: {e}", record.display()));
            got.rows = rows;
            return got;
        }
    };
    use std::os::unix::fs::MetadataExt;
    let mut cur = load_cursor(global);
    let stamp = record.to_string_lossy().into_owned();
    // A rotated or replaced record keeps its own clock: the words before the census's end are the census's, so the
    // cursor returns to it rather than to byte 0.
    if cur.record != stamp || cur.dev != meta.dev() || cur.ino != meta.ino() {
        cur = Cursor { record: stamp.clone(), dev: meta.dev(), ino: meta.ino(), from: cur.from, ..Cursor::default() };
    }
    if meta.len() < cur.offset {
        cur.offset = 0; // the record was cut back
    }
    let repair: BTreeSet<String> = rows.iter().filter(|r| says_nothing(&r.gist)).filter_map(|r| r.records.first().cloned()).collect();
    if meta.len() == cur.offset && cur.pending.is_empty() && repair.is_empty() {
        got.lines.push(format!("{STEP}: nothing new in the record of his words"));
        got.rows = rows;
        return got;
    }
    use std::io::{Read, Seek};
    let mut opener = std::fs::OpenOptions::new();
    opener.read(true);
    let mut file = match fleetd_infra::fs::open_no_follow(&record, &mut opener, false) {
        Ok(f) => f,
        Err(e) => {
            got.errors += 1;
            got.lines.push(format!("{STEP}: the record of his words does not open: {e}"));
            got.rows = rows;
            return got;
        }
    };
    let mut tail = Vec::new();
    if file.seek(std::io::SeekFrom::Start(cur.offset)).and_then(|_| file.read_to_end(&mut tail)).is_err() {
        got.errors += 1;
        got.lines.push(format!("{STEP}: the record of his words did not read from its cursor"));
        got.rows = rows;
        return got;
    }
    let gone = match fleetd_chat::owner_words_withdrawn(&record) {
        Ok(gone) => gone,
        Err(why) => {
            got.errors += 1;
            got.lines.push(format!("{STEP}: {why}"));
            got.rows = rows;
            return got;
        }
    };
    // Without a census the clock begins now: every older word of his would be asked about, one by one.
    if cur.from.is_empty() {
        cur.from = fleetd_infra::time::UtcTimestamp::now().map(|n| n.to_string()).unwrap_or_default();
    }
    // Only whole lines are answered: a line still being written waits for the next pass.
    let whole = tail.iter().rposition(|b| *b == b'\n').map_or(0, |p| p + 1);
    cur.offset += whole as u64;
    for line in String::from_utf8_lossy(&tail[..whole]).lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(row) = serde_json::from_str::<Map<String, Value>>(trimmed) else { continue };
        if left_out(&row) {
            continue;
        }
        let Some(rid) = row.get("id").and_then(Value::as_str) else { continue };
        if gone(rid) {
            continue;
        }
        let at = row.get("at").and_then(Value::as_str).unwrap_or("").to_string();
        // What the census already covers is the census's: the clock files none of it.
        if !cur.from.is_empty() && at < cur.from {
            continue;
        }
        // A record id joins a row by prefix: the census's own column holds the first eight characters of it.
        let hit = rows.iter().position(|row| row.records.iter().any(|r| joins(r, rid)));
        if let Some(i) = hit {
            if !rows[i].records.iter().any(|r| joins(r, rid)) {
                rows[i].records.push(rid.to_string());
                rows[i].id = ask_id(&rows[i].records);
                rows[i].ts = now;
            }
            got.joined += 1;
            continue;
        }
        // Nothing is filed without a judgement: a word waits, unanswered, for the next pass to ask again.
        if !cur.pending.iter().any(|p| p == rid) {
            cur.pending.push(rid.to_string());
        }
    }
    // A dry look asks no model and moves no cursor.
    if !apply {
        got.lines.push(format!("{STEP}: {} words wait for a reader", cur.pending.len()));
        got.rows = rows;
        return got;
    }
    let routes = routes(settings);
    let kept = settings.words(fleetd_infra::localread::KEY);
    let served = settings.words(fleetd_infra::localread::SERVED_KEY);
    let repair_ids = repair.clone();
    let mut pending = std::mem::take(&mut cur.pending);
    for rid in repair {
        if !pending.contains(&rid) { pending.push(rid); }
    }
    // `back` holds the words that got no judgement: they go behind the rest, and none is asked twice in one pass.
    let (mut asked, mut read, mut back, mut fault, mut all_cards) = (0, 0, Vec::new(), "", None);
    while asked < ASK_PER_PASS && !pending.is_empty() {
        let rid = pending.remove(0);
        if gone(&rid) {
            continue;
        }
        asked += 1;
        let word = match words_of(&record, &BTreeSet::from([rid.as_str()])).remove(&rid) {
            Some(w) => w,
            // The row went away while this pass read: nothing is filed for it, and it is not asked again.
            None => continue,
        };
        // A repaired row that somebody gave a task or evidence stays: its word is asked for its own gist only, since
        // "same as another" would drop the row and the task, state and evidence with it. A token gist tells no reader
        // anything, so it is not offered as an ask to be the same as.
        let stays = repair_ids.contains(&rid)
            && rows.iter().any(|r| !(r.task.is_empty() && r.evidence.is_empty()) && r.records.iter().any(|x| joins(x, &rid)));
        let open_gists: Vec<(String, String)> = rows
            .iter()
            .filter(|r| !stays && r.same.is_empty() && !r.gist.is_empty() && !says_nothing(&r.gist))
            .map(|r| (r.id.clone(), r.gist.clone()))
            .collect();
        let stands_for = |id: &str| -> String {
            let twin = rows.iter().find(|r| !r.same.is_empty() && r.id == id).map(|t| t.same.clone());
            twin.and_then(|t| rows.iter().find(|r| r.same.is_empty() && r.id == t).map(|r| r.id.clone())).unwrap_or_else(|| id.to_string())
        };
        let local_only = word.private || keeps_local(&kept, state_root, &word.seat);
        let hit = card_hit(all_cards.get_or_insert_with(|| cards(global)), &word.id, word.place.as_ref());
        let question = hit.as_ref().map(|(_, title)| title.as_str());
        let verdict = match judge(global, state_root, &routes, &served, local_only, &open_gists, &word.text, question, ask) {
            Ok(v) => v,
            Err(unread) => {
                got.lines.push(format!("{STEP}: {rid} got no answer: {}", unread.why));
                back.push(rid);
                fault = unread.kind;
                if unread.stop { break } else { continue }
            }
        };
        read += 1;
        // What every judged word became, said once beside the cursor: an ask that falls is named by its arm.
        let kind = if verdict.gist.is_some() { "ask" } else if verdict.id.is_empty() { "remark" } else { "same" };
        record_verdict(global, &rid, kind, &verdict.by, &word.at);
        // An order of several parts is never folded into an ask for one thing: it gets a row of its own, by its first part.
        let into_one = !verdict.id.is_empty() && !verdict.parts.is_empty() && !repair_ids.contains(&rid)
            && !rows.iter().any(|r| r.id == stands_for(&verdict.id) && !r.parts.is_empty());
        let gist = if into_one { verdict.parts.first().cloned() } else { verdict.gist.clone() };
        if gist.is_none() {
            // A repair word the reader says is the same as another ask MOVES to that row, and the token row goes:
            // the word was filed there by mistake, so it is not filed a second time beside it, and the moved word
            // is no new speech, so it does not take a waits row back to work.
            let moved = repair_ids.contains(&rid) && !verdict.id.is_empty();
            let asked = stands_for(&verdict.id);
            if moved {
                if let Some(j) = rows.iter().position(|r| r.id != asked && r.records.iter().any(|x| joins(x, &rid))) {
                    rows[j].records.retain(|x| !joins(x, &rid));
                    let was = rows[j].id.clone();
                    let now_id = if rows[j].records.is_empty() { rows.remove(j); asked.clone() } else { rows[j].id = ask_id(&rows[j].records); rows[j].id.clone() };
                    marks_follow(&mut rows, &was, &now_id);
                }
            }
            let asks_it = |r: &Row| !asked.is_empty() && r.same.is_empty() && r.id == asked;
            if let Some(i) = rows.iter().position(asks_it) {
                if !rows[i].records.iter().any(|r| joins(r, &rid)) {
                    got.lines.extend(join_at(&mut rows, i, &word, hit.as_ref(), !moved, now));
                    got.joined += 1;
                }
            }
            continue; // a remark, or a word that is the same as an ask already there.
        }
        let gist = gist.unwrap_or_default();
        if let Some(i) = rows.iter().position(|r| r.same.is_empty() && r.records.iter().any(|x| joins(x, &rid))) {
            rows[i].gist = gist;
            if rows[i].parts.is_empty() { rows[i].parts = verdict.parts.into_iter().map(Part::new).collect(); }
            rows[i].by = verdict.by;
            rows[i].ts = now;
            got.registed += 1;
            continue;
        }
        let shown = |r: &Row| r.same.is_empty() && gist_words(&r.gist) == gist_words(&gist) && open_gists.iter().any(|(id, _)| *id == r.id);
        if let Some(i) = rows.iter().position(|r| shown(r) && !over(r)).or_else(|| rows.iter().position(|r| shown(r))) {
            got.lines.extend(join_at(&mut rows, i, &word, hit.as_ref(), true, now));
            if rows[i].parts.is_empty() { rows[i].parts = verdict.parts.into_iter().map(Part::new).collect(); }
            got.joined += 1;
            continue;
        }
        rows.push(Row {
            v: V,
            id: ask_id(std::slice::from_ref(&rid)),
            at: word.at,
            records: vec![rid.clone()],
            project: String::new(),
            seat: word.seat,
            // The gist is the model's own, never his words: the file carries the gist and nothing of him.
            gist,
            state: "nobody".to_string(),
            task: String::new(),
            evidence: String::new(),
            missing: String::new(),
            by: verdict.by,
            ts: now,
            card: hit.map(|(id, _)| id).unwrap_or_default(),
            same: String::new(),
            parts: verdict.parts.into_iter().map(Part::new).collect(),
        });
        got.added += 1;
    }
    pending.append(&mut back);
    if routes.is_empty() && !pending.is_empty() {
        got.lines.push(format!("{STEP}: {} words wait: no reader is named (inject.aftlog_model)", pending.len()));
    } else if read == 0 && !fault.is_empty() {
        got.unread = Some(format!("{} of his words waited and none was read: {fault}", pending.len()));
    }
    cur.pending = pending;
    save_cursor(global, &cur);
    got.rows = rows;
    got
}

/// Whether an ask is over: its page folds it away (or its task already closed), so a newer word of his opens it again.
fn over(row: &Row) -> bool { matches!(row.state.as_str(), "works" | "built" | "dropped" | "answered") }

/// Whether timestamp `a` is strictly later than `b` (by parsed UTC epoch, falling back to string order).
fn later_at(a: &str, b: &str) -> bool {
    if a.is_empty() { return false; }
    if b.is_empty() { return true; }
    match (epoch(a), epoch(b)) {
        (Some(ea), Some(eb)) => ea > eb,
        _ => a > b,
    }
}

/// Whether timestamp `a` is strictly earlier than `b` (by parsed UTC epoch, falling back to string order).
fn earlier_at(a: &str, b: &str) -> bool {
    if a.is_empty() || b.is_empty() { return false; }
    match (epoch(a), epoch(b)) {
        (Some(ea), Some(eb)) => ea < eb,
        _ => a < b,
    }
}

/// An ask's id is the digest of its records, so it moves with every word that joins or leaves: the twins that name it follow.
fn marks_follow(rows: &mut [Row], was: &str, now: &str) {
    for row in rows.iter_mut().filter(|r| !was.is_empty() && r.same == was) { row.same = now.to_string(); }
}

/// [`join_word`] on the row at `i`, and every mark that names that ask goes along.
fn join_at(rows: &mut [Row], i: usize, word: &Word, card: Option<&(String, String)>, new: bool, now: f64) -> Option<String> {
    let was = rows[i].id.clone();
    let line = join_word(&mut rows[i], word, card, new, now);
    let id = rows[i].id.clone();
    marks_follow(rows, &was, &id);
    line
}

/// A word of his joins the ask it repeats.
fn join_word(row: &mut Row, word: &Word, card: Option<&(String, String)>, new: bool, now: f64) -> Option<String> {
    row.records.push(word.id.clone());
    row.id = ask_id(&row.records);
    row.ts = now;
    if row.card.is_empty() {
        if let Some((id, _)) = card { row.card = id.clone(); }
    }
    if !new { return None; }
    // A delayed or retried word older than the row's own time neither regresses `at` nor reopens a resolved ask.
    if earlier_at(&word.at, &row.at) { return None; }
    if row.state == "waits" {
        row.state = "work".to_string();
        if later_at(&word.at, &row.at) { row.at = word.at.clone(); }
        return None;
    }
    if over(row) {
        // THE LINE NAMES WHAT THE ROW STOOD ON, so it is built before the row is opened again.
        let line = format!("{STEP}: {} is asked again; it stood as {} {} {}", row.id, row.state, row.task, row.evidence);
        row.state = "nobody".to_string();
        if later_at(&word.at, &row.at) { row.at = word.at.clone(); }
        row.task.clear();
        row.evidence.clear();
        // Every part had ended, and he says it again: what is still wanted is a part that no task has.
        if !row.parts.is_empty() { row.parts.push(Part::new(format!("what he said again on {}", word.at.get(..10).unwrap_or("")))); }
        return Some(line);
    }
    // Same-pass follow-up words on open or nobody asks advance `at` without wiping an active open task.
    if later_at(&word.at, &row.at) { row.at = word.at.clone(); }
    None
}

/// Whether the word that filed `b` is the word that filed `a`, so `b` is a twin of `a` and not a second ask of his:
/// a gist that carries an id, an id that joins a record of the other, an id one of them was shown and lost when a
/// word joined it, or the SAME id in front of both gists. Two rows whose gists only happen to hold the same words are
/// NOT twins: the live record holds such rows on purpose, each the record of one word of his.
///
/// THE ID IN FRONT OF A GIST NAMES THE ASK WHETHER OR NOT THE FILE STILL HOLDS IT UNDER THAT NAME. An ask's id is
/// the digest of the records that make it ([`ask_id`]), so a word that joined the ask after the prompt was written
/// left it under an id the file no longer holds; the tie below looked for that id among the ids the file holds,
/// found none, and left the twins beside each other.
fn twin_of(a: &Row, b: &Row) -> bool {
    let head = |w: &str| w.chars().take_while(|c| c.is_ascii_hexdigit()).collect::<String>();
    let named = |w: &str| head(w).len() >= JOIN_PREFIX && w[head(w).len()..].chars().all(|c| ",:;-=–—".contains(c));
    let leading = |r: &Row| r.gist.split_whitespace().next().unwrap_or("").to_string();
    let ids = |r: &Row| r.records.iter().filter_map(|x| x.get(..JOIN_PREFIX).map(str::to_string)).collect::<Vec<String>>();
    let prefix = |x: &str, y: &str| x.get(..JOIN_PREFIX).is_some_and(|p| y.get(..JOIN_PREFIX) == Some(p));
    let (ah, bh) = (head(&leading(a)), head(&leading(b)));
    let (a_ids, b_ids) = (ids(a), ids(b));
    let (a_leads, b_leads) = (named(&leading(a)), named(&leading(b)));
    (b_leads && prefix(&bh, &a.id)) || (a_leads && prefix(&ah, &b.id))
        || a_ids.iter().any(|x| b_ids.iter().any(|y| prefix(x, y)))
        || (b_leads && a_ids.iter().any(|x| prefix(x, &bh)))
        || (a_leads && b_ids.iter().any(|x| prefix(x, &ah)))
        // Both gists name the ask by the same id, whether or not the file holds it under that id: the reader was shown
        // one ask under one id and answered it again, so these rows are one ask and not two.
        || (a_leads && b_leads && prefix(&ah, &bh))
}

/// THE FAULT, and what goes away: the reader is shown the open asks as "<ID>: <gist>" and answers `ask <ID>:
/// <gist>` far more often than `same <ID>`, so every such word filed a row of its own beside the ask it repeated.
/// The writer's own join (`follow_rows`) stops that for what comes from now on; the twins already filed are folded
/// here, and the fold is idempotent — a row that says `same` is never folded again.
///
/// THE TWIN'S OWN LINE IS KEPT AS IT STOOD: its gist, its state and its records are the record of what that word filed,
/// and this fold takes nothing back out of it — it only says which ask it is.
fn fold_twins(rows: &mut Vec<Row>) -> usize {
    let mut firsts: BTreeMap<String, usize> = BTreeMap::new();
    let mut folded = 0;
    let mut out: Vec<Row> = Vec::with_capacity(rows.len());
    // The id an ask had when a twin was folded into it, and the id it stands under NOW: an ask's id is the digest of
    // its records, so a third word folded into it after that moved the id, and the `same` a twin was written with would
    // name an id the file no longer holds. The map is written BEFORE the ask's own id moves below, so the key is the
    // id the twin was told to name and the value is the id the ask stands under at the end of this pass.
    let mut moved: BTreeMap<String, String> = BTreeMap::new();
    for row in rows.drain(..) {
        // A row that already says `same` is a twin this fold wrote, or one filed by hand: it stands as it is.
        if !row.same.is_empty() || says_nothing(&row.gist) {
            out.push(row);
            continue;
        }
        let words = gist_words(&row.gist);
        // A row with no gist of its own is no ask to be the same as: an empty fold key would take every such row for one
        // ask and take a distinct ask of his off his page.
        if words.is_empty() { out.push(row); continue }
        // TWO ROWS ARE ONE ASK WHEN THE WORD THAT FILED THEM TIES THEM ([`twin_of`]): the fold takes the twins a reader
        // filed beside the ask it repeats, and does NOT take two rows whose gists only happen to hold the same words —
        // the live record holds such rows on purpose, each the record of one word of his, and folding them would take
        // one of his rows out of the file's own record.
        let Some(head) = firsts.get(&words).copied().filter(|h| twin_of(&out[*h], &row)) else {
            firsts.insert(words, out.len()); out.push(row); continue
        };
        // THE FIRST IS THE OLDEST OF HIS WORDS ON IT, and the twin the later one: that is what "a later twin folded
        // into the first" means. The file is written in id order, so its order says nothing of either.
        let later_is_newer = epoch(&out[head].at).zip(epoch(&row.at)).is_some_and(|(then, now)| now >= then);
        let (keep, twin) = if later_is_newer { (out[head].clone(), row) } else { (row, out[head].clone()) };
        let mut keep = keep;
        // Its records join the first's, in the order he wrote them; an id already there is not filed twice.
        for rid in &twin.records {
            if !keep.records.iter().any(|x| joins(x, rid)) { keep.records.push(rid.clone()); }
        }
        keep.id = ask_id(&keep.records);
        for part in &twin.parts {
            if !keep.parts.contains(part) { keep.parts.push(part.clone()); }
        }
        // The newer state, and what it stood on, goes to the first; the older keeps what the first already has.
        if twin.ts > keep.ts {
            keep.at = twin.at.clone();
            keep.state = twin.state.clone();
            keep.task = twin.task.clone();
            keep.evidence = twin.evidence.clone();
            keep.missing = twin.missing.clone();
            keep.card = twin.card.clone();
            keep.by = twin.by.clone();
        }
        folded += 1;
        // THE TWIN SAYS THE ID OF THE ASK IT IS, and the ask's own id moves with the records that just joined: the
        // mark is the id the ask stands under NOW, and `moved` says where it stands at the end of this pass, so a third
        // fold that moves it again brings every mark that names it along.
        let mark = keep.id.clone();
        // THE ASK'S OWN ID MOVES WITH THE RECORDS THAT JUST JOINED: the id it stood under BEFORE is read from the row
        // still standing at `head`, and put down beside the id it stands under now, so a mark written by an earlier
        // fold that names the older id is brought to the newer at the end of this pass, below.
        let was = out[head].id.clone();
        out[head] = keep;
        out.push(Row { same: mark.clone(), ..twin });
        if was != mark { moved.insert(was, mark); }
    }
    let stands: Vec<String> = out.iter().filter(|r| r.same.is_empty()).map(|r| r.id.clone()).collect();
    // A mark that names an id no ask stands under is the id of an ask that itself moved: the ask that carries it
    // (joined by its first eight characters, as a record and a task id are) is the one it says.
    for row in out.iter_mut() {
        let mut now = row.same.clone();
        // THE MARK FOLLOWS THE ASK WHEREVER IT WENT: a third fold moves the ask's id again, and a mark that names an
        // id the file no longer holds is walked to the id the ask stands under now.
        while let Some(next) = moved.get(&now).cloned() { now = next; }
        if now != row.same {
            row.same = now;
        } else if let Some(next) = stands.iter().find(|id| joins(id, &row.same)).cloned() {
            row.same = next;
        }
    }
    *rows = out;
    folded
}

/// Set each row's state from its task.
pub fn restate(global: &Path, rows: &mut [Row], now: f64) -> usize {
    let wanted: BTreeSet<String> = rows.iter().filter(|r| !judged(r)).flat_map(|r| &r.records).filter_map(|r| r.get(..JOIN_PREFIX)).map(str::to_string).collect();
    let held: BTreeSet<&str> = rows.iter().flat_map(|r| std::iter::once(r.task.as_str()).chain(r.parts.iter().map(|p| p.task.as_str()))).filter(|t| !t.is_empty()).collect();
    let named: BTreeSet<&str> = rows.iter().filter(|r| waits_by_hand(r)).filter_map(|r| task_in(&r.evidence)).collect();
    if wanted.is_empty() && held.is_empty() && named.is_empty() {
        return 0;
    }
    let keep = |t: &Map<String, Value>| held.contains(record::s(t, "id")) || (named.contains(record::s(t, "id")) && !abandoned(t)) || !(abandoned(t) || names(t, &wanted).is_empty());
    let store = fleetd_tasks::Tasks::open(global);
    let Ok(mut tasks) = store.rows_where(keep) else { return 0 };
    let ended: Vec<String> = tasks.iter().filter_map(Value::as_object).filter(|t| record::closed(t) && !abandoned(t)).map(|t| record::s(t, "id").to_string()).collect();
    let Ok(mut whole) = store.full_rows(&ended) else { return 0 };
    for task in &mut tasks {
        if let Some(full) = task["id"].as_str().and_then(|id| whole.remove(id)).filter(|f| f.as_object().is_some_and(record::closed)) {
            *task = full;
        }
    }
    stand(rows, &tasks, &wanted, now)
}

/// A session's words it marks answered (true) or not, by record id: handed in by the program above, which links the crate
/// that keeps the mark.
pub type AnsweredFn = dyn Fn(&Path, &str) -> BTreeMap<String, bool> + Send + Sync;

/// A row no task holds stands as `answered` while every word of it was answered in the session that heard it, and as
/// `nobody` while one was not. A row with a word nothing can say that of stays as it is.
fn answer(global: &Path, rows: &mut [Row], said: &AnsweredFn, now: f64) -> usize {
    let free = |r: &Row| r.parts.is_empty() && r.task.is_empty() && matches!(r.state.as_str(), "nobody" | "answered");
    if !rows.iter().any(free) {
        return 0;
    }
    let Ok(bytes) = fleetd_infra::fs::read_regular(&record_path(global, None, None)) else { return 0 };
    // By the first eight characters of a record id: the whole id, and the session that heard it.
    let heard: BTreeMap<String, (String, String)> = String::from_utf8_lossy(&bytes)
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter_map(|w| Some((w["id"].as_str()?.get(..JOIN_PREFIX)?.to_string(), (w["id"].as_str()?.to_string(), w["session"].as_str()?.to_string()))))
        .collect();
    let mut read: BTreeMap<&str, BTreeMap<String, bool>> = BTreeMap::new();
    let mut changed = 0;
    for row in rows.iter_mut().filter(|r| free(r)) {
        let marks: Vec<Option<bool>> = row.records.iter().map(|r| {
            let (id, session) = heard.get(r.get(..JOIN_PREFIX)?)?;
            read.entry(session).or_insert_with(|| said(global, session)).get(id).copied()
        }).collect();
        let state = if marks.contains(&Some(false)) {
            "nobody"
        } else if !marks.is_empty() && marks.iter().all(|m| *m == Some(true)) {
            "answered"
        } else {
            continue;
        };
        if row.state != state {
            row.state = state.to_string();
            row.ts = now;
            changed += 1;
        }
    }
    changed
}

/// The keys a task carries that are CHATTER about a record, not the task's own word for what it is about.
const CHATTER: [&str; 2] = ["comments", "comment_archives"];

/// The records of `wanted` named in `text`, by their first eight characters.
fn named_in(text: &str, wanted: &BTreeSet<String>) -> BTreeSet<String> {
    text.split(|c: char| !c.is_ascii_hexdigit()).filter(|w| wanted.contains(*w)).map(str::to_string).collect()
}

/// The records of `wanted` a task row names by its OWN words, by their first eight characters. Each task is written
/// out once, less [`CHATTER`]: a record named only in a comment is a record the task talks about, not one it works on.
fn names(t: &Map<String, Value>, wanted: &BTreeSet<String>) -> BTreeSet<String> {
    let text = t.iter().filter(|(k, _)| !CHATTER.contains(&k.as_str())).fold(String::new(), |mut acc, (_, v)| {
        acc.push_str(&v.to_string());
        acc
    });
    named_in(&text, wanted)
}

/// The records of `wanted` a task row names anywhere, its [`CHATTER`] included.
fn names_whole(t: &Map<String, Value>, wanted: &BTreeSet<String>) -> BTreeSet<String> {
    named_in(&serde_json::to_string(t).unwrap_or_default(), wanted)
}

fn abandoned(t: &Map<String, Value>) -> bool {
    ["state", "status"].iter().any(|k| record::s(t, k).starts_with("abandoned"))
}

/// Whether somebody judged this row and gave it no task.
fn judged(row: &Row) -> bool {
    if !row.parts.is_empty() { return row.state == "dropped"; }
    row.task.is_empty() && !matches!(row.state.as_str(), "nobody" | "work" | "answered")
}

/// An ask that waits on him with no task on it: the state stands only while nothing looks at it again.
fn waits_by_hand(row: &Row) -> bool { row.task.is_empty() && row.state == "waits" }

/// The task id an ask's evidence names as its own, and only then.
fn task_in(text: &str) -> Option<&str> {
    const HEAD: &str = "task/";
    let mut found: Option<&str> = None;
    let mut at = 0;
    while let Some(hit) = text[at..].find(HEAD) {
        let begin = at + hit;
        let rest = &text[begin + HEAD.len()..];
        let digits = rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len());
        let id = (digits > 0).then(|| &text[begin..begin + HEAD.len() + digits]);
        match (found, id) {
            (None, Some(id)) => found = Some(id),
            (Some(first), Some(id)) if first != id => return None,
            _ => {}
        }
        at = begin + HEAD.len() + digits;
    }
    found
}

fn has_seen_prefix(s: &str, require_colon: bool) -> bool {
    let trimmed = s.trim_start_matches(|c: char| {
        c.is_whitespace() || matches!(c, '*' | '_' | '`' | '#' | '>' | '-' | '—' | '–' | ':' | ';' | ',' | '.')
    });
    let Some(rest) = trimmed.strip_prefix("SEEN") else { return false };
    let rest = rest.trim_start_matches(|c: char| matches!(c, '*' | '_' | '`'));
    if rest.starts_with(':') {
        return true;
    }
    !require_colon && (rest.is_empty() || !rest.starts_with(|c: char| c.is_ascii_alphanumeric()))
}

fn seen_at_close(why: &str) -> bool {
    if why.contains("LOOKED") {
        return false;
    }
    let words: Vec<String> = why
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_ascii_lowercase)
        .collect();
    const NEGATIVES: &[&[&str]] = &[
        &["not", "seen"],
        &["not", "met"],
        &["unmet"],
        &["seen", "in", "part"],
        &["no", "seen"],
        &["without", "seen"],
    ];
    if NEGATIVES.iter().any(|pat| words.windows(pat.len()).any(|w| w.iter().map(String::as_str).eq(pat.iter().copied()))) {
        return false;
    }
    if why.lines().any(|line| has_seen_prefix(line, true)) {
        return true;
    }
    let mut rest = why;
    loop {
        rest = rest.trim_start_matches(|c: char| {
            c.is_whitespace() || matches!(c, '*' | '_' | '`' | '#' | '>' | '-' | '—' | '–' | ':' | ';' | ',' | '.' | '+' | '/')
        });
        if has_seen_prefix(rest, false) {
            return true;
        }
        if let Some(after_open) = rest.strip_prefix('(') {
            let mut depth = 1usize;
            let mut end = None;
            for (idx, ch) in after_open.char_indices() {
                match ch {
                    '(' => depth += 1,
                    ')' => {
                        depth -= 1;
                        if depth == 0 {
                            end = Some(idx + 1);
                            break;
                        }
                    }
                    _ => {}
                }
            }
            let Some(idx) = end else { return false };
            rest = &after_open[idx..];
            continue;
        }
        let tok_len = rest.find(|c: char| !c.is_ascii_alphanumeric()).unwrap_or(rest.len());
        let tok = &rest[..tok_len];
        if tok.len() >= 7 && tok.bytes().all(|b| b.is_ascii_hexdigit()) {
            rest = &rest[tok_len..];
            continue;
        }
        return false;
    }
}

fn comment_look(c: &Value) -> Option<bool> {
    let raw = ["text", "body"].iter().find_map(|k| c.get(*k).and_then(Value::as_str))?;
    let said = raw.trim_start_matches(|ch: char| !ch.is_ascii_alphanumeric());
    let mut words = said.split(|ch: char| !ch.is_ascii_alphanumeric()).filter(|w| !w.is_empty());
    let w0 = words.next()?;
    let w1 = words.next().map(str::to_ascii_lowercase);
    let w2 = words.next().map(str::to_ascii_lowercase);
    let l0 = w0.to_ascii_lowercase();
    if matches!(
        (l0.as_str(), w1.as_deref(), w2.as_deref()),
        ("not", Some("seen" | "met"), _) | ("unmet", _, _) | ("seen", Some("in"), Some("part"))
    ) {
        return Some(false);
    }
    (w0 == "SEEN").then_some(true)
}

fn seen_working(t: &Map<String, Value>) -> bool {
    let mut look: Option<(Option<f64>, bool)> = None;
    for c in t.get("comments").and_then(Value::as_array).into_iter().flatten() {
        let Some(ok) = comment_look(c) else { continue };
        let at = ["at", "ts"].iter().find_map(|k| c.get(*k).and_then(Value::as_f64));
        let replace = match look {
            None | Some((None, _)) => true,
            Some((Some(prev), _)) => at.is_none_or(|cur| cur >= prev),
        };
        if replace {
            look = Some((at, ok));
        }
    }
    // A native close keeps its words and time in `closed.{why,at}`, a routed one in `closed_reason` / `closed_at`.
    let shut = t.get("closed");
    let close_at = shut
        .and_then(|c| c.get("at"))
        .and_then(Value::as_f64)
        .or_else(|| t.get("closed_at").and_then(Value::as_f64));
    let at_close = [shut.and_then(|c| c.get("why")), t.get("closed_reason")]
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .any(seen_at_close);
    match look {
        Some((Some(at), false)) => at_close && close_at.is_some_and(|cat| at <= cat),
        Some((None, false)) => false,
        Some((_, true)) => true,
        None => at_close,
    }
}

/// When a closed task ended, by its own stamp, else its last write. None when it says neither.
fn ended_at(t: &Map<String, Value>) -> Option<f64> {
    let stamp = |v: &Value| v.as_f64().or_else(|| v.as_str().and_then(epoch));
    let own = t.get("closed").and_then(|c| c.get("at")).filter(|v| !v.is_null()).and_then(stamp);
    own.or_else(|| t.get("closed_at").filter(|v| !v.is_null()).and_then(stamp))
        .or_else(|| t.get("last_updated").and_then(stamp))
        .or_else(|| t.get("at").and_then(stamp))
}

fn epoch(text: &str) -> Option<f64> { fleetd_infra::time::UtcTimestamp::parse_iso_utc(text).map(|at| at.as_unix_f64()) }

fn task_beats(cand: &str, cand_state: &str, prev: &str, prev_state: &str, ended: &BTreeMap<String, f64>) -> bool {
    let cand_open = matches!(cand_state, "work" | "waits");
    let prev_open = matches!(prev_state, "work" | "waits");
    if cand_open != prev_open { return cand_open; }
    if cand_open { return cand > prev; }
    match (ended.get(cand), ended.get(prev)) {
        (Some(c), Some(p)) if c != p => c > p,
        (Some(_), None) => true,
        (None, Some(_)) => false,
        _ => (cand_state == "works") > (prev_state == "works") || ((cand_state == "works") == (prev_state == "works") && cand > prev),
    }
}

/// A row whose task holds it by CHATTER ALONE: the task speaks of the record in its comments, yet says nothing of it in its own words.
///
/// A task the reader did not bring, a task a hand linked that speaks of no record at all, a task whose own words do
/// name the record, and a row whose evidence a hand wrote: each is left exactly as it stands.
fn borrowed(rows: &mut [Row], tasks: &[Value], wanted: &BTreeSet<String>, now: f64) -> usize {
    let held: BTreeMap<&str, &Map<String, Value>> = tasks.iter().filter_map(Value::as_object)
        .filter_map(|t| Some((record::s(t, "id"), t))).collect();
    let mut changed = 0;
    for row in rows.iter_mut() {
        let Some(t) = held.get(row.task.as_str()) else { continue };
        // Only a row standing as `work` says an OPEN task is on it. Every other state was put there by a hand or by a
        // closed task's own look, and a hand that filed `waits` on the task its evidence names must not be undone by
        // clearing the evidence that names it.
        if row.state != "work" || !row.parts.is_empty() || !row.evidence.starts_with(&format!("{},", row.task)) {
            continue;
        }
        if names_whole(t, wanted).is_empty() || !names(t, wanted).is_empty() {
            continue;
        }
        if row.by.contains(HAND) {
            continue;
        }
        row.task.clear();
        row.evidence.clear();
        row.state = "nobody".to_string();
        row.ts = now;
        changed += 1;
    }
    changed
}

/// Which part of an order a task takes: one of the named ones by number (from 1), the whole, or a part of its own.
#[derive(Debug, PartialEq)]
enum Takes { Nth(usize), All, More }

/// The tasks that take a part of an order, by the first eight characters of its record: id, title and which part.
type Takers = BTreeMap<String, Vec<(String, String, Takes)>>;

/// What a task's refs say it takes: `owner-words:ID`, `owner-words:ID/3`, `owner-words:ID/all`. Its refs alone: a task that
/// only quotes an order in its words does no part of it.
fn takes(t: &Map<String, Value>) -> Vec<(String, Takes)> {
    t.get("refs").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).filter_map(|r| {
        let (id, part) = match r.strip_prefix("owner-words:")?.split_once('/') { Some((id, part)) => (id, part), None => (r.strip_prefix("owner-words:")?, "") };
        let part = match part { "" => Takes::More, "all" => Takes::All, n => Takes::Nth(n.parse().ok().filter(|n| *n > 0)?) };
        Some((id.get(..JOIN_PREFIX)?.to_string(), part))
    }).collect()
}

/// What an order says while its last part has ended and somebody who knows the whole has not yet had a day to read it.
const READ_FIRST: &str = "every part has ended; it closes a day after this unless a part is added";
/// That day.
const READ_FIRST_S: f64 = 86_400.0;

/// Where an order of several parts stands, or None when nothing moved. One ended task never ends it: every part's task
/// has, or the one task that took the whole.
fn stand_whole(row: &Row, by_part: &Takers, by_id: &BTreeMap<String, &'static str>, given_up: &BTreeSet<String>, now: f64) -> Option<Row> {
    let mut next = row.clone();
    let state = |task: &str| by_id.get(task).copied();
    let ended = |task: &str| matches!(state(task), Some("works" | "built"));
    for part in next.parts.iter_mut().filter(|p| given_up.contains(&p.task)) { part.task.clear(); }
    let mut all = None;
    for (task, title, part) in row.records.iter().filter_map(|r| by_part.get(r.get(..JOIN_PREFIX)?)).flatten() {
        match part {
            Takes::All => all = Some(task).filter(|t| ended(t)).or(all),
            Takes::Nth(n) if *n <= next.parts.len() => {
                let held = &mut next.parts[n - 1].task;
                if held.is_empty() || (ended(held) && !ended(task)) { held.clone_from(task); }
            }
            _ if next.parts.iter().any(|p| p.task == *task) => {}
            _ => next.parts.push(Part { what: title.clone(), task: task.clone() }),
        }
    }
    let open: Vec<&Part> = next.parts.iter().filter(|p| !ended(&p.task)).collect();
    let done = next.parts.len() - open.len();
    let last = next.parts.iter().rev().map(|p| p.task.clone()).find(|t| !t.is_empty()).unwrap_or_default();
    let (task, now_state, evidence, missing) = if let Some(task) = all {
        (task.clone(), state(task).unwrap_or("built"), format!("{task} took the whole of it and ended"), String::new())
    } else if open.is_empty() {
        let seen = if next.parts.iter().all(|p| state(&p.task) == Some("works")) { "works" } else { "built" };
        let read = over(row) || (row.evidence == READ_FIRST && now - row.ts >= READ_FIRST_S);
        if read { (last, seen, format!("all {done} parts ended"), String::new()) } else { (last, "work", READ_FIRST.to_string(), String::new()) }
    } else {
        let on: Vec<&&Part> = open.iter().filter(|p| !p.task.is_empty()).collect();
        let first = on.iter().find(|p| state(&p.task) != Some("waits")).or(on.first()).map(|p| p.task.clone()).unwrap_or_default();
        let word = if last.is_empty() { "nobody" } else if on.len() == open.len() && on.iter().all(|p| state(&p.task) == Some("waits")) { "waits" } else { "work" };
        let left: Vec<String> = open.iter().map(|p| format!("{} ({})", p.what, if p.task.is_empty() { "no task" } else { &p.task })).collect();
        (first, word, format!("{done} of {} parts ended", next.parts.len()), left.join("; "))
    };
    next.task = task;
    next.state = now_state.to_string();
    next.evidence = evidence;
    next.missing = missing;
    let same = next.parts == row.parts && next.task == row.task && next.state == row.state && next.evidence == row.evidence && next.missing == row.missing;
    next.ts = now;
    (!same).then_some(next)
}

fn stand(rows: &mut [Row], tasks: &[Value], wanted: &BTreeSet<String>, now: f64) -> usize {
    borrowed(rows, tasks, wanted, now);
    let mut by_id: BTreeMap<String, &'static str> = BTreeMap::new();
    let mut by_ev: BTreeMap<String, String> = BTreeMap::new();
    let mut by_record: BTreeMap<String, String> = BTreeMap::new();
    let mut by_part: Takers = BTreeMap::new();
    let mut given_up: BTreeSet<String> = BTreeSet::new();
    let mut ended: BTreeMap<String, f64> = BTreeMap::new();
    for value in tasks {
        let Some(t) = value.as_object() else { continue };
        let id = record::s(t, "id").to_string();
        if abandoned(t) {
            given_up.insert(id);
            continue;
        }
        let open = !record::closed(t);
        if let Some(at) = ended_at(t).filter(|_| !open) { ended.insert(id.clone(), at); }
        let state = if open && fleetd_infra::owner_wait::marked_waits_on_owner(value) { "waits" } else if open { "work" }
            else if seen_working(t) { "works" } else { "built" };
        // Where the task gives the row its state, the evidence is the task's own, so an old sentence cannot stand beside a new state.
        let sha = t.get("closed_commit").and_then(Value::as_object).and_then(|o| o.get("sha")).and_then(Value::as_str).unwrap_or("");
        let ev = if open { format!("{id}, open") } else if sha.is_empty() { format!("{id}, ended") } else { format!("{id}, ended {sha}") };
        // An open task beats closed; among closed ones a timestamped newer task beats an older or dateless one,
        // independent of task iteration order.
        for r in names(t, wanted) {
            let wins = by_record
                .get(&r)
                .is_none_or(|prev| by_id.get(prev.as_str()).is_none_or(|ps| task_beats(&id, state, prev, ps, &ended)));
            if wins { by_record.insert(r, id.clone()); }
        }
        for (r, part) in takes(t) { by_part.entry(r).or_default().push((id.clone(), record::s(t, "title").to_string(), part)); }
        by_id.insert(id.clone(), state);
        by_ev.insert(id, ev);
    }
    let mut changed = 0;
    for row in rows.iter_mut().filter(|row| !judged(row) || waits_by_hand(row)) {
        if !row.parts.is_empty() {
            let next = stand_whole(row, &by_part, &by_id, &given_up, now);
            if let Some(next) = next { *row = next; changed += 1; }
            continue;
        }
        // A row whose task was given up is judged like one without a task.
        if given_up.contains(&row.task) {
            row.task.clear();
            row.evidence.clear();
            row.state = "nobody".to_string();
            row.ts = now;
            changed += 1;
        }
        let task = if row.task.is_empty() {
            // A task that ended before he asked again answers the word it names, not the newer one that opened the ask.
            let asked = epoch(&row.at);
            let before = |t: &String| ended.get(t).zip(asked).is_some_and(|(end, asked)| *end < asked);
            let named = |r: &String| by_record.get(r.get(..JOIN_PREFIX)?);
            let one = row.records.len() == 1;
            let mut best: Option<&String> = None;
            for r in &row.records {
                let Some(t) = named(r).filter(|t| !before(t) || one) else { continue };
                let Some(&st) = by_id.get(t.as_str()) else { continue };
                if best.is_none_or(|prev| by_id.get(prev.as_str()).is_none_or(|ps| task_beats(t, st, prev, ps, &ended))) {
                    best = Some(t);
                }
            }
            best.cloned()
                // The evidence an ask filed by hand carries names the task it waits on, so that task is read again.
                .or_else(|| task_in(&row.evidence).filter(|t| by_id.contains_key(*t)).map(str::to_owned))
        } else {
            Some(row.task.clone())
        };
        let Some((task, state)) = task.and_then(|t| { let s = *by_id.get(&t)?; Some((t, s)) }) else { continue };
        // A closed task without a SEEN line does not take back what somebody saw working.
        let state = if state == "built" && row.state == "works" { "works" } else { state };
        let ev = by_ev.get(&task).map(String::as_str).unwrap_or("");
        if row.task != task || row.state != state || row.evidence != ev {
            row.task = task;
            row.state = state.to_string();
            row.evidence = ev.to_string();
            row.ts = now;
            changed += 1;
        }
    }
    changed
}

fn backfill_cards(global: &Path, rows: &mut [Row]) {
    // Most asks join no card and are looked at again every pass, so the record and the ledgers are read once for all of them.
    let words = words_of(&record_path(global, None, None), &rows.iter().filter(|r| r.card.is_empty()).flat_map(|r| &r.records).map(String::as_str).collect());
    if words.values().all(|w| w.place.is_none()) {
        return;
    }
    let cards = cards(global);
    for row in rows.iter_mut().filter(|r| r.card.is_empty()) {
        let hit = row.records.iter().filter_map(|rid| words.get(rid)).find_map(|w| card_hit(&cards, &w.id, w.place.as_ref()));
        if let Some((id, _)) = hit {
            row.card = id;
        }
    }
}

/// One pass: seed the file when it holds nothing, then read the record past the cursor, then set each row's state from
/// its task, or from whether its word was answered (`said`). `apply` is false for a dry look, which reads and tells and
/// writes nothing.
pub fn run_at(global: &Path, state_root: &Path, now: f64, apply: bool, settings: &crate::settings::Settings, ask: &AskRouteFn, said: Option<&AnsweredFn>) -> Got {
    let mut seed_lines = Vec::new();
    if apply && read(global).is_empty() {
        match seed(global, now) {
            Ok((n, bad)) => {
                seed_lines.extend(bad);
                seed_lines.push(format!("{STEP}: seeded {n} rows from the journal tsv"));
            }
            // A fleet without a census begins with his next word: no fault.
            Err(why) => seed_lines.push(why),
        }
    }
    // Restate existing rows BEFORE reading new words so tasks that closed inside the hourly window move out of
    // "work"/"waits" before join_word decides whether a new owner word reopens the ask.
    let mut rows = read(global);
    let told: BTreeSet<String> = rows.iter().filter(|r| r.evidence == READ_FIRST).filter_map(|r| r.records.first().cloned()).collect();
    let pre_restated = restate(global, &mut rows, now);
    let mut got = follow_rows(global, state_root, rows, now, apply, settings, ask);
    if !seed_lines.is_empty() {
        seed_lines.extend(got.lines);
        got.lines = seed_lines;
    }
    let mut rows = got.rows.clone();
    got.folded = fold_twins(&mut rows);
    let post_restated = if got.added > 0 || got.joined > 0 || got.folded > 0 {
        restate(global, &mut rows, now)
    } else {
        0
    };
    got.restated = pre_restated + post_restated;
    if apply {
        if let Some(said) = said {
            got.restated += answer(global, &mut rows, said, now);
        }
        backfill_cards(global, &mut rows);
    }
    got.tell = rows.iter().filter(|r| r.evidence == READ_FIRST && !told.contains(&r.records[0])).map(|r| {
        let id = r.records[0].get(..JOIN_PREFIX).unwrap_or(&r.records[0]);
        let to = if r.seat.is_empty() { String::new() } else { format!("@{} ", r.seat) };
        let parts: Vec<String> = r.parts.iter().map(|p| format!("{} ({})", p.what, p.task)).collect();
        format!("{to}[ACT] The owner's order {id} closes in a day: each of its parts has ended: {}. Is the whole of it done? If not, `fab task add` what is missing with --ref owner-words:{id}, and it stays open.", parts.join("; "))
    }).collect();
    if apply {
        if let Some(Err(why)) = (!rows.is_empty()).then(|| write(global, &rows)) {
            got.errors += 1;
            got.lines.push(why);
        }
    } else {
        got.lines.push(format!("{STEP}: report only; `fleet gc --step {STEP} --apply` writes the file"));
    }
    got.rows = rows;
    got.lines.insert(0, format!("{STEP}: {} rows, {} new asks, {} joined, {} restated, {} registed, {} folded", got.rows.len(), got.added, got.joined, got.restated, got.registed, got.folded));
    got
}

/// The count the page must match: the rows the file holds, by the seven words.
pub fn census(rows: &[Row]) -> Vec<(String, usize)> {
    STATES.iter().map(|s| (s.to_string(), rows.iter().filter(|r| r.state == *s).count())).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// These words reach no model: no route is set.
    fn no_reader(_: &Path, _: &Path, _: &str, _: &str) -> Result<String, String> { Err("no reader in this test".into()) }

    /// The hourly pass over the word record, as the resident runs it: the state root is `<global>/fleetd-front`.
    fn follow(global: &Path, now: f64, apply: bool, settings: &crate::settings::Settings, ask: &AskRouteFn) -> Got {
        follow_rows(global, &global.join("fleetd-front"), read(global), now, apply, settings, ask)
    }

    fn row(records: &[&str], state: &str, task: &str) -> Row {
        let records: Vec<String> = records.iter().map(|r| r.to_string()).collect();
        Row { v: V, id: ask_id(&records), at: "2026-12-23T10:00:00Z".into(), records, project: String::new(), seat: String::new(), gist: "mend the gate".into(),
            state: state.into(), task: task.into(), evidence: String::new(), missing: String::new(), by: "a census".into(), ts: 1.0, card: String::new(), same: String::new(), parts: Vec::new() }
    }

    // danger: secret: a file filled by hand has no cursor; every word he ever wrote would go to a model of another house.
    #[test]
    fn a_first_pass_over_a_filled_file_asks_about_none_of_his_older_words() {
        let global = std::env::temp_dir().join(format!("his-asks-first-{}", std::process::id())).join("_global");
        let record = record_path(&global, None, None);
        std::fs::create_dir_all(record.parent().unwrap()).unwrap();
        std::fs::create_dir_all(global.join(".state")).unwrap();
        std::fs::write(&record, format!("{}\n", json!({"id": "aaaaaaaa-1", "at": "2026-12-01T10:00:00Z", "text": "old"}))).unwrap();
        write(&global, &[row(&["bbbbbbbb-1"], "works", "")]).unwrap();
        follow(&global, 2.0, true, &crate::settings::Settings::default(), &no_reader);
        let cur = load_cursor(&global);
        assert!(cur.pending.is_empty() && !cur.from.is_empty() && cur.offset > 0, "{cur:?}");
        use std::io::Write as _;
        std::fs::write(fleetd_infra::ownerwords::withdrawn_path(&record), format!("{}\n", json!({"act": "withdraw", "id": "dddddddd-1"}))).unwrap();
        let mut more = std::fs::OpenOptions::new().append(true).open(&record).unwrap();
        writeln!(more, "{}", json!({"id": "dddddddd-1", "at": "2999-01-01T00:00:00Z", "text": "withdrawn"})).unwrap();
        writeln!(more, "{}", json!({"id": "cccccccc-1", "at": "2999-01-01T00:00:00Z", "text": "new"})).unwrap();
        follow(&global, 3.0, true, &crate::settings::Settings::default(), &no_reader);
        assert_eq!(load_cursor(&global).pending, ["cccccccc-1"]);
        std::fs::remove_dir_all(global.parent().unwrap()).unwrap();
    }

    // danger: reached-people: an ask nobody has keeps its state for ever when its task is never found by the record's id.
    #[test]
    fn a_task_that_names_the_record_says_where_the_ask_stands() {
        let mut rows = vec![
            row(&["aaaaaaa1-0000"], "nobody", ""), row(&["aaaaaaa2-0000"], "work", "task/2"), row(&["aaaaaaa3-0000"], "work", "task/3"),
            row(&["aaaaaaa4-0000"], "works", ""), row(&["aaaaaaa5-0000"], "works", "task/5"),
        ];
        let tasks = vec![
            json!({"id": "task/1", "state": "open", "labels": ["waits:owner"], "next": "his word, record aaaaaaa1 and aaaaaaa4"}),
            json!({"id": "task/2", "state": "done", "closed_commit": {"sha": "abcd1234abcd"}}),
            json!({"id": "task/3", "state": "done", "comments": [{"text": "SEEN: I ran it"}]}),
            json!({"id": "task/5", "state": "done"}),
            json!({"id": "task/6", "state": "abandoned"}),
        ];
        let wanted = ["aaaaaaa1", "aaaaaaa2", "aaaaaaa3", "aaaaaaa5"].map(String::from).into();
        assert_eq!(stand(&mut rows, &tasks, &wanted, 2.0), 4);
        let states: Vec<&str> = rows.iter().map(|r| r.state.as_str()).collect();
        assert_eq!(states, ["waits", "built", "works", "works", "works"]);
        assert_eq!(rows[0].task, "task/1");
        // Where the task gives the row its state, the evidence is the task's own, so an old sentence cannot stand beside a new state.
        assert_eq!(rows[0].evidence, "task/1, open");
        assert_eq!(rows[1].evidence, "task/2, ended abcd1234abcd");
        // A row whose task was given up is judged like one without a task.
        let mut given_up = vec![row(&["aaaaaaa6-0000"], "work", "task/6")];
        stand(&mut given_up, &tasks, &wanted, 3.0);
        assert_eq!((given_up[0].state.as_str(), given_up[0].task.as_str()), ("nobody", ""));
        for (state, key, words, want) in [
            ("done", "closed", "abcd1234abcd SEEN: I ran it, it said \"ok\"", "works"),
            ("done", "closed", "abcd1234abcd\nSEEN on the live page", "works"),
            ("done", "closed", "abcd1234abcd (read by another seat) SEEN: I ran it", "works"),
            ("done", "closed_reason", "SEEN: I ran it", "works"),
            ("open", "closed", "abcd1234abcd SEEN: I ran it", "work"),
            ("done", "closed", "abcd1234abcd a SEEN comment counts now", "built"),
            ("done", "closed", "abcd1234abcd NOT SEEN live", "built"),
            ("done", "closed", "SEEN: the first half. Not seen: the rest", "built"),
            ("done", "closed", "LOOKED, live, unmet. SEEN: I ran it", "built"),
            ("done", "closed", "duplicate-of task/1", "built"),
            ("done", "closed", "withdrawn by the owner", "built"),
        ] {
            let mut task = json!({"id": "task/8", "state": state});
            task[key] = if key == "closed" { json!({"why": words}) } else { json!(words) };
            let mut one = vec![row(&["aaaaaaa8-0000"], "work", "task/8")];
            stand(&mut one, &[task], &wanted, 3.0);
            assert_eq!(one[0].state, want, "{words}");
        }
        // A task its evidence names is read again: one that has ended says where the ask stands now, and one still open
        // leaves it where it is.
        let mut hand = vec![row(&["ccccccc1-0000"], "waits", ""), row(&["ccccccc2-0000"], "waits", "")];
        hand[0].evidence = "task/3 open, waits-for him talking the page over".into();
        hand[1].evidence = "task/9 open, waits-for his sign-in".into();
        let more = [tasks[2].clone(), json!({"id": "task/9", "state": "abandoned"})];
        assert_eq!(stand(&mut hand, &more, &BTreeSet::new(), 4.0), 1, "only the ended task moves its ask: {hand:?}");
        assert_eq!((hand[0].state.as_str(), hand[0].task.as_str(), hand[0].evidence.as_str()), ("works", "task/3", "task/3, ended"));
        assert_eq!((hand[1].state.as_str(), hand[1].evidence.as_str()), ("waits", "task/9 open, waits-for his sign-in"), "a task still open leaves the ask where it stands");
        // danger: wrong: an ask that waits on him is moved off "waits" by a task its evidence only mentions in passing.
        // Where the evidence names two, none is read and the ask stays where it stands; the one task named twice is still
        // its task.
        let mut passing = vec![row(&["ccccccc3-0000"], "waits", ""), row(&["ccccccc4-0000"], "waits", "")];
        passing[0].evidence = "task/3 ended; waits for him on task/9".into();
        passing[1].evidence = "task/3 comment, then (task/3 is open)".into();
        let passing_tasks = [tasks[2].clone(), json!({"id": "task/9", "state": "open", "labels": ["waits:owner"]})];
        assert_eq!(stand(&mut passing, &passing_tasks, &BTreeSet::new(), 5.0), 1, "only the task named twice moves its ask: {passing:?}");
        assert_eq!((passing[0].state.as_str(), passing[0].task.as_str(), passing[0].evidence.as_str()), ("waits", "", "task/3 ended; waits for him on task/9"), "an ask that waits on him stays his, however many tasks its evidence names");
        assert_eq!((passing[1].state.as_str(), passing[1].task.as_str()), ("works", "task/3"));
    }

    #[test]
    fn a_task_about_the_record_does_not_become_the_task_of_its_asks() {
        // The upkeep row: it speaks of a record only in its comments, and its own words name no record.
        let upkeep = json!({"id": "task/25499", "state": "open", "next": "the record behind the page of what he asked",
            "comments": [{"text": "record 4c50b834 and 5a44de51 read the wrong state"}]});
        let wanted = ["4c50b834", "5a44de51"].map(String::from).into();
        assert!(names(upkeep.as_object().unwrap(), &wanted).is_empty(), "a comment is chatter about a record, not the task's own word");
        // A task that names a record in its own words still speaks for it.
        let own_words = json!({"id": "task/7", "state": "open", "next": "record 4c50b834"});
        assert_eq!(names(own_words.as_object().unwrap(), &wanted).into_iter().collect::<Vec<_>>(), ["4c50b834"]);
        // The nine asks stood with the upkeep row as their task and its own evidence line beside it.
        let mut rows = vec![row(&["4c50b834-0000"], "work", "task/25499"), row(&["5a44de51-0000"], "work", "task/25499")];
        for r in &mut rows { r.evidence = "task/25499, open".into(); }
        let all = vec![upkeep.clone(), own_words.clone()];
        stand(&mut rows, &all[..1], &wanted, 6.0);
        assert_eq!((rows[0].task.as_str(), rows[0].state.as_str(), rows[0].evidence.as_str()), ("", "nobody", ""),
            "a task that took an ask by its comments leaves it with no task, to be read again");
        assert_eq!(rows[1].state, "nobody");
        // The task that DOES name the record then says where the ask stands.
        let mut named = vec![row(&["4c50b834-0000"], "work", "task/25499")];
        named[0].evidence = "task/25499, open".into();
        stand(&mut named, &all, &wanted, 7.0);
        assert_eq!((named[0].task.as_str(), named[0].state.as_str()), ("task/7", "work"));
        // danger: reached-people: an ask a hand filed keeps the task and the state the hand gave it, whatever its
        // comments say: the step puts its own task only where it put the other.
        let mut by_hand = vec![row(&["4c50b834-0000"], "waits", "task/9")];
        by_hand[0].evidence = "task/9 open, waits-for him talking the page over".into();
        stand(&mut by_hand, &all[..1], &wanted, 8.0);
        assert_eq!((by_hand[0].task.as_str(), by_hand[0].state.as_str()), ("task/9", "waits"), "a hand-filed task stands");
    }

    #[test]
    fn an_order_of_several_parts_ends_only_when_each_part_has() {
        let task = |id: &str, state: &str, refs: &str| json!({"id": id, "state": state, "title": format!("do {id}"), "next": "his order 0042e745", "refs": [refs]});
        let mut rows = vec![row(&["0042e745-0000"], "nobody", "")];
        rows[0].parts = vec![Part::new("build the front".into()), Part::new("take the old code out".into())];
        let wanted: BTreeSet<String> = ["0042e745".to_string()].into();
        let mut at = 1.0;
        let mut now_is = |rows: &mut Vec<Row>, tasks: &[Value], later: f64| { at += later; stand(rows, tasks, &wanted, at); (rows[0].state.clone(), rows[0].missing.clone()) };
        let quotes = task("task/1", "done", "docs/plan.md");
        assert_eq!(now_is(&mut rows, std::slice::from_ref(&quotes), 1.0).0, "nobody", "a task that only quotes the order ended it");
        let one = [quotes.clone(), task("task/2", "done", "owner-words:0042e745/1")];
        assert_eq!(now_is(&mut rows, &one, 1.0), ("work".into(), "take the old code out (no task)".into()));
        // A task with no number is one more part; with every part ended the order still waits a day for a reader.
        let all = |last: &str| vec![quotes.clone(), one[1].clone(), task("task/3", "done", "owner-words:0042e745/2"), task("task/4", last, "owner-words:0042e745")];
        assert_eq!(now_is(&mut rows, &all("open"), 1.0), ("work".into(), "do task/4 (task/4)".into()));
        assert_eq!((now_is(&mut rows, &all("done"), 1.0).0, rows[0].evidence.as_str()), ("work".into(), READ_FIRST));
        assert_eq!(now_is(&mut rows, &all("done"), READ_FIRST_S - 1.0).0, "work");
        assert_eq!(now_is(&mut rows, &all("done"), 1.0).0, "built");
        // The one task that took the whole ends it; a dropped order stays dropped.
        let mut whole = vec![row(&["0042e745-0000"], "nobody", "")];
        whole[0].parts = vec![Part::new("all of the plan".into())];
        assert_eq!(now_is(&mut whole, &[task("task/5", "open", "owner-words:0042e745/all")], 1.0).0, "nobody");
        assert_eq!(now_is(&mut whole, &[task("task/5", "done", "owner-words:0042e745/all")], 1.0).0, "built");
        whole[0].state = "dropped".into();
        assert_eq!(now_is(&mut whole, &all("open"), 1.0).0, "dropped");

        assert_eq!(parse_parts("answer: all: the full plan, nothing left out"), ["the full plan, nothing left out"]);
        assert_eq!(parse_parts("- part: mend the gate\n- part: move the page"), ["mend the gate", "move the page"]);
        assert!(parse_parts("part: mend the gate").is_empty() && parse_parts("answer: one").is_empty() && parse_parts("none").is_empty());

        // By voice: read like any typed word, by a local reader alone; a message to one agent alone stays unread.
        let global = std::env::temp_dir().join(format!("his-asks-voice-{}", std::process::id())).join("_global");
        let _ = std::fs::remove_dir_all(global.parent().unwrap());
        std::fs::create_dir_all(global.join(".state")).unwrap();
        let said = |id: &str, to: &str| format!("{}\n", json!({"id": id, "at": "2999-01-01T00:00:00Z", "text": format!("the {to} word"), "to": to,
            "speaker_by": "console", "place": {"room": format!("dm-{to}"), "event": id}}));
        let other = format!("{}\n", json!({"id": "eeeeeee3-0000", "at": "2999-01-01T00:00:00Z", "text": "the member word", "speaker": "owner", "speaker_by": "console",
            "device": "device", "place": {"room": "all"}, "person": {"id": "acct-7", "name": "owner", "role": "member", "by": "linked"}}));
        std::fs::write(record_path(&global, None, None), said("eeeeeee1-0000", VOICE) + &said("eeeeeee2-0000", "keeper") + &other).unwrap();
        let pass = |route: &str| {
            std::fs::write(global.join("settings.json"), json!({JUDGE_KEY: [route], fleetd_infra::localread::SERVED_KEY: ["node:qwen"]}).to_string()).unwrap();
            follow(&global, 2.0, true, &crate::settings::Settings::load(&global), &|_, _, _, prompt| {
                assert!(!prompt.contains("keeper word"), "a message to one agent alone was read: {prompt}");
                assert!(!prompt.contains("member word"), "another person's words were read as an ask of his: {prompt}");
                Ok(if prompt.contains("What must be finished") { "part: mend the gate\npart: move the page" } else { "ask mend the gate and move the page" }.into())
            })
        };
        assert_eq!(pass("hosted:a").added, 0, "what he said by voice went to a reader outside");
        let got = pass("qwen@http://127.0.0.1:1/v1");
        assert_eq!(got.added, 1);
        assert_eq!(got.rows[0].parts.iter().map(|p| p.what.as_str()).collect::<Vec<_>>(), ["mend the gate", "move the page"]);
        std::fs::remove_dir_all(global.parent().unwrap()).unwrap();
    }

    // danger: lost-data: a yes of his on a card must become an ask with a state.
    #[test]
    fn his_yes_on_a_card_is_asked_about_with_the_cards_title() {
        let global = std::env::temp_dir().join(format!("his-asks-card-{}", std::process::id())).join("_global");
        let _ = std::fs::remove_dir_all(global.parent().unwrap());
        std::fs::create_dir_all(global.join(".state")).unwrap();
        let record = record_path(&global, None, None);
        std::fs::write(&record, format!("{}\n", json!({"id": "bbbbbbbb-1", "at": "2999-01-01T00:00:00Z",
            "speaker_by": "device", "place": {"room": "dm-demo-lead-a5c83081", "record": "fa9ecfbb404f"}, "text": "do it"}))).unwrap();
        // The card the word answers: an ask whose `delivered_ref` is the chat row of his word's place.
        std::fs::write(global.join(ASKS_LEDGER), format!("{}\n", json!({"id": "1daa594c", "status": "open", "source": "demo-lead",
            "title": "Call our machine and hear yourself, when parked", "delivered_ref": "fa9ecfbb404f"}))).unwrap();
        // A route, or no word is judged; the reader answers "ask" only when the card's title is in the prompt.
        std::fs::write(global.join("settings.json"), json!({ JUDGE_KEY: ["local:a"] }).to_string()).unwrap();
        let settings = crate::settings::Settings::load(&global);
        let title = "Call our machine and hear yourself, when parked".to_string();
        let reader = move |_: &Path, _: &Path, _: &str, prompt: &str| -> Result<String, String> {
            if prompt.contains(&title) { Ok("ask call the machine and hear himself when parked".into()) } else { Ok("remark".into()) }
        };
        let got = follow(&global, 2.0, true, &settings, &reader);
        assert_eq!(got.added, 1, "his yes became no ask: {}", got.lines.join("\n"));
        let row = got.rows.iter().find(|r| r.records.iter().any(|rec| rec == "bbbbbbbb-1")).expect("the ask is filed");
        assert_eq!(row.gist, "call the machine and hear himself when parked");
        assert_eq!(row.card, "1daa594c", "the card id did not join the ask: {row:?}");
        // His words stay in the file's gist alone: the record's row is never written into the file.
        assert!(!row.to_value().to_string().contains("do it"), "his words left the file: {row:?}");
        std::fs::remove_dir_all(global.parent().unwrap()).unwrap();
    }

    #[test]
    fn the_look_on_a_closed_task_is_read_from_the_record_on_disk() {
        use std::os::unix::fs::PermissionsExt as _;
        let global = std::env::temp_dir().join(format!("his-asks-cold-{}", std::process::id())).join("_global");
        let _ = std::fs::remove_dir_all(global.parent().unwrap());
        std::fs::create_dir_all(&global).unwrap();
        std::fs::write(global.join("settings.json"), json!({"tasks.fab_home": global.parent().unwrap().display().to_string()}).to_string()).unwrap();
        let ledger = global.join("follow.jsonl");
        let lines = [
            (1, "fixed", json!([{"at": 5.0, "text": "SEEN: I ran it, it said \"ok\""}])),
            (2, "abcd1234abcd SEEN: I ran it", json!([])),
            (3, "fixed", json!([])),
            (4, "abcd1234abcd SEEN: I ran it", json!([{"at": 20.0, "text": "NOT SEEN: the button is gone"}])),
            (5, "fixed", json!([{"at": 5.0, "text": "SEEN: I ran it"}, {"at": 6.0, "text": "**NOT MET**: no button"}])),
            (6, "fixed", json!([{"at": 5.0, "text": "SEEN IN PART: half"}])),
            (7, "abcd1234abcd SEEN: I ran it", json!([{"at": 5.0, "text": "NOT SEEN: not live yet"}])),
        ].map(|(n, why, comments)| format!("{}\n", json!({"id": format!("task/{n}"), "kind": "task", "state": "done", "title": format!("record aaaaaaa{n}"),
            "created": 1.0, "at": 30.0, "ev": "done", "by": "a", "closed": {"why": why, "by": "a", "at": 10.0}, "comments": comments}))).concat();
        std::fs::write(&ledger, lines).unwrap();
        std::fs::set_permissions(&ledger, std::fs::Permissions::from_mode(0o600)).unwrap();
        let mut rows: Vec<Row> = (1..=7).map(|n| row(&[format!("aaaaaaa{n}-0000").as_str()], "work", &format!("task/{n}"))).collect();
        // An ask with no task finds the closed one by the record its title names.
        rows[0].task.clear();
        restate(&global, &mut rows, 40.0);
        let states: Vec<&str> = rows.iter().map(|r| r.state.as_str()).collect();
        assert_eq!(states, ["works", "works", "built", "built", "built", "built", "works"]);
        std::fs::remove_dir_all(global.parent().unwrap()).unwrap();
    }

    #[test]
    fn seen_at_close_and_comments_reject_mid_sentence_and_negative_looks() {
        for (why, want) in [
            ("abcd1234abcd NOT\nSEEN: button missing", false),
            ("SEEN: in part — second half", false),
            ("abcd1234abcd fixed SEEN: parser in his_asks", false),
            ("abcd1234abcd closed without SEEN: (deploy pending)", false),
            ("abcd1234abcd no SEEN: yet", false),
            ("abcd1234abcd (fixed SEEN: parser)", false),
            ("abcd1234abcd SEEN: I ran it", true),
            ("abcd1234abcd (lane/x) SEEN: I ran it", true),
            ("abcd1234abcd\nSEEN: I ran it", true),
            ("abcd1234abcd fixed the bug\n- SEEN: I ran it", true),
        ] {
            assert_eq!(seen_at_close(why), want, "seen_at_close({why:?})");
        }
        let cases = [
            // Post-close UNMET comment overrides SEEN at close.
            (json!({"id": "task/1", "state": "done", "closed": {"at": 10.0, "why": "abcd1234abcd SEEN: ok"},
                "comments": [{"at": 20.0, "text": "UNMET: button missing"}]}), "built"),
            // Post-close "SEEN: in part" comment overrides SEEN at close and is never positive SEEN.
            (json!({"id": "task/2", "state": "done", "closed": {"at": 10.0, "why": "abcd1234abcd SEEN: ok"},
                "comments": [{"at": 20.0, "text": "SEEN: in part — second half"}]}), "built"),
            // "SEEN: in part" comment alone on neutral close stays built.
            (json!({"id": "task/3", "state": "done", "closed": {"at": 10.0, "why": "fixed"},
                "comments": [{"at": 5.0, "text": "SEEN: in part — second half"}]}), "built"),
            // Post-close whitespace-split "NOT\nSEEN" comment overrides SEEN at close.
            (json!({"id": "task/4", "state": "done", "closed": {"at": 10.0, "why": "abcd1234abcd SEEN: ok"},
                "comments": [{"at": 20.0, "text": "NOT\nSEEN: button missing"}]}), "built"),
            // Routed close (`closed_at` + `closed_reason`) beats an earlier pre-close NOT SEEN comment.
            (json!({"id": "task/5", "status": "closed", "closed_at": 10.0, "closed_reason": "abcd1234abcd SEEN: ok",
                "comments": [{"at": 5.0, "text": "NOT SEEN: not live yet"}]}), "works"),
            // Routed close (`closed_at` + `closed_reason`) is overridden by a newer negative comment (`ts`).
            (json!({"id": "task/6", "status": "closed", "closed_at": 10.0, "closed_reason": "abcd1234abcd SEEN: ok",
                "comments": [{"ts": 20.0, "text": "NOT MET: button missing"}]}), "built"),
            // Dateless negative comment takes back SEEN at close instead of being treated as at t=0.
            (json!({"id": "task/7", "state": "done", "closed": {"at": 10.0, "why": "abcd1234abcd SEEN: ok"},
                "comments": [{"text": "NOT SEEN: still broken"}]}), "built"),
            // Earlier positive SEEN comment does not beat a newer negative comment even if out of array order.
            (json!({"id": "task/8", "state": "done", "closed": {"at": 10.0, "why": "fixed"},
                "comments": [{"at": 20.0, "text": "Not seen: missing"}, {"at": 5.0, "text": "SEEN: ok"}]}), "built"),
        ];
        for (task, want) in cases {
            let id = task["id"].as_str().unwrap().to_string();
            let mut one = vec![row(&["bbbbbbb1-0000"], "work", &id)];
            stand(&mut one, std::slice::from_ref(&task), &BTreeSet::new(), 30.0);
            assert_eq!(one[0].state, want, "{task}");
        }
    }

    /// A decision card keeps his seat in `asker`, with no `seat` or `source`, and joins by `words_record` alone: the
    /// record row's own id, with no `delivered_ref` to fall back on. Both halves of that are what this proves.
    #[test]
    fn a_decision_card_with_asker_and_words_record_only_joins_by_the_word_id() {
        let global = std::env::temp_dir().join(format!("his-asks-decision-{}", std::process::id())).join("_global");
        let _ = std::fs::remove_dir_all(global.parent().unwrap());
        std::fs::create_dir_all(global.join(".state")).unwrap();
        let record = record_path(&global, None, None);
        std::fs::write(&record, format!("{}\n", json!({"id": "bbbbbbbb-1", "at": "2999-01-01T00:00:00Z",
            "speaker_by": "device", "place": {"room": "dm-demo-lead-a5c83081", "record": "fa9ecfbb404f"}, "text": "do it"}))).unwrap();
        // No `delivered_ref`: only `words_record`, which is the word's own id.
        std::fs::write(global.join(DECISIONS_LEDGER), format!("{}\n", json!({"id": "ccee2211", "status": "open",
            "asker": "demo-lead", "title": "Shall we spend the money, yes or no", "words_record": "bbbbbbbb-1"}))).unwrap();
        std::fs::write(global.join("settings.json"), json!({ JUDGE_KEY: ["local:a"] }).to_string()).unwrap();
        let settings = crate::settings::Settings::load(&global);
        let title = "Shall we spend the money, yes or no".to_string();
        let reader = move |_: &Path, _: &Path, _: &str, prompt: &str| -> Result<String, String> {
            if prompt.contains(&title) { Ok("ask spend the money".into()) } else { Ok("remark".into()) }
        };
        let got = follow(&global, 2.0, true, &settings, &reader);
        let row = got.rows.iter().find(|r| r.records.iter().any(|rec| rec == "bbbbbbbb-1")).expect("the ask is filed");
        assert_eq!(row.card, "ccee2211", "the decision card joined no ask: {row:?}");
        std::fs::remove_dir_all(global.parent().unwrap()).unwrap();
    }

    // danger: reached-people: each ask with no card read the whole record of his words again, 5.1 GB an hour.
    #[test]
    fn a_pass_reads_the_record_of_his_words_once_however_many_asks_have_no_card() {
        let global = std::env::temp_dir().join(format!("his-asks-reads-{}", std::process::id())).join("_global");
        let _ = std::fs::remove_dir_all(global.parent().unwrap());
        std::fs::create_dir_all(global.join(".state")).unwrap();
        let word = |n: usize| json!({"id": format!("{n:08x}-1"), "at": "2026-01-01T00:00:00Z", "speaker_by": "device",
            "place": {"room": "dm-demo-lead-a5c83081", "record": format!("chat-{n}")}, "text": "x".repeat(4096)});
        let record: String = (0..60).map(|n| format!("{}\n", word(n))).collect();
        std::fs::write(record_path(&global, None, None), &record).unwrap();
        std::fs::write(global.join(ASKS_LEDGER), format!("{}\n", json!({"id": "1daa594c", "source": "demo-lead", "title": "A card", "delivered_ref": "chat-59"}))).unwrap();
        write(&global, &(0..60).map(|n| row(&[&format!("{n:08x}-1")], "dropped", "")).collect::<Vec<_>>()).unwrap();
        let rchar = || -> usize {
            let io = std::fs::read_to_string("/proc/thread-self/io").unwrap();
            io.lines().find_map(|l| l.strip_prefix("rchar: ")).unwrap().parse().unwrap()
        };
        let before = rchar();
        let got = run_at(&global, &global, 2.0, true, &crate::settings::Settings::load(&global), &no_reader, None);
        let read = rchar() - before;
        let carded: Vec<&str> = got.rows.iter().filter(|r| r.card == "1daa594c").map(|r| r.records[0].as_str()).collect();
        assert_eq!(carded, ["0000003b-1"], "the one word its card names joins it: {}", got.lines.join("\n"));
        assert!(read < 5 * record.len(), "a pass over 60 asks read {read} bytes of a record of {}", record.len());
        std::fs::remove_dir_all(global.parent().unwrap()).unwrap();
    }

    #[test]
    fn an_answered_word_with_no_task_is_answered_until_one_stands_unanswered() {
        let global = std::env::temp_dir().join(format!("his-asks-answered-{}", std::process::id())).join("_global");
        std::fs::create_dir_all(record_path(&global, None, None).parent().unwrap()).unwrap();
        let word = |id: &str| format!("{}\n", json!({"id": id, "session": "s1"}));
        std::fs::write(record_path(&global, None, None), [word("aaaaaaa1-0000"), word("aaaaaaa2-0000")].concat()).unwrap();
        let said = |_: &Path, session: &str| -> BTreeMap<String, bool> {
            assert_eq!(session, "s1");
            [("aaaaaaa1-0000".to_string(), true), ("aaaaaaa2-0000".to_string(), false)].into()
        };
        // Rows hold a whole id or the census's first eight characters.
        let mut rows = vec![
            row(&["aaaaaaa1"], "nobody", ""), row(&["aaaaaaa2-0000"], "answered", ""), row(&["aaaaaaa1-0000", "aaaaaaa2-0000"], "nobody", ""),
            row(&["bbbbbbb1-0000"], "answered", ""), row(&["aaaaaaa1-0000"], "work", ""), row(&["aaaaaaa1-0000"], "nobody", "task/1"),
        ];
        assert_eq!(answer(&global, &mut rows, &said, 2.0), 2);
        let states: Vec<&str> = rows.iter().map(|r| r.state.as_str()).collect();
        assert_eq!(states, ["answered", "nobody", "nobody", "answered", "work", "nobody"]);
        // A task that names the record still takes an answered row.
        let tasks = [json!({"id": "task/1", "state": "open", "next": "record aaaaaaa1"})];
        assert_eq!(stand(&mut rows[..1], &tasks, &["aaaaaaa1".to_string()].into(), 3.0), 1);
        assert_eq!(rows[0].state, "work");
        std::fs::remove_dir_all(global.parent().unwrap()).unwrap();
    }

    // danger: reached-people: one answer of no known shape stopped the whole queue, the step read "ok", and his new asks
    // never reached his page with nobody told.
    #[test]
    fn a_wrong_shape_passes_on_a_dead_route_stops_and_a_pass_that_read_nothing_says_so() {
        use std::sync::{atomic::{AtomicUsize, Ordering}, Arc};
        let root = std::env::temp_dir().join(format!("his-asks-queue-{}", std::process::id()));
        let run = |tag: &str, answer: fn(&str) -> Result<String, String>| {
            let global = root.join(tag).join("_global");
            std::fs::create_dir_all(global.join(".state")).unwrap();
            let words = ["one", "two", "six"].map(|w| format!("{}\n", json!({"id": w, "at": "2999-01-01T00:00:00Z", "text": w}))).concat();
            std::fs::write(record_path(&global, None, None), words).unwrap();
            std::fs::write(global.join("settings.json"), json!({JUDGE_KEY: ["local:a"]}).to_string()).unwrap();
            let mut home = crate::gc_loop::GcHome::under(&global, &global.join("front/chat"), &global.join("front"));
            let calls = Arc::new(AtomicUsize::new(0));
            let count = calls.clone();
            home.ask_route = Some(Arc::new(move |_, _, _, prompt| { count.fetch_add(1, Ordering::SeqCst); answer(prompt) }));
            let out = home.run_pass_with(&[STEP.to_string()], true, false, true, None, &Default::default()).remove(0);
            (calls.load(Ordering::SeqCst), load_cursor(&global).pending, read(&global).len(), out.error.unwrap_or_default())
        };
        let (calls, waits, rows, why) = run("one-odd", |p| Ok(if p.ends_with("one") { "UNSHAPED" } else { "Ask: mend it" }.into()));
        assert_eq!((calls, waits, rows, why.as_str()), (6, vec!["one".to_string()], 1, ""));
        let (calls, waits, _, why) = run("dead", |_| Err("down".into()));
        assert_eq!((calls, waits), (1, ["two", "six", "one"].map(String::from).to_vec()));
        assert!(why.contains("none was read: the route gave no answer"), "{why}");
        let (calls, waits, _, why) = run("all-odd", |_| Ok("UNSHAPED".into()));
        assert_eq!((calls, waits.len()), (3, 3), "no word is asked twice in one pass");
        assert!(why.contains("none was read") && !why.contains("UNSHAPED"), "{why}");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_word_map_and_the_id_are_the_contract_s_own() {
        assert_eq!(word("SEEN"), "works");
        assert_eq!(word("LANDED"), "built");
        assert_eq!(word("WORK"), "work");
        assert_eq!(word("HIS"), "waits");
        assert_eq!(word("OFF"), "dropped");
        assert_eq!(word("DROPPED"), "dropped");
        assert_eq!(word("FORGOTTEN"), "nobody");
        assert_eq!(word("UNKNOWN"), "nobody");
        let a = ask_id(&["ab12cd34".to_string(), "cd34ab12".to_string()]);
        assert_eq!(a.len(), 12);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(a, ask_id(&["ab12cd34".to_string(), "cd34ab12".to_string()]));
        assert_ne!(a, ask_id(&["cd34ab12".to_string(), "ab12cd34".to_string()]));
    }

    #[test]
    fn local_readers_only_blocks_non_local_routes_and_short_dates_never_lock_out_words() {
        assert_eq!(census_from(&["12-22".to_string()]), "");
        let global = std::env::temp_dir().join(format!("his-asks-local-{}", std::process::id())).join("_global");
        let _ = std::fs::remove_dir_all(global.parent().unwrap());
        let record = record_path(&global, None, None);
        std::fs::create_dir_all(record.parent().unwrap()).unwrap();
        std::fs::create_dir_all(global.join(".state")).unwrap();
        std::fs::write(&record, format!("{}\n", json!({"id": "dddddddd-1", "at": "2999-01-01T00:00:00Z", "seat": "priv-seat", "text": "secret ask"}))).unwrap();
        std::fs::write(global.join("settings.json"), json!({
            JUDGE_KEY: ["bogus:hosted"],
            fleetd_infra::localread::KEY: ["priv-seat"],
        }).to_string()).unwrap();
        let settings = crate::settings::Settings::load(&global);
        let got = follow(&global, 2.0, true, &settings, &no_reader);
        let joined = got.lines.join("\n");
        assert!(joined.contains(fleetd_infra::localread::KEY), "non-local route must be skipped for local_readers_only seat: {joined}");
        // Route fallback: a skipped or failing route falls through to the next route in order without invoking skipped ones.
        let mut called = Vec::new();
        let routes = vec!["hosted:a".into(), "local:b".into(), "local:c".into()];
        let judged = judge_with(&routes, &[], "please fix", None, |r| r.starts_with("local:"), |r, _| {
            called.push(r.to_string());
            if r == "local:b" { Err("down".into()) } else { Ok("ask fix the gate".into()) }
        }).expect("fallback route answers");
        assert_eq!(called, ["local:b", "local:c", "local:c"], "the route that answers is asked for the parts too");
        assert_eq!(judged.gist.as_deref(), Some("fix the gate"));
        assert_eq!(judged.by, "local:c");
        std::fs::remove_dir_all(global.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_bare_token_is_no_answer_and_a_token_gist_is_replaced_in_place() {
        // The reader that answers `ask <token>` gets no answer: the word waits for the next route, never a token gist.
        let judged = judge_with(&["local:a".into()], &[], "fix the ledger", None, |_| true, |_, _| Ok("ask 799fefd4cb83".into()));
        assert!(judged.is_err(), "a bare token must not stand as a gist: {judged:?}");
        let judged = judge_with(&["local:a".into()], &[], "fix the ledger", None, |_| true, |_, _| Ok("ask mend the ledger status".into()));
        assert_eq!(judged.expect("a real gist answers").gist.as_deref(), Some("mend the ledger status"));
        for answer in ["ask <ID>", "ask <at most 15 plain words saying the ask>", "ask the <at most 15 plain words saying the ask>"] {
            let judged = judge_with(&["local:a".into()], &[], "fix the ledger", None, |_| true, |_, _| Ok(answer.into()));
            assert!(judged.is_err(), "the prompt's own placeholder stood as a gist: {answer} -> {judged:?}");
        }
        // Legitimate asks containing `<` comparisons or generic types must not be rejected as prompt placeholders. The
        // rule is the BRACKET: a `<` whose `>` closes it at a word break is the prompt's, and neither `<100ms` nor
        // `Vec<String>` opens one.
        for gist in [
            "keep hook p95 < 100ms",
            "cut settings < 800",
            "keep a < 5 and b > 10",
            "fix Vec<String> leak",
        ] {
            let answer = format!("ask {gist}");
            let judged = judge_with(&["local:a".into()], &[], "keep it fast", None, |_| true, |_, _| Ok(answer.clone()));
            assert_eq!(judged.unwrap_or_else(|e| panic!("comparison ask rejected as placeholder: {gist}: {e:?}")).gist.as_deref(), Some(gist));
        }

        // The same row already on the page goes back to a reader and its gist is replaced in place, keeping the task
        // and the state somebody gave it, and no second row stands beside it (no ask twice).
        let global = std::env::temp_dir().join(format!("his-asks-placeholder-{}", std::process::id())).join("_global");
        let record = record_path(&global, None, None);
        std::fs::create_dir_all(record.parent().unwrap()).unwrap();
        std::fs::create_dir_all(global.join(".state")).unwrap();
        std::fs::write(&record, format!("{}\n", json!({"id": "gggggggg-1", "at": "2026-01-01T10:00:00Z", "text": "and the ledger?"}))).unwrap();
        std::fs::write(global.join("settings.json"), json!({JUDGE_KEY: ["local:x"]}).to_string()).unwrap();
        let mut placeholder = row(&["gggggggg-1"], "work", "task/25499");
        placeholder.gist = "<ID>".into();
        write(&global, &[placeholder]).unwrap();
        let settings = crate::settings::Settings::load(&global);
        let got = follow(&global, 2.0, true, &settings, &|_, _, _, _| Ok("ask and the ledger stands clean".into()));
        assert_eq!(got.rows.len(), 1, "the ask must stand once, never twice: {:?}", got.rows);
        assert_eq!(got.rows[0].gist, "and the ledger stands clean", "the placeholder gist stood on his page: {:?}", got.rows[0]);
        assert_eq!((got.rows[0].state.as_str(), got.rows[0].task.as_str()), ("work", "task/25499"), "{:?}", got.rows[0]);
        assert_eq!(got.registed, 1, "the pass repaired nothing: {:?}", got.lines);
        std::fs::remove_dir_all(global.parent().unwrap()).unwrap();

        // A row already filed with a token gist goes back to the reader, and the gist is replaced in place: the ask
        // is never filed a second time beside it (no ask twice).
        let global = std::env::temp_dir().join(format!("his-asks-token-{}", std::process::id())).join("_global");
        let record = record_path(&global, None, None);
        std::fs::create_dir_all(record.parent().unwrap()).unwrap();
        std::fs::create_dir_all(global.join(".state")).unwrap();
        std::fs::write(&record, format!("{}\n", json!({"id": "eeeeeeee-1", "at": "2026-01-01T10:00:00Z", "text": "and the ledger?"}))).unwrap();
        std::fs::write(global.join("settings.json"), json!({JUDGE_KEY: ["local:x"]}).to_string()).unwrap();
        let mut filed = row(&["eeeeeeee-1"], "nobody", "");
        filed.gist = "799fefd4cb83".into();
        write(&global, &[filed]).unwrap();
        let settings = crate::settings::Settings::load(&global);
        let got = follow(&global, 2.0, true, &settings, &|_, _, _, _| Ok("ask and the ledger stands clean".into()));
        assert_eq!(got.rows.len(), 1, "the ask must stand once, never twice: {:?}", got.rows);
        assert_eq!(got.rows[0].gist, "and the ledger stands clean", "the token gist was not replaced: {:?}", got.rows[0]);
        assert_eq!(load_cursor(&global).pending, Vec::<String>::new(), "the word must leave the queue once answered");
        std::fs::remove_dir_all(global.parent().unwrap()).unwrap();

        // fleet-demobc-claude-32's reading: on a repair pass a "same OTHER" answer must MOVE the word to that row and drop
        // the token row, filing no second row and taking the waits row's state back.
        let global = std::env::temp_dir().join(format!("his-asks-token-move-{}", std::process::id())).join("_global");
        let record = record_path(&global, None, None);
        std::fs::create_dir_all(record.parent().unwrap()).unwrap();
        std::fs::create_dir_all(global.join(".state")).unwrap();
        std::fs::write(&record, format!("{}\n", json!({"id": "eeeeeeee-1", "at": "2026-01-01T10:00:00Z", "text": "and the ledger?"}))).unwrap();
        std::fs::write(global.join("settings.json"), json!({JUDGE_KEY: ["local:x"]}).to_string()).unwrap();
        let mut token = row(&["eeeeeeee-1"], "nobody", "");
        token.gist = "799fefd4cb83".into();
        let mut other = row(&["ffffffff-1"], "waits", "");
        other.gist = "the ledger stands clean".into();
        let other_id = other.id.clone();
        write(&global, &[token, other]).unwrap();
        let settings = crate::settings::Settings::load(&global);
        let oid = other_id.clone();
        let got = follow(&global, 2.0, true, &settings, &move |_, _, _, _| Ok(format!("same {oid}")));
        assert_eq!(got.rows.len(), 1, "the moved word must not stand in a second row: {:?}", got.rows);
        // The moved word leaves the token row behind: one ask stands, carrying both records, still waits.
        let row = got.rows.iter().find(|r| r.records.iter().any(|x| x == "eeeeeeee-1")).expect("the ask stands");
        assert!(row.records.iter().any(|x| x == "ffffffff-1"), "the word did not move to the other ask: {row:?}");
        assert_eq!(row.gist, "the ledger stands clean", "the moved word changed the other ask's gist: {row:?}");
        assert_eq!(row.state, "waits", "a moved word is no new speech: {row:?}");
        std::fs::remove_dir_all(global.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_token_row_with_a_task_keeps_its_row_whatever_the_reader_says() {
        let global = std::env::temp_dir().join(format!("his-asks-token-task-{}", std::process::id())).join("_global");
        let record = record_path(&global, None, None);
        std::fs::create_dir_all(record.parent().unwrap()).unwrap();
        std::fs::create_dir_all(global.join(".state")).unwrap();
        std::fs::write(&record, format!("{}\n", json!({"id": "eeeeeeee-1", "at": "2026-01-01T10:00:00Z", "text": "and the ledger?"}))).unwrap();
        std::fs::write(global.join("settings.json"), json!({JUDGE_KEY: ["local:x"]}).to_string()).unwrap();
        let mut token = row(&["eeeeeeee-1"], "built", "task/7");
        token.gist = "799fefd4cb83".into();
        let mut other = row(&["ffffffff-1"], "waits", "");
        other.gist = "the ledger stands clean".into();
        let oid = other.id.clone();
        write(&global, &[token, other]).unwrap();
        let settings = crate::settings::Settings::load(&global);
        // The reader says "same" whenever another ask is offered to it, and the gist when none is.
        let got = follow(&global, 2.0, true, &settings, &move |_, _, _, prompt| {
            Ok(if prompt.contains(&oid) { format!("same {oid}") } else { "ask mend the ledger status".into() })
        });
        assert_eq!(got.rows.len(), 2, "a row with a task was dropped: {:?}", got.rows);
        let row = got.rows.iter().find(|r| r.records.iter().any(|x| x == "eeeeeeee-1")).expect("the ask stands");
        assert_eq!((row.gist.as_str(), row.state.as_str(), row.task.as_str()), ("mend the ledger status", "built", "task/7"), "{row:?}");
        std::fs::remove_dir_all(global.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_word_the_reader_gives_the_gist_of_an_open_ask_joins_it_never_files_a_second_row() {
        let global = std::env::temp_dir().join(format!("his-asks-twice-{}", std::process::id())).join("_global");
        let record = record_path(&global, None, None);
        std::fs::create_dir_all(record.parent().unwrap()).unwrap();
        std::fs::create_dir_all(global.join(".state")).unwrap();
        std::fs::write(&record, format!("{}\n", json!({"id": "eeeeeeee-1", "at": "2999-01-01T00:00:00Z", "text": "and the ledger too?"}))).unwrap();
        std::fs::write(global.join("settings.json"), json!({JUDGE_KEY: ["local:x"]}).to_string()).unwrap();
        let mut open = row(&["ffffffff-1"], "waits", "");
        open.gist = "the ledger stands clean".into();
        let oid = open.id.clone();
        write(&global, &[open]).unwrap();
        let settings = crate::settings::Settings::load(&global);
        // The reader says "ask" to the first call and gives the very gist of the open ask to the second, never `same <ID>`.
        let got = follow(&global, 2.0, true, &settings, &move |_, _, _, prompt| {
            Ok(if prompt.contains(&oid) { "ask the ledger stands clean".to_string() } else { "ask and the ledger?".into() })
        });
        assert_eq!(got.rows.len(), 1, "one ask of his stands twice: {:?}", got.rows);
        let row = got.rows.first().expect("the open ask stands");
        assert_eq!(row.gist, "the ledger stands clean", "the join changed the ask's gist: {row:?}");
        assert!(row.records.iter().any(|x| x == "eeeeeeee-1"), "the word did not join the ask: {row:?}");
        // He spoke on it again, so it no longer waits for him.
        assert_eq!(row.state, "work", "an ask he has spoken on again still waits: {row:?}");
        assert_eq!(got.joined, 1, "the join was not counted: {}", got.lines.join("\n"));
        std::fs::remove_dir_all(global.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_word_of_his_joins_the_ask_that_stands_and_never_the_twin_beside_it() {
        let global = std::env::temp_dir().join(format!("his-asks-twin-joins-{}", std::process::id())).join("_global");
        let record = record_path(&global, None, None);
        std::fs::create_dir_all(record.parent().unwrap()).unwrap();
        std::fs::create_dir_all(global.join(".state")).unwrap();
        std::fs::write(&record, format!("{}\n", json!({"id": "eeeeeeee-1", "at": "2999-01-01T00:00:00Z", "text": "and the ledger too?"}))).unwrap();
        std::fs::write(global.join("settings.json"), json!({JUDGE_KEY: ["local:x"]}).to_string()).unwrap();
        // The ask that stands, over, and the twin a later reader filed beside it with an id of its own.
        let mut first = row(&["aaaaaaaa-1"], "works", "");
        first.at = "2026-12-29T10:00:00Z".into();
        first.gist = "the ledger stands clean".into();
        first.ts = 1.0;
        let mut twin = row(&["bbbbbbbb-1"], "nobody", "");
        twin.at = "2026-12-30T00:00:00Z".into();
        twin.gist = format!("{}: the ledger stands clean", first.id);
        twin.same = first.id.clone();
        twin.ts = 2.0;
        let oid = first.id.clone();
        write(&global, &[first, twin]).unwrap();
        let settings = crate::settings::Settings::load(&global);
        let got = follow(&global, 2.0, true, &settings, &move |_, _, _, prompt| {
            Ok(if prompt.contains(&oid) { format!("ask {oid}: the ledger stands clean") } else { "ask and the ledger?".into() })
        });
        let row = got.rows.iter().find(|r| r.same.is_empty()).expect("the ask that stands").clone();
        assert_eq!(got.joined, 1, "the word did not join the ask that stands: {}", got.lines.join("\n"));
        assert!(row.records.iter().any(|x| x == "eeeeeeee-1"), "the word joined the twin and the ask it is stayed over: {row:?}\n{}", got.lines.join("\n"));
        assert_eq!(row.at, "2999-01-01T00:00:00Z", "the ask did not take the word's time: {row:?}");
        assert!(got.rows.iter().all(|r| r.same.is_empty() || r.same == row.id), "the twin names an id no row holds: {:?}", got.rows);
        std::fs::remove_dir_all(global.parent().unwrap()).unwrap();
    }

    #[test]
    fn the_fold_takes_the_newer_word_s_time_with_the_newer_state() {
        let mut first = row(&["aaaaaaaa-1"], "nobody", "");
        first.at = "2026-12-29T10:00:00Z".into();
        first.gist = "the ledger stands clean".into();
        first.ts = 1.0;
        let mut twin = row(&["bbbbbbbb-1"], "works", "task/1");
        twin.at = "2026-12-30T00:00:00Z".into();
        twin.gist = format!("{}: the ledger stands clean", first.id);
        twin.ts = 2.0;
        let mut rows = vec![first, twin];
        assert_eq!(fold_twins(&mut rows), 1, "the twin was not folded");
        let keep = rows.iter().find(|r| r.same.is_empty()).expect("the ask that stands");
        assert_eq!(keep.at, "2026-12-30T00:00:00Z", "the ask kept the older word's time beside the newer state: {keep:?}");
        assert_eq!(keep.state, "works", "the newer state did not go to the ask: {keep:?}");
    }

    // danger: lost-data: the reader is shown the open asks as "<ID>: <gist>" and answers `ask <ID>: <gist>`, so the id
    // stands where the words belong; the gist it names is not the gist on the page, the join misses, and one ask of
    // his stands under two rows.
    #[test]
    fn a_gist_with_the_id_the_reader_was_shown_baked_into_it_joins_that_ask_never_files_a_second_row() {
        let global = std::env::temp_dir().join(format!("his-asks-id-in-gist-{}", std::process::id())).join("_global");
        let record = record_path(&global, None, None);
        std::fs::create_dir_all(record.parent().unwrap()).unwrap();
        std::fs::create_dir_all(global.join(".state")).unwrap();
        std::fs::write(&record, format!("{}\n", json!({"id": "eeeeeeee-1", "at": "2999-01-01T00:00:00Z", "text": "and the ledger too?"}))).unwrap();
        std::fs::write(global.join("settings.json"), json!({JUDGE_KEY: ["local:x"]}).to_string()).unwrap();
        let mut open = row(&["ffffffff-1"], "waits", "");
        open.gist = "the ledger stands clean".into();
        let oid = open.id.clone();
        write(&global, &[open]).unwrap();
        let settings = crate::settings::Settings::load(&global);
        // The reader was shown "<oid>: the ledger stands clean" and gave it back with the id in front of the words.
        let got = follow(&global, 2.0, true, &settings, &move |_, _, _, prompt| {
            Ok(if prompt.contains(&oid) { format!("ask {oid}: the ledger stands clean") } else { "ask and the ledger?".into() })
        });
        assert_eq!(got.rows.len(), 1, "one ask of his stands twice: {:?}", got.rows);
        let row = got.rows.first().expect("the open ask stands");
        assert!(row.records.iter().any(|x| x == "eeeeeeee-1"), "the word did not join the ask: {row:?}");
        assert_eq!(got.joined, 1, "the join was not counted: {}", got.lines.join("\n"));
        std::fs::remove_dir_all(global.parent().unwrap()).unwrap();
    }

    // danger: reached-people: one ask of his stood under six rows on his page, because the reader answered `ask <ID>:
    // <gist>` for a word that repeated an ask already standing, and every one of those words filed a row of its own.
    // THE TEST THE LOOK NAMED: two rows, the second's gist beginning with the first's id — ONE IS DRAWN, BOTH STAND IN
    // THE FILE. The join below stops the next one from being filed; the fold folds the twins already filed, and nothing
    // is deleted. RED before the cure: the second row stood beside the first with no word that said it was the same.
    #[test]
    fn two_rows_the_second_of_which_begins_with_the_first_s_id_draw_one_both_stand_in_the_file() {
        let global = std::env::temp_dir().join(format!("his-asks-twins-fold-{}", std::process::id())).join("_global");
        let record = record_path(&global, None, None);
        std::fs::create_dir_all(record.parent().unwrap()).unwrap();
        std::fs::create_dir_all(global.join(".state")).unwrap();
        std::fs::write(&record, format!("{}\n", json!({"id": "eeeeeeee-1", "at": "2026-12-30T00:00:00Z", "text": "and the ledger too?"}))).unwrap();
        std::fs::write(global.join("settings.json"), json!({JUDGE_KEY: ["local:x"]}).to_string()).unwrap();
        // The ask as it stands, and the twin a reader filed beside it with the id it was shown in front of its words.
        let mut first = row(&["aaaaaaaa-1"], "works", "task/1");
        first.at = "2026-12-29T10:00:00Z".into();
        first.gist = "the ledger stands clean".into();
        first.evidence = "task/1, ended abcd1234".into();
        first.ts = 1.0;
        let mut twin = row(&["bbbbbbbb-1"], "work", "task/2");
        twin.at = "2026-12-30T00:00:00Z".into();
        // The gist carries the id the reader was shown, in front of the words of the ask it repeats.
        twin.gist = format!("{}: the ledger stands clean", first.id);
        twin.ts = 2.0;
        let oid = first.id.clone();
        write(&global, &[first.clone(), twin.clone()]).unwrap();
        let settings = crate::settings::Settings::load(&global);
        let got = run_at(&global, &global, 3.0, true, &settings, &move |_, _, _, prompt| {
            Ok(if prompt.contains(&oid) { format!("ask {oid}: the ledger stands clean") } else { "ask and the ledger?".into() })
        }, None);
        // ONE IS DRAWN: the ask stands in one row, with the twin's newer state and the record of both words.
        let says = |r: &Row| r.to_value()["same"].as_str().unwrap_or("").to_string();
        assert_eq!(got.folded, 1, "the twin was not folded: {}", got.lines.join("\n"));
        assert_eq!(got.rows.iter().filter(|r| says(r).is_empty()).count(), 1, "two asks stand where one is drawn: {:?}", got.rows);
        let row = got.rows.iter().find(|r| says(r).is_empty()).expect("the ask stands").clone();
        assert_eq!(row.state, "work", "the newer state did not go to the first: {row:?}");
        assert!(row.records.iter().any(|x| x == "aaaaaaaa-1") && row.records.iter().any(|x| x == "bbbbbbbb-1"), "the records did not go to the first: {row:?}");
        // BOTH STAND IN THE FILE: nothing was thrown away, and the twin says the id of the ask it is.
        let held = read(&global);
        assert_eq!(held.len(), 2, "a row of the record was thrown away: {:?}", held.iter().map(|r| &r.id).collect::<Vec<_>>());
        let twin_row = held.iter().find(|r| r.id == twin.id).expect("the twin stands in the file");
        assert_eq!(says(twin_row), row.id, "the twin does not say the id it is: {twin_row:?}");
        assert_eq!(twin_row.records, ["bbbbbbbb-1"], "the twin lost the record of the word that filed it: {twin_row:?}");
        std::fs::remove_dir_all(global.parent().unwrap()).unwrap();
    }

    // danger: reached-people: ONE ASK OF HIS STANDS UNDER THREE ROWS ON THE PAGE. The id in front of a gist is the id
    // the reader was SHOWN, and an ask's id is not the one it keeps: it is the digest of the records that make it
    // ([`ask_id`], and [`join_word`]), so a word that joined the ask after the prompt was written left it under an id
    // the file no longer holds. The id in front of the words is a name OF THE ASK, whether or not the file still holds
    // it under that name. RED before the cure: the three rows stood with no word that said which of them was the ask.
    #[test]
    fn rows_that_name_the_same_ask_by_an_id_the_file_no_longer_holds_are_one_ask_not_three() {
        let mut rows = vec![];
        for (rid, state, task) in [("aaaaaaaa-1", "built", "task/27075"), ("bbbbbbbb-1", "work", "task/26976"), ("cccccccc-1", "work", "task/28025")] {
            let mut r = row(&[rid], state, task);
            r.gist = "8904bab28c4 — explore the multiplayer architecture".into();
            r.at = format!("2026-12-30T0{}:00:00Z", rows.len() + 3).into();
            r.ts = 1.0 + rows.len() as f64;
            rows.push(r);
        }
        assert_eq!(fold_twins(&mut rows), 2, "the asks that name the same one stand beside it: {rows:?}");
        let says = rows.iter().filter(|r| r.same.is_empty()).count();
        assert_eq!(says, 1, "three rows stand where one ask is drawn: {:?}", rows.iter().map(|r| (&r.id, &r.same)).collect::<Vec<_>>());
        assert_eq!(rows.len(), 3, "a row of the record was thrown away: {rows:?}");
        let kept = rows.iter().find(|r| r.same.is_empty()).expect("the ask stands").clone();
        // EVERY TWIN says the id of the ask it is, not only the first: a third fold moves the ask's id again, and a
        // mark that names an id the file no longer holds leaves the page joining a twin to nothing.
        let twins: Vec<&Row> = rows.iter().filter(|r| !r.same.is_empty()).collect();
        assert_eq!(twins.len(), 2, "the asks that are one did not both say so: {rows:?}");
        for twin in &twins {
            assert_eq!(twin.same, kept.id, "a twin does not say the id of the ask it is: {twin:?}");
        }
        assert!(kept.records.len() > 1, "the records of the asks that are one did not go to the one: {kept:?}");
    }

    // danger: reached-people: the prompt's own placeholder stood in a gist on his page. The question says "answer: ask
    // <at most 15 plain words saying the ask>" and a reader that answered the ANGLE BRACKETS around the words instead
    // of the words filed a gist of `<...>`; the whole sentence in brackets is the placeholder too, not only `<ID>`.
    // RED before the cure: "<30-40 lanes should be active right now" stood on the page as an ask of his.
    #[test]
    fn a_gist_that_is_the_whole_prompt_placeholder_in_angle_brackets_is_no_ask() {
        assert!(placeholder_gist("<at most 15 plain words saying the ask>"), "the prompt's own shape stands: <at most 15 plain words saying the ask>");
        assert!(placeholder_gist("<30-40 lanes should be active right now; report as bug>"), "a whole sentence in brackets stands as an ask");
        assert!(placeholder_gist("same <868b3b004b27> — remove the guard for real"), "the answer's own bracket stands as an ask");
        // What stands: a comparison, a type, and a bracket that is not the prompt's.
        assert!(!placeholder_gist("p95 under 100ms and settings < 800 stay"), "a comparison was taken for the placeholder");
        assert!(!placeholder_gist("a Vec<T> of lanes, not a lane at all"), "a type name was taken for the placeholder");
    }

    // danger: lost-data: a seeded row of the journal with no gist at all is no ask to be the same as. Every such row
    // carried the same empty fold key, so the fold took each one for the ask before it and took a distinct ask of his
    // off his page.
    #[test]
    fn two_rows_with_no_gist_at_all_are_two_asks_never_one_folded_away() {
        let mut rows = vec![];
        for (rid, gist) in [("aaaaaaaa-1", ""), ("bbbbbbbb-1", ""), ("cccccccc-1", "the ledger stands clean"), ("dddddddd-1", "")] {
            let mut r = row(&[rid], "nobody", "");
            r.gist = gist.into();
            r.at = format!("2026-12-29T1{}:00:00Z", rows.len()).into();
            rows.push(r);
        }
        assert_eq!(fold_twins(&mut rows), 0, "rows with no gist were folded into one another: {rows:?}");
        assert_eq!(rows.len(), 4, "a row of the record was thrown away: {rows:?}");
        assert!(rows.iter().all(|r| r.same.is_empty()), "a row says it is the same as another with no words of its own: {rows:?}");
    }

    // danger: lost-data: a new word of his on an ask that was over joined it and was folded away with it, seen by nobody.
    #[test]
    fn a_new_word_on_an_ask_that_is_over_opens_it_again_in_its_one_row() {
        for (state, same) in [("works", false), ("dropped", false), ("works", true), ("dropped", true)] {
            let global = std::env::temp_dir().join(format!("his-asks-again-{state}-{same}-{}", std::process::id())).join("_global");
            let record = record_path(&global, None, None);
            std::fs::create_dir_all(record.parent().unwrap()).unwrap();
            std::fs::create_dir_all(global.join(".state")).unwrap();
            std::fs::write(&record, format!("{}\n", json!({"id": "eeeeeeee-1", "at": "2999-01-01T00:00:00Z", "text": "it broke again"}))).unwrap();
            std::fs::write(global.join("settings.json"), json!({JUDGE_KEY: ["local:x"]}).to_string()).unwrap();
            let gone = row(&["ffffffff-1"], state, "task/1");
            let oid = gone.id.clone();
            write(&global, &[gone]).unwrap();
            let settings = crate::settings::Settings::load(&global);
            let says = if same { format!("same {oid}") } else { "ask mend the gate".to_string() };
            let mut rows = follow(&global, 2.0, true, &settings, &move |_, _, _, _| Ok(says.clone())).rows;
            let one: Vec<_> = rows.iter().map(|r| (r.state.as_str(), r.records.len(), r.task.as_str())).collect();
            assert_eq!(one, [("nobody", 2, "")], "{state}, same={same}: his new word is folded away or stands twice");
            // The task that ended before he said it does not close it again; one that ends after it does.
            let end = fleetd_infra::time::parse_ts_epoch("2999-01-01T00:00:00Z").unwrap();
            for (at, want) in [(end - 60.0, "nobody"), (end + 60.0, "works")] {
                let task = json!({"id": "task/1", "state": "done", "next": "record ffffffff", "closed": {"why": "SEEN: I ran it", "at": at}});
                stand(&mut rows, &[task], &["ffffffff".to_string()].into(), 3.0);
                assert_eq!(rows[0].state, want, "a task that ended at {at}");
            }
            std::fs::remove_dir_all(global.parent().unwrap()).unwrap();
        }
    }

    #[test]
    fn a_token_gist_is_asked_about_when_no_word_of_his_is_new() {
        let global = std::env::temp_dir().join(format!("his-asks-token-idle-{}", std::process::id())).join("_global");
        let record = record_path(&global, None, None);
        std::fs::create_dir_all(record.parent().unwrap()).unwrap();
        std::fs::create_dir_all(global.join(".state")).unwrap();
        std::fs::write(&record, format!("{}\n", json!({"id": "eeeeeeee-1", "at": "2026-01-01T10:00:00Z", "text": "and the ledger?"}))).unwrap();
        std::fs::write(global.join("settings.json"), json!({JUDGE_KEY: ["local:x"]}).to_string()).unwrap();
        let mut filed = row(&["eeeeeeee-1"], "built", "task/7");
        filed.gist = "799fefd4cb83".into();
        write(&global, &[filed]).unwrap();
        // The shape the live cursor holds: the clock has read every word and nothing waits for a reader.
        use std::os::unix::fs::MetadataExt;
        let meta = std::fs::metadata(&record).unwrap();
        save_cursor(&global, &Cursor { record: record.to_string_lossy().into_owned(), dev: meta.dev(), ino: meta.ino(),
            offset: meta.len(), from: "2026-01-01T00:00:00Z".into(), pending: vec![] });
        let settings = crate::settings::Settings::load(&global);
        let got = follow(&global, 2.0, true, &settings, &|_, _, _, _| Ok("ask mend the ledger status".into()));
        assert_eq!(got.rows.len(), 1, "the ask must stand once, never twice: {:?}", got.rows);
        assert_eq!(got.rows[0].gist, "mend the ledger status", "the token gist stood on his page: {:?}", got.rows[0]);
        // A row somebody gave a task keeps it: the repair replaces the gist and nothing else.
        assert_eq!((got.rows[0].state.as_str(), got.rows[0].task.as_str()), ("built", "task/7"), "{:?}", got.rows[0]);
        assert_eq!(got.registed, 1, "the pass repaired nothing: {:?}", got.lines);
        std::fs::remove_dir_all(global.parent().unwrap()).unwrap();
    }
    #[test]
    fn every_judged_word_says_what_it_became() {
        let global = std::env::temp_dir().join(format!("his-asks-verdicts-{}", std::process::id())).join("_global");
        let record = record_path(&global, None, None);
        std::fs::create_dir_all(record.parent().unwrap()).unwrap();
        std::fs::create_dir_all(global.join(".state")).unwrap();
        let word = |id: &str| format!("{}\n", json!({"id": id, "at": "2999-01-01T00:00:00Z", "text": format!("the {id} word")}));
        std::fs::write(record_path(&global, None, None), [word("aaaaaaa1-0000"), word("aaaaaaa2-0000"), word("aaaaaaa3-0000")].concat()).unwrap();
        std::fs::write(global.join("settings.json"), json!({JUDGE_KEY: ["local:x"]}).to_string()).unwrap();
        let settings = crate::settings::Settings::load(&global);
        // The reader: one word becomes an ask, one a remark, one gets no known shape and waits.
        let got = follow(&global, 2.0, true, &settings, &|_, _, _, prompt| {
            if prompt.ends_with("the aaaaaaa1-0000 word") { Ok("ask the first one".into()) }
            else if prompt.ends_with("the aaaaaaa2-0000 word") { Ok("remark".into()) }
            else { Ok("UNSHAPED".into()) }
        });
        assert_eq!(got.added, 1, "the ask must stand: {:?}", got.lines);
        // Both arms of one pass: the word that stood and the word that did not, each named by the ledger.
        let verdicts: Vec<Value> = std::fs::read_to_string(global.join(".state").join(VERDICTS_NAME))
            .unwrap_or_default().lines().filter(|l| !l.trim().is_empty()).filter_map(|l| serde_json::from_str(l).ok()).collect();
        let by_id: std::collections::BTreeMap<&str, &str> = verdicts.iter()
            .filter_map(|v| v["id"].as_str().zip(v["kind"].as_str())).collect();
        assert_eq!(by_id.get("aaaaaaa1-0000"), Some(&"ask"), "the ask that stood is not named: {verdicts:?}");
        assert_eq!(by_id.get("aaaaaaa2-0000"), Some(&"remark"), "the word that fell is not named: {verdicts:?}");
        assert_eq!(by_id.get("aaaaaaa3-0000"), None, "a word with no answer must wait, not be said: {verdicts:?}");
        // The ledger carries no gist and no word of his: only the id, the stamp, the kind and the route.
        let text = std::fs::read_to_string(global.join(".state").join(VERDICTS_NAME)).unwrap();
        assert!(!text.contains("the aaaaaaa"), "the ledger carries his words: {text}");
        assert!(!text.contains("the first one"), "the ledger carries the gist: {text}");
        std::fs::remove_dir_all(global.parent().unwrap()).unwrap();

        let global = std::env::temp_dir().join(format!("his-asks-two-{}", std::process::id())).join("_global");
        let record = record_path(&global, None, None);
        std::fs::create_dir_all(global.join(".state")).unwrap();
        std::fs::write(record, format!("{}\n", json!({"id": "ccccccc1-0000", "at": "2999-01-01T00:00:00Z", "text": "the ccccccc1 word"}))).unwrap();
        std::fs::write(global.join("settings.json"), json!({JUDGE_KEY: ["local:x"]}).to_string()).unwrap();
        let open = row(&["ddddddd-0000"], "work", "");
        let oid = open.id.clone();
        write(&global, &[open]).unwrap();
        let settings = crate::settings::Settings::load(&global);
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let taps = seen.clone();
        let named = oid.clone();
        // A remark on the words alone never reaches the list: the fault was a prompt that carried both at once.
        let got = follow(&global, 2.0, true, &settings, &move |_, _, _, prompt| -> Result<String, String> {
            taps.lock().unwrap().push(prompt.to_string());
            Ok(if prompt.contains(&named) { "ask mend it".into() } else { "remark".into() })
        });
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1, "the words were asked again after a remark: {seen:?}");
        assert!(!seen[0].contains(&oid), "the first call carries the open asks: {}", seen[0]);
        assert!(seen[0].ends_with("the ccccccc1 word"), "the first call carries no word: {}", seen[0]);
        assert_eq!(got.added, 0, "a remark filed an ask: {:?}", got.lines);
        std::fs::remove_dir_all(global.parent().unwrap()).unwrap();
    }

    // danger: lost-data: a task that closed with SEEN inside the same hourly pass leaves the row as "work" during
    // follow, so join_word skips reopening and post-follow restate folds the owner's newer ask into "works".
    #[test]
    fn run_at_reopens_when_new_word_arrives_after_task_closed_within_hourly_pass() {
        use std::os::unix::fs::PermissionsExt as _;
        let global = std::env::temp_dir().join(format!("his-asks-reopen-hourly-{}", std::process::id())).join("_global");
        let _ = std::fs::remove_dir_all(global.parent().unwrap());
        let record = record_path(&global, None, None);
        std::fs::create_dir_all(record.parent().unwrap()).unwrap();
        std::fs::create_dir_all(global.join(".state")).unwrap();
        let t_1000 = fleetd_infra::time::parse_ts_epoch("2999-01-01T10:00:00Z").unwrap();
        let t_1015 = fleetd_infra::time::parse_ts_epoch("2999-01-01T10:15:00Z").unwrap();
        let t_1030 = fleetd_infra::time::parse_ts_epoch("2999-01-01T10:30:00Z").unwrap();
        std::fs::write(
            global.join("settings.json"),
            json!({
                JUDGE_KEY: ["local:x"],
                "tasks.fab_home": global.parent().unwrap().display().to_string(),
            })
            .to_string(),
        )
        .unwrap();
        let ledger = global.join("follow.jsonl");
        let task = json!({
            "id": "task/1", "kind": "task", "state": "done", "title": "record ffffffff",
            "created": t_1000, "at": t_1015, "ev": "done", "by": "a",
            "closed": {"why": "abcd1234abcd SEEN: I ran it", "by": "a", "at": t_1015},
            "comments": []
        });
        std::fs::write(&ledger, format!("{task}\n")).unwrap();
        std::fs::set_permissions(&ledger, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::write(
            &record,
            format!("{}\n", json!({"id": "eeeeeeee-1", "at": "2999-01-01T10:20:00Z", "text": "it broke again"})),
        )
        .unwrap();
        let mut active = row(&["ffffffff-1"], "work", "task/1");
        active.at = "2999-01-01T10:00:00Z".into();
        let oid = active.id.clone();
        write(&global, &[active]).unwrap();
        let settings = crate::settings::Settings::load(&global);
        let got = run_at(
            &global,
            &global,
            t_1030,
            true,
            &settings,
            &move |_, _, _, prompt| Ok(if prompt.contains(&oid) { format!("same {oid}") } else { "ask mend the gate".into() }),
            None,
        );
        assert_eq!(got.rows.len(), 1, "one ask must stand in one row: {:?}", got.rows);
        assert_eq!(
            (got.rows[0].state.as_str(), got.rows[0].task.as_str(), got.rows[0].at.as_str()),
            ("nobody", "", "2999-01-01T10:20:00Z"),
            "word at 10:20 after task/1 closed at 10:15 must reopen the ask: {:?}",
            got.rows[0]
        );
        assert_eq!(got.rows[0].records, ["ffffffff-1", "eeeeeeee-1"]);
        std::fs::remove_dir_all(global.parent().unwrap()).unwrap();
    }

    // danger: lost-data: an answered row omits "answered" from over(), so a newer console/DM word with session=null
    // stays folded away in "answered" because answer() skips words without a session.
    #[test]
    fn answered_row_reopens_when_new_console_or_dm_word_has_null_session() {
        let global = std::env::temp_dir().join(format!("his-asks-reopen-answered-{}", std::process::id())).join("_global");
        let _ = std::fs::remove_dir_all(global.parent().unwrap());
        let record = record_path(&global, None, None);
        std::fs::create_dir_all(record.parent().unwrap()).unwrap();
        std::fs::create_dir_all(global.join(".state")).unwrap();
        std::fs::write(
            &record,
            [
                format!("{}\n", json!({"id": "ffffffff-1", "at": "2026-12-23T10:00:00Z", "session": "s1", "text": "mend the gate"})),
                format!("{}\n", json!({"id": "eeeeeeee-1", "at": "2999-01-01T10:20:00Z", "session": null, "text": "still waiting on this"})),
            ]
            .concat(),
        )
        .unwrap();
        std::fs::write(global.join("settings.json"), json!({JUDGE_KEY: ["local:x"]}).to_string()).unwrap();
        let answered = row(&["ffffffff-1"], "answered", "");
        let oid = answered.id.clone();
        write(&global, &[answered]).unwrap();
        let settings = crate::settings::Settings::load(&global);
        let said = |_: &Path, session: &str| -> BTreeMap<String, bool> {
            if session == "s1" { [("ffffffff-1".to_string(), true)].into() } else { BTreeMap::new() }
        };
        let got = run_at(
            &global,
            &global,
            2.0,
            true,
            &settings,
            &move |_, _, _, prompt| Ok(if prompt.contains(&oid) { format!("same {oid}") } else { "ask mend the gate".into() }),
            Some(&said),
        );
        assert_eq!(got.rows.len(), 1, "one ask must stand in one row: {:?}", got.rows);
        assert_eq!(
            (got.rows[0].state.as_str(), got.rows[0].at.as_str()),
            ("nobody", "2999-01-01T10:20:00Z"),
            "new console/DM word with null session must reopen answered row: {:?}",
            got.rows[0]
        );
        assert_eq!(got.rows[0].records, ["ffffffff-1", "eeeeeeee-1"]);
        std::fs::remove_dir_all(global.parent().unwrap()).unwrap();
    }

    // danger: reached-people: when both an older pre-reopen closed task and a newer post-reopen closed task name the same
    // record, by_record keeps whichever closed task came first instead of the newest closed task.
    #[test]
    fn by_record_prefers_newest_closed_task_over_older_pre_reopen_closed_task() {
        let end = fleetd_infra::time::parse_ts_epoch("2999-01-01T00:00:00Z").unwrap();
        let old_task = json!({"id": "task/1", "state": "done", "next": "record ffffffff", "closed": {"why": "SEEN: first fix", "at": end - 60.0}});
        let new_task = json!({"id": "task/2", "state": "done", "next": "record ffffffff", "closed": {"why": "SEEN: second fix", "at": end + 60.0}});
        let wanted: BTreeSet<String> = ["ffffffff", "eeeeeeee"].map(String::from).into();
        for (order, tasks) in [("old-first", vec![old_task.clone(), new_task.clone()]), ("new-first", vec![new_task, old_task])] {
            let mut rows = vec![row(&["ffffffff-1", "eeeeeeee-1"], "nobody", "")];
            rows[0].at = "2999-01-01T00:00:00Z".into();
            stand(&mut rows, &tasks, &wanted, end + 120.0);
            assert_eq!(
                (rows[0].task.as_str(), rows[0].state.as_str()),
                ("task/2", "works"),
                "{order}: newest closed task must win regardless of task order: {:?}",
                rows[0]
            );
        }
    }

    // danger: lost-data: native closed tasks without closed.at/last_updated store their timestamp in top-level "at",
    // and tasks with closed.at=null skip closed_at; returning None from ended_at lets pre-reopen tasks re-close asks.
    #[test]
    fn ended_at_uses_native_at_fallback_and_handles_null_closed_at() {
        let end = fleetd_infra::time::parse_ts_epoch("2999-01-01T00:00:00Z").unwrap();
        let wanted: BTreeSet<String> = ["ffffffff", "eeeeeeee"].map(String::from).into();
        let cases = [
            (
                "native-at-fallback",
                json!({"id": "task/1", "state": "done", "at": end - 60.0, "next": "record ffffffff", "closed": {"why": "SEEN: I ran it"}}),
            ),
            (
                "null-closed-at-with-closed_at",
                json!({"id": "task/2", "state": "done", "next": "record ffffffff", "closed": {"why": "SEEN: I ran it", "at": null}, "closed_at": end - 60.0}),
            ),
        ];
        for (label, task) in cases {
            assert_eq!(ended_at(task.as_object().unwrap()), Some(end - 60.0), "{label}: ended_at missed timestamp");
            let mut rows = vec![row(&["ffffffff-1", "eeeeeeee-1"], "nobody", "")];
            rows[0].at = "2999-01-01T00:00:00Z".into();
            stand(&mut rows, &[task], &wanted, end + 60.0);
            assert_eq!(
                (rows[0].state.as_str(), rows[0].task.as_str()),
                ("nobody", ""),
                "{label}: pre-reopen closed task must not re-close reopened ask: {:?}",
                rows[0]
            );
        }
    }

    // danger: lost-data: a delayed/retried older word appended to the tail of a reopened row's records must not bypass
    // !before(t) via row.records.last() == Some(r) and re-close the reopened ask with an older task.
    #[test]
    fn delayed_retried_older_word_at_records_tail_does_not_reclose_reopened_ask() {
        let t_1030 = fleetd_infra::time::parse_ts_epoch("2999-01-01T10:30:00Z").unwrap();
        let t_1130 = fleetd_infra::time::parse_ts_epoch("2999-01-01T11:30:00Z").unwrap();
        let mut reopened = row(&["aaaa1111-1", "cccc3333-1"], "nobody", "");
        reopened.at = "2999-01-01T11:00:00Z".into();
        let delayed = Word {
            id: "bbbb2222-1".into(),
            at: "2999-01-01T10:00:00Z".into(),
            seat: String::new(),
            text: "earlier ask retried late".into(),
            place: None, private: false,
        };
        join_word(&mut reopened, &delayed, None, true, t_1130);
        assert_eq!(reopened.records, ["aaaa1111-1", "cccc3333-1", "bbbb2222-1"]);
        assert_eq!(reopened.at, "2999-01-01T11:00:00Z");
        let old_task = json!({"id": "task/1", "state": "done", "next": "record bbbb2222", "closed": {"why": "SEEN: done earlier", "at": t_1030}});
        let wanted: BTreeSet<String> = ["aaaa1111", "cccc3333", "bbbb2222"].map(String::from).into();
        let mut rows = vec![reopened];
        stand(&mut rows, &[old_task], &wanted, t_1130);
        assert_eq!(
            (rows[0].state.as_str(), rows[0].task.as_str()),
            ("nobody", ""),
            "older task for delayed tail word must not re-close ask reopened at 11:00: {:?}",
            rows[0]
        );
    }

    // danger: lost-data: a waits row whose task closed with SEEN within the hourly GC window must reopen when a new
    // owner word arrives after close; running follow_at before restate hits the waits branch and folds it into works.
    #[test]
    fn run_at_reopens_waits_row_after_task_closed_within_hourly_pass() {
        use std::os::unix::fs::PermissionsExt as _;
        let global = std::env::temp_dir().join(format!("his-asks-reopen-waits-{}", std::process::id())).join("_global");
        let _ = std::fs::remove_dir_all(global.parent().unwrap());
        let record = record_path(&global, None, None);
        std::fs::create_dir_all(record.parent().unwrap()).unwrap();
        std::fs::create_dir_all(global.join(".state")).unwrap();
        let t_1000 = fleetd_infra::time::parse_ts_epoch("2999-01-01T10:00:00Z").unwrap();
        let t_1015 = fleetd_infra::time::parse_ts_epoch("2999-01-01T10:15:00Z").unwrap();
        let t_1030 = fleetd_infra::time::parse_ts_epoch("2999-01-01T10:30:00Z").unwrap();
        std::fs::write(
            global.join("settings.json"),
            json!({
                JUDGE_KEY: ["local:x"],
                "tasks.fab_home": global.parent().unwrap().display().to_string(),
            })
            .to_string(),
        )
        .unwrap();
        let ledger = global.join("follow.jsonl");
        let task = json!({
            "id": "task/1", "kind": "task", "state": "done", "title": "record ffffffff",
            "created": t_1000, "at": t_1015, "ev": "done", "by": "a",
            "closed": {"why": "abcd1234abcd SEEN: I ran it", "by": "a", "at": t_1015},
            "comments": []
        });
        std::fs::write(&ledger, format!("{task}\n")).unwrap();
        std::fs::set_permissions(&ledger, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::write(
            &record,
            format!("{}\n", json!({"id": "eeeeeeee-1", "at": "2999-01-01T10:20:00Z", "text": "it broke again"})),
        )
        .unwrap();
        let mut waiting = row(&["ffffffff-1"], "waits", "task/1");
        waiting.at = "2999-01-01T10:00:00Z".into();
        let oid = waiting.id.clone();
        write(&global, &[waiting]).unwrap();
        let settings = crate::settings::Settings::load(&global);
        let got = run_at(
            &global,
            &global,
            t_1030,
            true,
            &settings,
            &move |_, _, _, prompt| Ok(if prompt.contains(&oid) { format!("same {oid}") } else { "ask mend the gate".into() }),
            None,
        );
        assert_eq!(got.rows.len(), 1, "one ask must stand in one row: {:?}", got.rows);
        assert_eq!(
            (got.rows[0].state.as_str(), got.rows[0].task.as_str(), got.rows[0].at.as_str()),
            ("nobody", "", "2999-01-01T10:20:00Z"),
            "waits row whose task closed at 10:15 must reopen on word at 10:20: {:?}",
            got.rows[0]
        );
        std::fs::remove_dir_all(global.parent().unwrap()).unwrap();
    }

    // danger: lost-data: a follow-up word on an active open task must not clear the task, and fractional-second
    // timestamps after a closed task must still compare later by epoch (not lexicographic string order).
    #[test]
    fn run_at_preserves_open_task_and_handles_fractional_second_reopen() {
        use std::os::unix::fs::PermissionsExt as _;
        let global = std::env::temp_dir().join(format!("his-asks-open-and-frac-{}", std::process::id())).join("_global");
        let _ = std::fs::remove_dir_all(global.parent().unwrap());
        let record = record_path(&global, None, None);
        std::fs::create_dir_all(record.parent().unwrap()).unwrap();
        std::fs::create_dir_all(global.join(".state")).unwrap();
        let t_1000 = fleetd_infra::time::parse_ts_epoch("2999-01-01T10:00:00Z").unwrap();
        std::fs::write(
            global.join("settings.json"),
            json!({
                JUDGE_KEY: ["local:x"],
                "tasks.fab_home": global.parent().unwrap().display().to_string(),
            })
            .to_string(),
        )
        .unwrap();
        let ledger = global.join("follow.jsonl");
        let open_task = json!({
            "id": "task/10", "kind": "task", "state": "open", "title": "hand-linked open task without record id",
            "created": t_1000, "at": t_1000, "ev": "open", "by": "a", "comments": []
        });
        let closed_task = json!({
            "id": "task/11", "kind": "task", "state": "done", "title": "record bbbb2222",
            "created": t_1000, "at": t_1000 + 0.2, "ev": "done", "by": "a",
            "closed": {"why": "abcd1234abcd SEEN: I ran it", "by": "a", "at": t_1000 + 0.2},
            "comments": []
        });
        std::fs::write(&ledger, format!("{open_task}\n{closed_task}\n")).unwrap();
        std::fs::set_permissions(&ledger, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::write(
            &record,
            [
                format!("{}\n", json!({"id": "cccc3333-1", "at": "2999-01-01T10:20:00Z", "text": "one more detail for open task"})),
                format!("{}\n", json!({"id": "dddd4444-1", "at": "2999-01-01T10:00:00.500Z", "text": "still broken 500ms later"})),
            ]
            .concat(),
        )
        .unwrap();
        let mut active = row(&["aaaa1111-1"], "work", "task/10");
        active.at = "2999-01-01T10:00:00Z".into();
        active.gist = "open work ask".into();
        active.evidence = "task/10, open".into();
        let mut frac = row(&["bbbb2222-1"], "work", "task/11");
        frac.at = "2999-01-01T10:00:00Z".into();
        frac.gist = "fractional close ask".into();
        let (oid_open, oid_frac) = (active.id.clone(), frac.id.clone());
        write(&global, &[active, frac]).unwrap();
        let settings = crate::settings::Settings::load(&global);
        let got = run_at(
            &global,
            &global,
            t_1000 + 1800.0,
            true,
            &settings,
            &move |_, _, _, prompt| {
                if prompt.contains("one more detail") {
                    Ok(if prompt.contains(&oid_open) { format!("same {oid_open}") } else { "ask open work ask".into() })
                } else {
                    Ok(if prompt.contains(&oid_frac) { format!("same {oid_frac}") } else { "ask fractional close ask".into() })
                }
            },
            None,
        );
        let open_row = got.rows.iter().find(|r| r.gist == "open work ask").expect("open row stands");
        assert_eq!(
            (open_row.state.as_str(), open_row.task.as_str()),
            ("work", "task/10"),
            "follow-up word on still-open task must not wipe task/10: {open_row:?}"
        );
        let frac_row = got.rows.iter().find(|r| r.gist == "fractional close ask").expect("frac row stands");
        assert_eq!(
            (frac_row.state.as_str(), frac_row.task.as_str(), frac_row.at.as_str()),
            ("nobody", "", "2999-01-01T10:00:00.500Z"),
            "word 500ms after row.at and 300ms after task close must reopen: {frac_row:?}"
        );
        std::fs::remove_dir_all(global.parent().unwrap()).unwrap();
    }

    // danger: lost-data: over() omits "answered", so a console/DM word (session: null) at the same or fractional-second
    // timestamp stays folded away in "answered".
    #[test]
    fn over_includes_answered_and_reopens_on_same_or_fractional_timestamp() {
        let mut answered = row(&["ffffffff-1"], "answered", "");
        answered.at = "2999-01-01T10:00:00Z".into();
        assert!(over(&answered), "answered row must be treated as over");
        let global = std::env::temp_dir().join(format!("his-asks-answered-frac-{}", std::process::id())).join("_global");
        let _ = std::fs::remove_dir_all(global.parent().unwrap());
        let record = record_path(&global, None, None);
        std::fs::create_dir_all(record.parent().unwrap()).unwrap();
        std::fs::create_dir_all(global.join(".state")).unwrap();
        std::fs::write(
            &record,
            [
                format!("{}\n", json!({"id": "ffffffff-1", "at": "2999-01-01T10:00:00Z", "session": "s1", "text": "mend the gate"})),
                format!("{}\n", json!({"id": "eeeeeeee-1", "at": "2999-01-01T10:00:00.500Z", "session": null, "text": "still waiting"})),
            ]
            .concat(),
        )
        .unwrap();
        std::fs::write(global.join("settings.json"), json!({JUDGE_KEY: ["local:x"]}).to_string()).unwrap();
        let oid = answered.id.clone();
        write(&global, &[answered]).unwrap();
        let settings = crate::settings::Settings::load(&global);
        let said = |_: &Path, session: &str| -> BTreeMap<String, bool> {
            if session == "s1" { [("ffffffff-1".to_string(), true)].into() } else { BTreeMap::new() }
        };
        let got = run_at(
            &global,
            &global,
            2.0,
            true,
            &settings,
            &move |_, _, _, prompt| Ok(if prompt.contains(&oid) { format!("same {oid}") } else { "ask mend the gate".into() }),
            Some(&said),
        );
        assert_eq!(
            (got.rows[0].state.as_str(), got.rows[0].at.as_str()),
            ("nobody", "2999-01-01T10:00:00.500Z"),
            "answered row must reopen on fractional-second console/DM word: {:?}",
            got.rows[0]
        );
        std::fs::remove_dir_all(global.parent().unwrap()).unwrap();
    }

    // danger: reached-people: a dateless closed task must not shadow a timestamped post-reopen closed task in
    // by_record, and an open task on a later record must beat a closed task on an earlier record.
    #[test]
    fn by_record_and_stand_prefer_timestamped_and_open_tasks_over_dateless_or_earlier_closed_tasks() {
        let end = fleetd_infra::time::parse_ts_epoch("2999-01-01T00:00:00Z").unwrap();
        let dateless = json!({"id": "task/1", "state": "done", "next": "record ffffffff", "closed": {"why": "fixed earlier"}});
        let newer = json!({"id": "task/2", "state": "done", "next": "record ffffffff", "closed": {"why": "SEEN: fixed after", "at": end + 60.0}});
        let wanted: BTreeSet<String> = ["ffffffff", "eeeeeeee"].map(String::from).into();
        for (order, tasks) in [("dateless-first", vec![dateless.clone(), newer.clone()]), ("newer-first", vec![newer, dateless])] {
            let mut rows = vec![row(&["ffffffff-1", "eeeeeeee-1"], "nobody", "")];
            rows[0].at = "2999-01-01T00:00:00Z".into();
            stand(&mut rows, &tasks, &wanted, end + 120.0);
            assert_eq!(
                (rows[0].task.as_str(), rows[0].state.as_str()),
                ("task/2", "works"),
                "{order}: timestamped post-reopen task must beat dateless closed task: {:?}",
                rows[0]
            );
        }
        let closed_first = json!({"id": "task/3", "state": "done", "next": "record aaaa1111", "closed": {"why": "built", "at": end + 60.0}});
        let open_second = json!({"id": "task/4", "state": "open", "next": "record bbbb2222"});
        let wanted2: BTreeSet<String> = ["aaaa1111", "bbbb2222"].map(String::from).into();
        let mut rows2 = vec![row(&["aaaa1111-1", "bbbb2222-1"], "nobody", "")];
        rows2[0].at = "2999-01-01T00:00:00Z".into();
        stand(&mut rows2, &[closed_first, open_second], &wanted2, end + 120.0);
        assert_eq!(
            (rows2[0].task.as_str(), rows2[0].state.as_str()),
            ("task/4", "work"),
            "open task on second record must beat closed task on first record: {:?}",
            rows2[0]
        );
    }

    // danger: lost-data: a delayed/retried older word joining an already-resolved ask must not regress row.at
    // backwards or falsely reopen the ask.
    #[test]
    fn delayed_older_word_joining_resolved_ask_does_not_regress_at_or_falsely_reopen() {
        let mut solved = row(&["aaaa1111-1", "cccc3333-1"], "works", "task/2");
        solved.at = "2999-01-01T11:00:00Z".into();
        let delayed = Word {
            id: "bbbb2222-1".into(),
            at: "2999-01-01T10:00:00Z".into(),
            seat: String::new(),
            text: "earlier ask retried late".into(),
            place: None, private: false,
        };
        let line = join_word(&mut solved, &delayed, None, true, 2.0);
        assert!(line.is_none(), "delayed older word must not reopen resolved ask: {line:?}");
        assert_eq!(
            (solved.state.as_str(), solved.task.as_str(), solved.at.as_str()),
            ("works", "task/2", "2999-01-01T11:00:00Z"),
            "delayed older word regressed resolved ask: {solved:?}"
        );
        assert_eq!(solved.records, ["aaaa1111-1", "cccc3333-1", "bbbb2222-1"]);
    }

    // danger: lost-data: two words arriving in the same hourly pass (word 1 at 10:00, task/1 closing with SEEN at
    // 10:15, word 2 re-asking at 10:20) must advance row.at to 10:20 so post-follow restate does not fold word 2 away.
    #[test]
    fn same_pass_two_word_reask_does_not_fold_away_into_earlier_closed_task() {
        use std::os::unix::fs::PermissionsExt as _;
        let global = std::env::temp_dir().join(format!("his-asks-same-pass-two-{}", std::process::id())).join("_global");
        let _ = std::fs::remove_dir_all(global.parent().unwrap());
        let record = record_path(&global, None, None);
        std::fs::create_dir_all(record.parent().unwrap()).unwrap();
        std::fs::create_dir_all(global.join(".state")).unwrap();
        let t_1000 = fleetd_infra::time::parse_ts_epoch("2999-01-01T10:00:00Z").unwrap();
        let t_1015 = fleetd_infra::time::parse_ts_epoch("2999-01-01T10:15:00Z").unwrap();
        let t_1030 = fleetd_infra::time::parse_ts_epoch("2999-01-01T10:30:00Z").unwrap();
        std::fs::write(
            global.join("settings.json"),
            json!({
                JUDGE_KEY: ["local:x"],
                "tasks.fab_home": global.parent().unwrap().display().to_string(),
            })
            .to_string(),
        )
        .unwrap();
        let ledger = global.join("follow.jsonl");
        let task = json!({
            "id": "task/1", "kind": "task", "state": "done", "title": "record aaaa1111",
            "created": t_1000, "at": t_1015, "ev": "done", "by": "a",
            "closed": {"why": "abcd1234abcd SEEN: fixed first ask", "by": "a", "at": t_1015},
            "comments": []
        });
        std::fs::write(&ledger, format!("{task}\n")).unwrap();
        std::fs::set_permissions(&ledger, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::write(
            &record,
            [
                format!("{}\n", json!({"id": "aaaa1111-1", "at": "2999-01-01T10:00:00Z", "text": "fix the gate"})),
                format!("{}\n", json!({"id": "bbbb2222-1", "at": "2999-01-01T10:20:00Z", "text": "gate broke again"})),
            ]
            .concat(),
        )
        .unwrap();
        let first_id = ask_id(&["aaaa1111-1".to_string()]);
        let settings = crate::settings::Settings::load(&global);
        let got = run_at(
            &global,
            &global,
            t_1030,
            true,
            &settings,
            &move |_, _, _, prompt| Ok(if prompt.contains(&first_id) { format!("same {first_id}") } else { "ask fix the gate".into() }),
            None,
        );
        assert_eq!(got.rows.len(), 1, "both words must share one row: {:?}", got.rows);
        assert_eq!(
            (got.rows[0].state.as_str(), got.rows[0].task.as_str(), got.rows[0].at.as_str()),
            ("nobody", "", "2999-01-01T10:20:00Z"),
            "same-pass second word at 10:20 must not be folded into task/1 closed at 10:15: {:?}",
            got.rows[0]
        );
        assert_eq!(got.rows[0].records, ["aaaa1111-1", "bbbb2222-1"]);
        std::fs::remove_dir_all(global.parent().unwrap()).unwrap();
    }

}
