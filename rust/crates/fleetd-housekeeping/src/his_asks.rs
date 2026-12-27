//! The gc loop's `his-asks` step: the file behind the console page of what the owner asked, written by a clock.
//!
//! THE FILE. `<global>/.state/his-asks.jsonl`, mode 600, one JSON row per ask, the last row of an id winning. A row is
//! `{v, id, at, records, project, seat, gist, state, task, evidence, missing, by, ts}`. `state` is one of six words:
//! `works`, `built`, `work`, `waits`, `dropped`, `nobody`.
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
//! own reader holds), an abandoned one `dropped`, and no task at all is `nobody`.
//!
//! NOTHING IS FILED WITHOUT A JUDGEMENT. A word is an ask only when a model of another family says so, and the gist is
//! the model's, never his own first words: the file carries the gist only. The judgement goes through the routes of
//! `inject.aftlog_model` and the front's own composition (`superfan::ask_route`, the aftlog judge's door), which holds
//! no key of its own. A word is given the gists already on the page, so that one on an ask that is there comes back as
//! `same ID` and joins that row. No route or no answer: the cursor stays before that word and the next pass asks again,
//! at most `ASK_PER_PASS` words a pass.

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
/// The journal dir this step begins with, under the fleet dir (`<global>`'s parent), and the name rule of the file in
/// it: the newest `his-asks*.tsv`. The rule, not one day's file: a new census of his asks lands beside the old one and
/// the step reads the newest.
pub const SEED_JOURNAL_DIR: &str = "journal";
pub const SEED_PREFIX: &str = "his-asks";
/// One row's shape.
pub const V: u32 = 1;
/// A gist is at most this many plain words.
pub const GIST_WORDS: usize = 15;

/// The six words, in the order the page shows them.
pub const STATES: [&str; 6] = ["works", "built", "work", "waits", "dropped", "nobody"];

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
    pub at: String,
    pub seat: String,
    pub text: String,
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
    let head = parts.next().unwrap_or("").to_ascii_lowercase();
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
        return Ok(Judged { id: String::new(), gist: Some(gist), by: route.to_string() });
    }
    // A reading that is neither of the two shapes is no answer: the word waits and the next pass asks again.
    Err(format!("the reader answered {:?}, which is neither 'same ID' nor 'ask <gist>' nor 'remark'", said.chars().take(60).collect::<String>()))
}

fn judge_with(
    routes: &[String],
    open_gists: &[(String, String)],
    word: &str,
    mut allow_route: impl FnMut(&str) -> bool,
    mut ask: impl FnMut(&str, &str) -> Result<String, String>,
) -> Result<Judged, String> {
    if routes.is_empty() {
        return Err(format!("{STEP}: no route names a model ({JUDGE_KEY} is unset)"));
    }
    let asked: Vec<String> = open_gists.iter().map(|(id, g)| format!("{id}: {g}")).collect();
    let prompt = format!(
        "One line of his words is below. Say whether it is an ask of the owner's work or only a remark. \
         If it is an ask already among the open ones, answer exactly: same <ID>. \
         Otherwise answer: ask <at most {GIST_WORDS} plain words saying the ask>. A remark answers: remark. \
         Say only the ask or the gist, never the words themselves.\n\nOpen asks:\n{}\n\nHis words:\n{}",
        asked.join("\n"),
        word
    );
    let mut reasons: Vec<String> = Vec::new();
    for route in routes {
        if !allow_route(route) {
            reasons.push(format!("{route}: skipped, not shown to be a local model ({})", fleetd_infra::localread::KEY));
            continue;
        }
        let out = match ask(route, &prompt) {
            Ok(s) => s,
            Err(why) => {
                reasons.push(format!("{route}: {why}"));
                continue;
            }
        };
        match parse_verdict(route, open_gists, &out) {
            Ok(judged) => return Ok(judged),
            Err(why) => reasons.push(format!("{route}: {why}")),
        }
    }
    Err(format!("{STEP}: no route answered ({})", reasons.join("; ")))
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
    ask: &AskRouteFn,
) -> Result<Judged, String> {
    judge_with(
        routes,
        open_gists,
        word,
        |route| !local_only || route_is_local(route, served, state_root),
        |route, prompt| ask(global, state_root, route, prompt),
    )
}

/// The record's row of one id, read back by id so that only that word's own stamp, seat and words are carried.
fn word_of(record: &Path, id: &str) -> Option<Word> {
    let bytes = fleetd_infra::fs::read_regular(record).ok()?;
    for line in String::from_utf8_lossy(&bytes).lines() {
        let Ok(row) = serde_json::from_str::<Map<String, Value>>(line) else { continue };
        if row.get("id").and_then(Value::as_str) != Some(id) {
            continue;
        }
        return Some(Word {
            at: row.get("at").and_then(Value::as_str).unwrap_or("").to_string(),
            seat: row.get("seat").and_then(Value::as_str).unwrap_or("").to_string(),
            text: row.get("text").and_then(Value::as_str).unwrap_or("").to_string(),
        });
    }
    None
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
    pub errors: usize,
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
    if meta.len() == cur.offset && cur.pending.is_empty() {
        got.lines.push(format!("{STEP}: nothing new in the record of his words"));
        got.rows = read(global);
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
    let mut rows = read(global);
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
    let mut pending = std::mem::take(&mut cur.pending);
    let mut asked = 0;
    while asked < ASK_PER_PASS && !pending.is_empty() {
        let rid = pending.remove(0);
        asked += 1;
        let word = match word_of(&record, &rid) {
            Some(w) => w,
            // The row went away while this pass read: nothing is filed for it, and it is not asked again.
            None => continue,
        };
        let open_gists: Vec<(String, String)> = rows.iter().filter(|r| !r.gist.is_empty()).map(|r| (r.id.clone(), r.gist.clone())).collect();
        let local_only = keeps_local(&kept, state_root, &word.seat);
        let verdict = match judge(global, state_root, &routes, &served, local_only, &open_gists, &word.text, ask) {
            Ok(v) => v,
            Err(why) => {
                // No route or no answer: the word is not answered, and the next pass asks again.
                pending.push(rid.clone());
                got.lines.push(format!("{STEP}: {rid} got no answer: {why}"));
                break;
            }
        };
        if verdict.gist.is_none() {
            if let Some(i) = rows.iter().position(|r| !verdict.id.is_empty() && r.id == verdict.id) {
                if !rows[i].records.iter().any(|r| joins(r, &rid)) {
                    rows[i].records.push(rid.clone());
                    rows[i].id = ask_id(&rows[i].records);
                    rows[i].ts = now;
                    // He spoke on it again, so it no longer waits for him.
                    if rows[i].state == "waits" { rows[i].state = "work".to_string(); }
                    got.joined += 1;
                }
            }
            continue; // a remark, or a word that is the same as an ask already there.
        }
        let gist = verdict.gist.clone().unwrap_or_default();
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
        });
        got.added += 1;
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

/// The records of `wanted` a task row names, by their first eight characters. Each task is written out once.
fn names(t: &Map<String, Value>, wanted: &BTreeSet<String>) -> BTreeSet<String> {
    let text = serde_json::to_string(t).unwrap_or_default();
    text.split(|c: char| !c.is_ascii_hexdigit()).filter(|w| wanted.contains(*w)).map(str::to_string).collect()
}

fn abandoned(t: &Map<String, Value>) -> bool {
    ["state", "status"].iter().any(|k| record::s(t, k).starts_with("abandoned"))
}

/// Whether somebody judged this row and gave it no task.
fn judged(row: &Row) -> bool { row.task.is_empty() && !matches!(row.state.as_str(), "nobody" | "work") }

fn stand(rows: &mut [Row], tasks: &[Value], wanted: &BTreeSet<String>, now: f64) -> usize {
    let mut by_id: BTreeMap<String, &'static str> = BTreeMap::new();
    let mut by_record: BTreeMap<String, String> = BTreeMap::new();
    for value in tasks {
        let Some(t) = value.as_object() else { continue };
        let id = record::s(t, "id").to_string();
        let open = !record::closed(t);
        let seen = t.get("comments").and_then(Value::as_array).into_iter().flatten()
            .any(|c| ["text", "body"].iter().any(|k| c[*k].as_str().is_some_and(|s| s.trim_start().starts_with("SEEN"))));
        let state = if open && fleetd_infra::owner_wait::marked_waits_on_owner(value) { "waits" } else if open { "work" }
            else if abandoned(t) { "nobody" } else if seen { "works" } else { "built" };
        for r in names(t, wanted) {
            if open || !by_record.contains_key(&r) {
                by_record.insert(r, id.clone());
            }
        }
        by_id.insert(id, state);
    }
    let mut changed = 0;
    for row in rows.iter_mut().filter(|row| !judged(row)) {
        let task = if row.task.is_empty() {
            row.records.iter().find_map(|r| by_record.get(r.get(..JOIN_PREFIX)?)).cloned()
        } else {
            Some(row.task.clone())
        };
        let Some((task, state)) = task.and_then(|t| { let s = *by_id.get(&t)?; Some((t, s)) }) else { continue };
        // A closed task without a SEEN line does not take back what somebody saw working.
        let state = if state == "built" && row.state == "works" { "works" } else { state };
        if row.task != task || row.state != state {
            row.task = task;
            row.state = state.to_string();
            row.ts = now;
            changed += 1;
        }
    }
    changed
}

/// One pass: seed the file when it holds nothing, then read the record past the cursor, then set each row's state from
/// its task. `apply` is false for a dry look, which reads and tells and writes nothing.
pub fn run(global: &Path, now: f64, apply: bool, settings: &crate::settings::Settings, ask: &AskRouteFn) -> Got {
    run_at(global, &global.join("fleetd-front"), now, apply, settings, ask)
}

pub fn run_at(global: &Path, state_root: &Path, now: f64, apply: bool, settings: &crate::settings::Settings, ask: &AskRouteFn) -> Got {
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
        if let Some(Err(why)) = (!rows.is_empty()).then(|| write(global, &rows)) {
            got.errors += 1;
            got.lines.push(why);
        }
    } else {
        got.lines.push(format!("{STEP}: report only; `fleet gc --step {STEP} --apply` writes the file"));
    }
    got.rows = rows;
    got.lines.insert(0, format!("{STEP}: {} rows, {} new asks, {} joined, {} restated", got.rows.len(), got.added, got.joined, got.restated));
    got
}

/// The count the page must match: the rows the file holds, by the six words.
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
            state: state.into(), task: task.into(), evidence: String::new(), missing: String::new(), by: "a census".into(), ts: 1.0 }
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
        // The next word, written after the clock began, does wait for a reader; no route is set, so it is asked again.
        use std::io::Write as _;
        let mut more = std::fs::OpenOptions::new().append(true).open(&record).unwrap();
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
            json!({"id": "task/2", "state": "done"}),
            json!({"id": "task/3", "state": "done", "comments": [{"text": "SEEN: I ran it"}]}),
            json!({"id": "task/5", "state": "done"}),
        ];
        let wanted = ["aaaaaaa1", "aaaaaaa2", "aaaaaaa3", "aaaaaaa5"].map(String::from).into();
        assert_eq!(stand(&mut rows, &tasks, &wanted, 2.0), 3);
        let states: Vec<&str> = rows.iter().map(|r| r.state.as_str()).collect();
        assert_eq!(states, ["waits", "built", "works", "works", "works"]);
        assert_eq!(rows[0].task, "task/1");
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
        let judged = judge_with(&routes, &[], "please fix", |r| r.starts_with("local:"), |r, _| {
            called.push(r.to_string());
            if r == "local:b" { Err("down".into()) } else { Ok("ask fix the gate".into()) }
        }).expect("fallback route answers");
        assert_eq!(called, ["local:b", "local:c"]);
        assert_eq!(judged.gist.as_deref(), Some("fix the gate"));
        assert_eq!(judged.by, "local:c");
        std::fs::remove_dir_all(global.parent().unwrap()).unwrap();
    }
}
