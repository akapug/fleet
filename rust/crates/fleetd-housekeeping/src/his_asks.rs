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
//! THE CLOCK. Each pass reads the new rows of the record of his words past a `(dev, ino, offset)` cursor and files each
//! one that is not already there: a word whose record id stands in a row joins that row, so no ask is counted twice.
//! A row's state is then set from the task that names its record: an open task is `work`, one stood down on him is
//! `waits`, a closed one is `built` (a seen proof on the live version reads `works`, which needs the proof the page's
//! own reader holds). No task, or an abandoned one, is `nobody`, or `answered` while the session that heard each of its
//! words marks it answered.
//!
//! NOTHING IS FILED WITHOUT A JUDGEMENT. A word is an ask only when a model of another family says so, and the gist is
//! the model's, never his own first words: the file carries the gist only. The judgement goes through the routes of
//! `inject.aftlog_model` and the front's own composition (`superfan::ask_route`, the aftlog judge's door), which holds
//! no key of its own. TWO CALLS: the words alone are asked whether it is an ask, and only a yes is given the OPEN gists
//! already on the page, so that one on an ask that is there comes back as `same ID` and joins that row. No route or no
//! answer: the cursor stays before that word and the next pass asks again, at most `ASK_PER_PASS` words a pass.

use crate::atomic_write_bytes;
use fleetd_infra::ownerwords::{private, record_path};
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
    /// His first word on it.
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
}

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
        return Ok(Judged { id: String::new(), gist: None, by: route.to_string() });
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
        return Ok(Judged { id, gist: None, by: format!("{route}:same") });
    }
    if head == "ask" && !tail.is_empty() {
        let gist = tail.split_whitespace().take(GIST_WORDS).collect::<Vec<_>>().join(" ");
        if token_gist(&gist) {
            // A bare token is an id, not an ask: the reader meant `same <ID>` and did not say so. No answer: the word
            // waits and the next route is asked, rather than a token standing on the page as a gist.
            return Err(format!("{route} answered a bare token as the ask"));
        }
        return Ok(Judged { id: String::new(), gist: Some(gist), by: route.to_string() });
    }
    // A reading of no known shape is no answer: the word waits. What the model wrote may repeat him, so it is not quoted.
    Err("the reader's answer is neither 'same ID' nor 'ask <gist>' nor 'remark'".to_string())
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
            Ok(false) => return Ok(Judged { id: String::new(), gist: None, by: route.to_string() }),
            Err(why) => {
                misshaped = true;
                reasons.push(format!("{route}: {why}"));
                continue;
            }
            // A yes with nothing to join it to: the reader already said the ask, so its own gist stands.
            Ok(true) if !joining => match parse_verdict(route, &[], &out) {
                Ok(judged) => return Ok(judged),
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
            Ok(judged) => return Ok(judged),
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

/// The rows of the two ledgers that hold an id and a title, in their written order: one read of each.
fn cards(global: &Path) -> Vec<CardRow> {
    let mut all = Vec::new();
    for path in [global.join(ASKS_LEDGER), global.join(DECISIONS_LEDGER)] {
        let Ok(bytes) = fleetd_infra::fs::read_regular(&path) else { continue };
        for line in String::from_utf8_lossy(&bytes).lines() {
            let Ok(row) = serde_json::from_str::<Map<String, Value>>(line) else { continue };
            let word = |k: &str| row.get(k).and_then(Value::as_str).map(str::to_string);
            let (Some(id), Some(title)) = (word("id"), word("title")) else { continue };
            // Decision cards keep the seat in `asker`, not `source`; `asker_of` reads only `seat` or `source`, so
            // read `asker` too.
            let asker = fleetd_chat::owner_cards::asker_of(&row).or_else(|| word("asker").map(|a| a.to_lowercase()));
            all.push(CardRow { asker, words_record: word("words_record"), delivered_ref: word("delivered_ref"), id, title });
        }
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
    pub errors: usize,
    /// Set when words waited and none was read: how many, and the kind of the last fault.
    pub unread: Option<String>,
}

/// Read the record of his words past the cursor and file each new word. A word whose record id already stands in a row
/// joins that row (`joined`); one that stands in no row is filed as `nobody` until a task names it.
pub fn follow(global: &Path, now: f64, apply: bool, settings: &crate::settings::Settings, ask: &AskRouteFn) -> Got {
    follow_at(global, &global.join("fleetd-front"), now, apply, settings, ask)
}

pub fn follow_at(global: &Path, state_root: &Path, now: f64, apply: bool, settings: &crate::settings::Settings, ask: &AskRouteFn) -> Got {
    let mut got = Got::default();
    let record = record_path(global, None, None);
    let meta = match std::fs::metadata(&record) {
        Ok(m) => m,
        Err(e) => {
            got.errors += 1;
            got.lines.push(format!("{STEP}: the record of his words does not read at {}: {e}", record.display()));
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
    let mut rows = read(global);
    let repair: BTreeSet<String> = rows.iter().filter(|r| token_gist(&r.gist)).filter_map(|r| r.records.first().cloned()).collect();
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
            got.rows = read(global);
            return got;
        }
    };
    let mut tail = Vec::new();
    if file.seek(std::io::SeekFrom::Start(cur.offset)).and_then(|_| file.read_to_end(&mut tail)).is_err() {
        got.errors += 1;
        got.lines.push(format!("{STEP}: the record of his words did not read from its cursor"));
        got.rows = read(global);
        return got;
    }
    let gone = match fleetd_chat::owner_words_withdrawn(&record) {
        Ok(gone) => gone,
        Err(why) => {
            got.errors += 1;
            got.lines.push(format!("{STEP}: {why}"));
            got.rows = read(global);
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
        if private(&row) {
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
    let (mut asked, mut read, mut back, mut fault) = (0, 0, Vec::new(), "");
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
            .filter(|r| !stays && !r.gist.is_empty() && !token_gist(&r.gist))
            .map(|r| (r.id.clone(), r.gist.clone()))
            .collect();
        let local_only = keeps_local(&kept, state_root, &word.seat);
        let hit = card_hit(&cards(global), &word.id, word.place.as_ref());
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
        if verdict.gist.is_none() {
            // A repair word the reader says is the same as another ask MOVES to that row, and the token row goes:
            // the word was filed there by mistake, so it is not filed a second time beside it, and the moved word
            // is no new speech, so it does not take a waits row back to work.
            let moved = repair_ids.contains(&rid) && !verdict.id.is_empty();
            if moved {
                if let Some(j) = rows.iter().position(|r| r.id != verdict.id && r.records.iter().any(|x| joins(x, &rid))) {
                    rows[j].records.retain(|x| !joins(x, &rid));
                    if rows[j].records.is_empty() { rows.remove(j); } else { rows[j].id = ask_id(&rows[j].records); }
                }
            }
            if let Some(i) = rows.iter().position(|r| !verdict.id.is_empty() && r.id == verdict.id) {
                if !rows[i].records.iter().any(|r| joins(r, &rid)) {
                    rows[i].records.push(rid.clone());
                    rows[i].id = ask_id(&rows[i].records);
                    rows[i].ts = now;
                    if rows[i].state == "waits" && !moved { rows[i].state = "work".to_string(); }
                    if rows[i].card.is_empty() {
                        if let Some((id, _)) = &hit { rows[i].card = id.clone(); }
                    }
                    got.joined += 1;
                }
            }
            continue; // a remark, or a word that is the same as an ask already there.
        }
        let gist = verdict.gist.clone().unwrap_or_default();
        if let Some(i) = rows.iter().position(|r| r.records.iter().any(|x| joins(x, &rid))) {
            rows[i].gist = gist;
            rows[i].by = verdict.by;
            rows[i].ts = now;
            got.registed += 1;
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
        });
        got.added += 1;
    }
    pending.append(&mut back);
    if read == 0 && !fault.is_empty() {
        got.unread = Some(format!("{} of his words waited and none was read: {fault}", pending.len()));
    }
    cur.pending = pending;
    save_cursor(global, &cur);
    got.rows = rows;
    got
}

/// Set each row's state from its task. A row without one looks for the task that names one of its records (an open one
/// first); while none does, its state stands. A row somebody judged and gave no task (works, built, waits, dropped) is left as it was judged:
/// a wide open task that also names the record says nothing about that one ask.
pub fn restate(global: &Path, rows: &mut [Row], now: f64) -> usize {
    let wanted: BTreeSet<String> = rows.iter().filter(|r| !judged(r)).flat_map(|r| &r.records).filter_map(|r| r.get(..JOIN_PREFIX)).map(str::to_string).collect();
    let held: BTreeSet<&str> = rows.iter().map(|r| r.task.as_str()).filter(|t| !t.is_empty()).collect();
    if wanted.is_empty() && held.is_empty() {
        return 0;
    }
    let keep = |t: &Map<String, Value>| held.contains(record::s(t, "id")) || !(abandoned(t) || names(t, &wanted).is_empty());
    let Ok(tasks) = fleetd_tasks::Tasks::open(global).rows_where(keep) else { return 0 };
    stand(rows, &tasks, &wanted, now)
}

/// A session's words it marks answered (true) or not, by record id: handed in by the program above, which links the crate
/// that keeps the mark.
pub type AnsweredFn = dyn Fn(&Path, &str) -> BTreeMap<String, bool> + Send + Sync;

/// A row no task holds stands as `answered` while every word of it was answered in the session that heard it, and as
/// `nobody` while one was not. A row with a word nothing can say that of stays as it is.
fn answer(global: &Path, rows: &mut [Row], said: &AnsweredFn, now: f64) -> usize {
    let free = |r: &Row| r.task.is_empty() && matches!(r.state.as_str(), "nobody" | "answered");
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

/// The records of `wanted` a task row names, by their first eight characters. Each task is written out once.
fn names(t: &Map<String, Value>, wanted: &BTreeSet<String>) -> BTreeSet<String> {
    let text = serde_json::to_string(t).unwrap_or_default();
    text.split(|c: char| !c.is_ascii_hexdigit()).filter(|w| wanted.contains(*w)).map(str::to_string).collect()
}

fn abandoned(t: &Map<String, Value>) -> bool {
    ["state", "status"].iter().any(|k| record::s(t, k).starts_with("abandoned"))
}

/// Whether somebody judged this row and gave it no task.
fn judged(row: &Row) -> bool { row.task.is_empty() && !matches!(row.state.as_str(), "nobody" | "work" | "answered") }

fn stand(rows: &mut [Row], tasks: &[Value], wanted: &BTreeSet<String>, now: f64) -> usize {
    let mut by_id: BTreeMap<String, &'static str> = BTreeMap::new();
    let mut by_ev: BTreeMap<String, String> = BTreeMap::new();
    let mut by_record: BTreeMap<String, String> = BTreeMap::new();
    let mut given_up: BTreeSet<String> = BTreeSet::new();
    for value in tasks {
        let Some(t) = value.as_object() else { continue };
        let id = record::s(t, "id").to_string();
        if abandoned(t) {
            given_up.insert(id);
            continue;
        }
        let open = !record::closed(t);
        let seen = t.get("comments").and_then(Value::as_array).into_iter().flatten()
            .any(|c| ["text", "body"].iter().any(|k| c[*k].as_str().is_some_and(|s| s.trim_start().starts_with("SEEN"))));
        let state = if open && fleetd_infra::owner_wait::marked_waits_on_owner(value) { "waits" } else if open { "work" }
            else if seen { "works" } else { "built" };
        // Where the task gives the row its state, the evidence is the task's own, so an old sentence cannot stand beside a new state.
        let sha = t.get("closed_commit").and_then(Value::as_object).and_then(|o| o.get("sha")).and_then(Value::as_str).unwrap_or("");
        let ev = if open { format!("{id}, open") } else if sha.is_empty() { format!("{id}, ended") } else { format!("{id}, ended {sha}") };
        for r in names(t, wanted) {
            if open || !by_record.contains_key(&r) {
                by_record.insert(r, id.clone());
            }
        }
        by_id.insert(id.clone(), state);
        by_ev.insert(id, ev);
    }
    let mut changed = 0;
    for row in rows.iter_mut().filter(|row| !judged(row)) {
        // A row whose task was given up is judged like one without a task.
        if given_up.contains(&row.task) {
            row.task.clear();
            row.evidence.clear();
            row.state = "nobody".to_string();
            row.ts = now;
            changed += 1;
        }
        let task = if row.task.is_empty() {
            row.records.iter().find_map(|r| by_record.get(r.get(..JOIN_PREFIX)?)).cloned()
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
    let mut got = follow_at(global, state_root, now, apply, settings, ask);
    if !seed_lines.is_empty() {
        seed_lines.extend(got.lines);
        got.lines = seed_lines;
    }
    let mut rows = got.rows.clone();
    let changed = restate(global, &mut rows, now);
    got.restated = changed;
    if apply {
        if let Some(said) = said {
            got.restated += answer(global, &mut rows, said, now);
        }
        backfill_cards(global, &mut rows);
    }
    if apply {
        if let Some(Err(why)) = (!rows.is_empty()).then(|| write(global, &rows)) {
            got.errors += 1;
            got.lines.push(why);
        }
    } else {
        got.lines.push(format!("{STEP}: report only; `fleet gc --step {STEP} --apply` writes the file"));
    }
    got.rows = rows;
    got.lines.insert(0, format!("{STEP}: {} rows, {} new asks, {} joined, {} restated, {} registed", got.rows.len(), got.added, got.joined, got.restated, got.registed));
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

    fn row(records: &[&str], state: &str, task: &str) -> Row {
        let records: Vec<String> = records.iter().map(|r| r.to_string()).collect();
        Row { v: V, id: ask_id(&records), at: "2026-12-23T10:00:00Z".into(), records, project: String::new(), seat: String::new(), gist: "mend the gate".into(),
            state: state.into(), task: task.into(), evidence: String::new(), missing: String::new(), by: "a census".into(), ts: 1.0, card: String::new() }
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

    // danger: stuck: an ask nobody has keeps its state for ever when its task is never found by the record's id.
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
            let out = home.run_pass(&[STEP.to_string()], true, false, None, &Default::default()).remove(0);
            (calls.load(Ordering::SeqCst), load_cursor(&global).pending, read(&global).len(), out.error.unwrap_or_default())
        };
        let (calls, waits, rows, why) = run("one-odd", |p| Ok(if p.ends_with("one") { "UNSHAPED" } else { "Ask: mend it" }.into()));
        // Four calls for three words: the last one is asked twice by design, whether it is an ask and then which ask
        // it joins, once a row filed earlier in the pass gave it an open ask to join.
        assert_eq!((calls, waits, rows, why.as_str()), (4, vec!["one".to_string()], 2, ""));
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
        assert_eq!(called, ["local:b", "local:c"]);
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

        // fleet-demowb-claude-32's reading: on a repair pass a "same OTHER" answer must MOVE the word to that row and drop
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

}
