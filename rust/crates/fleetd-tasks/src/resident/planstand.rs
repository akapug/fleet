//! WAITS FOR A CLOCK: an open piece whose wait is a time and nothing else ("Saturday 6 AM") could be done now.
//!
//! UNKNOWN IS NEVER ZERO: a page or task record that does not read keeps the last parts with no counts and no standstill;
//! a repository that does not read leaves every count null and says no "no landing".
//!
//! AT ONCE ON THE PAGE, LATER IN THE CHAT: "no task", "no keeper" and "waits for a clock" are in the file at once and
//! wake only after they stood 2 h (`stands_since`, kept in the file), so somebody editing the page is not called.
//!
//! ONE STANDSTILL, ONE ROW: the key is the part, the kind and the sha of its last landing. That sha is kept in the file
//! (`last_sha`), so neither a restart nor a landing older than the 24 h window makes the same standstill new.
//!
//! GIT: an unchanged tip costs one `rev-parse`; a moved one one `log` of what it brought; the first look two.
//!
//! OFF: `tasks.plan_page` empty, the shipped value.

use super::{mount_row_watch, row_ended, tell_once, values_arc, Rows, Tell};
use crate::git::{Git, How};
use fleetd_bones::clock::Outcome;
use fleetd_bones::Bones;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const TICK: &str = "timer:kernel:tick:plan-stands";
pub const PAGE_KEY: &str = "tasks.plan_page";
pub const REPOS_KEY: &str = "tasks.plan_repos";
const LOOK_S: f64 = 300.0;
/// How long a part goes without a landing before it stands, and how long any other standstill lasts before its wake.
const STILL_S: f64 = 7200.0;
const WINDOW_S: f64 = 86400.0;
const GIT_TIMEOUT: Duration = Duration::from_secs(30);

/// The project's lead seat, or why none.
pub type LeadOf = super::rowclock::LeadOf;

pub struct Binds {
    pub rows: Rows,
    pub lead: LeadOf,
    pub tell: Tell,
}

struct Knobs {
    project: String,
    page: PathBuf,
    repos: Vec<(String, PathBuf)>,
}

/// None when the watch is off.
fn knobs(v: &Map<String, Value>) -> Result<Option<Knobs>, String> {
    let page = v.get(PAGE_KEY).and_then(Value::as_str).map_or("", str::trim);
    if page.is_empty() {
        return Ok(None);
    }
    let pair = |w: &str| w.split_once('=').map(|(a, b)| (a.trim().to_owned(), b.trim().to_owned())).filter(|(a, b)| !a.is_empty() && !b.is_empty());
    let (project, path) = pair(page).ok_or_else(|| format!("{PAGE_KEY} is not PROJECT=PATH"))?;
    let words = v.get(REPOS_KEY).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str);
    let repos = words
        .map(|w| pair(w).map(|(n, p)| (n, PathBuf::from(p))).ok_or_else(|| format!("{REPOS_KEY}: {w:?} is not NAME=PATH")))
        .collect::<Result<_, _>>()?;
    Ok(Some(Knobs { project, page: PathBuf::from(path), repos }))
}

#[derive(Debug, Default, PartialEq)]
struct Part {
    /// "A, B, C".
    label: String,
    title: String,
    tasks: Vec<u64>,
    keeper: Option<String>,
    companions: Vec<u64>,
    unread: Option<String>,
    pieces: Vec<Piece>,
}

#[derive(Debug, PartialEq)]
struct Piece {
    /// The piece's own words, for the wake.
    name: String,
    /// The state cell begins with ON or GONE.
    ended: bool,
    /// Its "when" cell, or else its state cell, names a time and nothing else.
    clock: bool,
    tasks: Vec<u64>,
}

/// The task numbers a cell names: 4 to 6 digits standing alone or after `task/`, never the tail of a lane's name
/// (`box-browser-1230`) or a page line (`44:99`).
fn numbers(cell: &str) -> Vec<u64> {
    let b = cell.as_bytes();
    let (mut out, mut i) = (Vec::new(), 0);
    while i < b.len() {
        if !b[i].is_ascii_digit() {
            i += 1;
            continue;
        }
        let start = i;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        let before = cell[..start].chars().next_back();
        let alone = before.is_none_or(|c| c.is_whitespace() || "(,;".contains(c)) || cell[..start].ends_with("task/");
        let ended = cell[i..].chars().next().is_none_or(|c| !c.is_alphanumeric());
        if alone && ended && (4..=6).contains(&(i - start)) {
            out.extend(cell[start..i].parse::<u64>().ok());
        }
    }
    out
}

/// Whether a cell's wait is a clock alone: a weekday, date or clock time, and beside it only after/from/at and the zone
/// words. A condition ("one day on the new rooms") or a deadline ("by 4 AM", "tonight") is another word, so no.
fn waits_for_a_clock(cell: &str) -> bool {
    const DAYS: [&str; 7] = ["monday", "tuesday", "wednesday", "thursday", "friday", "saturday", "sunday"];
    const MONTHS: [&str; 12] = ["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"];
    let digits = |s: &str, sep: char| s.split(sep).count() > 1 && s.split(sep).all(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()));
    // `number` is a bare number not yet read as an hour ("6 AM") or a day ("Jan 5").
    let (mut time, mut number, mut month) = (false, false, false);
    for word in cell.to_ascii_lowercase().split(|c: char| c.is_whitespace() || c == ',' || c == '.') {
        let hour = word.strip_suffix("am").or_else(|| word.strip_suffix("pm"));
        let day = DAYS.iter().any(|d| word == *d || (word.len() >= 3 && word != "sat" && d.starts_with(word)) || word == "sat");
        match word {
            "" | "after" | "from" | "at" | "pt" => {}
            // After an hour ("6 AM") or a clock time already read ("6:20 AM").
            "am" | "pm" if number || time => (time, number) = (true, false),
            _ if number => return false,
            _ if day || digits(word, '-') || digits(word, ':') || hour.is_some_and(|h| digits(h, ':') || h.parse::<u8>().is_ok()) => time = true,
            _ if MONTHS.iter().any(|m| word.starts_with(m) && word.len() <= 4) => month = true,
            _ if !word.is_empty() && word.bytes().all(|b| b.is_ascii_digit()) => {
                if month {
                    (time, month) = (true, false);
                } else {
                    number = true;
                }
            }
            _ => return false,
        }
    }
    time && !number && !month
}

fn cells(line: &str) -> Vec<&str> {
    let t = line.trim();
    let t = t.strip_prefix('|').unwrap_or(t);
    t.strip_suffix('|').unwrap_or(t).split('|').map(str::trim).collect()
}

enum Table {
    Parts,
    Pieces { work: Option<usize>, state: Option<usize>, when: Option<usize> },
    Slices { letter: Option<char>, state: Option<usize>, when: Option<usize>, what: Option<usize> },
    Other,
}

/// The parts of the page with their pieces, and how many table rows did not read.
fn parse(text: &str) -> (Vec<Part>, usize) {
    let (mut parts, mut pieces, mut skipped) = (Vec::<Part>::new(), Vec::<(char, Piece)>::new(), 0);
    let (mut heading, mut table, mut width) = (None, None::<Table>, 0);
    for line in text.lines().map(str::trim) {
        if !line.starts_with('|') {
            table = None;
            if line.starts_with('#') {
                heading = line.trim_start_matches('#').trim_start().chars().next().filter(char::is_ascii_uppercase);
            }
            continue;
        }
        let row = cells(line);
        let Some(kind) = &table else {
            let head: Vec<String> = row.iter().map(|c| c.to_lowercase()).collect();
            let at = |name: &str| head.iter().position(|h| h.starts_with(name));
            let is = |i: usize, name: &str| head.get(i).is_some_and(|h| h == name);
            // A header cell may go on after its name: "piece, as a person sees it".
            table = Some(match () {
                () if is(0, "part") && is(1, "task") && is(2, "keeper") => Table::Parts,
                () if is(0, "part") && head.get(1).is_some_and(|h| h.starts_with("piece")) => Table::Pieces { work: at("task or lane"), state: at("state"), when: at("when") },
                () if is(0, "slice") => Table::Slices { letter: heading, state: at("state"), when: at("when"), what: at("what") },
                () => Table::Other,
            });
            width = row.len();
            continue;
        };
        if matches!(kind, Table::Other) || row.iter().all(|c| !c.is_empty() && c.chars().all(|c| c == '-' || c == ':')) {
            continue;
        }
        if row.len() != width {
            skipped += 1;
            continue;
        }
        let clock = |when: &Option<usize>, state: &Option<usize>| when.or(*state).is_some_and(|i| waits_for_a_clock(row[i]));
        match kind {
            Table::Parts => {
                let Some((label, title)) = row[0].split_once(':') else {
                    skipped += 1;
                    continue;
                };
                let title = title.trim().to_owned();
                let keeper = Some(row[2]).filter(|k| !["", "-", "?", "none"].contains(k)).map(str::to_owned);
                let companions = referenced_pages(&title);
                parts.push(Part { label: label.trim().to_owned(), title, tasks: numbers(row[1]), keeper, companions, unread: None, pieces: Vec::new() });
            }
            Table::Pieces { work, state, when } => match row[0].chars().next().filter(char::is_ascii_uppercase) {
                Some(letter) => {
                    let tasks = work.map(|i| numbers(row[i])).unwrap_or_default();
                    pieces.push((letter, Piece { name: row[1].to_owned(), ended: state_ended(&row, *state), clock: clock(when, state), tasks }));
                }
                None => skipped += 1,
            },
            Table::Slices { letter: Some(letter), state, when, what } => {
                let name = row[what.unwrap_or(0)].to_owned();
                pieces.push((*letter, Piece { name, ended: state_ended(&row, *state), clock: clock(when, state), tasks: Vec::new() }));
            }
            Table::Slices { letter: None, .. } => skipped += 1,
            Table::Other => {}
        }
    }
    for (letter, piece) in pieces {
        if let Some(part) = parts.iter_mut().find(|p| p.label.split(',').any(|l| l.trim().starts_with(letter))) {
            part.pieces.push(piece);
        }
    }
    (parts, skipped)
}

fn functions(text: &str) -> (Vec<Piece>, usize) {
    let (mut pieces, mut skipped, mut table, mut width, mut who, mut state, mut seen) = (Vec::new(), 0, false, 0, None, None, false);
    for line in text.lines().map(str::trim) {
        if !line.starts_with('|') {
            table = false;
            continue;
        }
        let row = cells(line);
        if !table {
            let head: Vec<String> = row.iter().map(|c| c.to_lowercase()).collect();
            let is_head = head.first().is_some_and(|h| h == "#") && head.iter().any(|h| h.starts_with("function"));
            let is_row = !row[0].is_empty() && row[0].chars().all(|c| c.is_ascii_digit()) && row.len() == width;
            if !is_head && seen && is_row {
                skipped += 1;
            }
            table = is_head;
            seen |= is_head;
            if is_head {
                // The function table's width is its own; a second table's header does not change it.
                width = row.len();
                who = head.iter().position(|h| h.starts_with("who"));
                state = head.iter().position(|h| h.starts_with("state"));
            }
            continue;
        }
        if row.iter().all(|c| !c.is_empty() && c.chars().all(|c| c == '-' || c == ':')) {
            continue;
        }
        if row.len() != width || row[0].is_empty() || !row[0].chars().all(|c| c.is_ascii_digit()) {
            skipped += 1;
            continue;
        }
        let tasks = who.map(|i| numbers(row[i])).unwrap_or_default();
        pieces.push(Piece { name: row[1].to_owned(), ended: state_ended(&row, state), clock: false, tasks });
    }
    (pieces, skipped)
}

fn state_ended(row: &[&str], state: Option<usize>) -> bool {
    state.is_some_and(|i| {
        row[i].split(';').any(|clause| {
            let t = clause.trim().trim_matches('*').trim();
            let word = t.split(|c: char| !c.is_ascii_alphanumeric()).next().unwrap_or("");
            match word {
                "GONE" => true,
                "ON" => {
                    let rest = t[word.len()..].trim();
                    let seen = |p: &str| p.split(|c: char| !c.is_ascii_alphanumeric()).next().is_some_and(|w| w.eq_ignore_ascii_case("seen"));
                    rest.is_empty() || rest.split(',').any(|p| seen(p.trim())) || waits_for_a_clock(rest)
                }
                _ => false,
            }
        })
    })
}

/// One non-merge commit a landing brought, that names a task.
struct Landed {
    /// When the landing put it on main.
    at: f64,
    sha: String,
    tasks: Vec<u64>,
    added: u64,
    removed: u64,
}

fn referenced_pages(text: &str) -> Vec<u64> {
    let lowered = text.to_ascii_lowercase();
    let mut out = Vec::new();
    let mut rest = lowered.as_str();
    while let Some((_, after)) = rest.split_once("page ") {
        let digits: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
        if let Ok(n) = digits.parse() {
            // The same page named twice is read once: its rows are not counted twice.
            if !out.contains(&n) {
                out.push(n);
            }
        }
        rest = after;
    }
    out
}

fn sibling(page: &Path, number: u64) -> Result<PathBuf, String> {
    let dir = page.parent().filter(|d| !d.as_os_str().is_empty()).ok_or_else(|| "the page names no directory".to_owned())?;
    let prefix = format!("{number}-");
    let page_name = page.file_name().and_then(|n| n.to_str()).unwrap_or("?");
    let names = std::fs::read_dir(dir)
        .map_err(|e| format!("the directory of {page_name} did not read: {e}"))?
        .filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().into_owned()))
        .filter(|n| n.starts_with(&prefix) && n.ends_with(".md"))
        .collect::<Vec<_>>();
    match names.len() {
        1 => Ok(dir.join(&names[0])),
        0 => Err(format!("no {prefix}*.md file beside {page_name} to read Part's function table from")),
        _ => Err(format!("{page_name} names page {number}, and its directory holds {} files {prefix}*.md", names.len())),
    }
}

struct Repo {
    path: PathBuf,
    tip: String,
    commits: Vec<Landed>,
}

fn read_parts(k: &Knobs, companions: &mut BTreeMap<u64, String>) -> Result<(Vec<Part>, Vec<String>), String> {
    let text = fleetd_infra::fs::read_regular(&k.page)
        .map_err(|e| format!("the page did not read: {e}"))
        .and_then(|b| String::from_utf8(b).map_err(|_| "the page is not UTF-8".to_owned()))?;
    let (mut parts, skipped) = parse(&text);
    if parts.is_empty() {
        return Err(format!("no part found in the page ({skipped} malformed rows skipped)"));
    }
    let mut unread = Vec::new();
    for part in &mut parts {
        if part.companions.is_empty() {
            continue;
        }
        let name = |p: &Path| p.file_name().and_then(|n| n.to_str()).unwrap_or("?").to_owned();
        let mut saids = Vec::new();
        for &number in &part.companions {
            let known = companions.get(&number).cloned();
            match sibling(&k.page, number) {
                Err(why_say) => {
                    let said = match known {
                        Some(n) => format!("{} (last read): {why_say}", n),
                        None => why_say,
                    };
                    saids.push(said);
                }
                Ok(file) => match functions_of(&file) {
                    Ok(pieces) => {
                        companions.insert(number, name(&file));
                        // The main page's own pieces stay; the sibling's are added to them.
                        part.pieces.extend(pieces);
                    }
                    Err(why_say) => saids.push(format!("{} did not read: {why_say}", name(&file))),
                },
            }
        }
        if !saids.is_empty() {
            let said = saids.join("; ");
            part.unread = Some(said.clone());
            unread.push(format!("Part {}: {said}", part.label));
        }
    }
    Ok((parts, unread))
}

/// One referenced sibling: its numbered function table into pieces.
fn functions_of(file: &Path) -> Result<Vec<Piece>, String> {
    // read_parts names the file; the reason here says only what went wrong, never a full path.
    let text = fleetd_infra::fs::read_regular(file)
        .map_err(|e| format!("the page did not read: {e}"))
        .and_then(|b| String::from_utf8(b).map_err(|_| "the page is not UTF-8".to_owned()))?;
    let (pieces, skipped) = functions(&text);
    if pieces.is_empty() {
        return Err(format!("no numbered function row read ({skipped} malformed rows skipped)"));
    }
    if skipped > 0 {
        return Err(format!("{skipped} rows of the table did not read"));
    }
    Ok(pieces)
}

fn named_tasks(message: &str) -> Vec<u64> {
    let mut out: Vec<u64> = message
        .match_indices("task/")
        .filter_map(|(i, m)| message[i + m.len()..].split(|c: char| !c.is_ascii_digit()).next()?.parse().ok())
        .collect();
    out.sort_unstable();
    out.dedup();
    out
}

fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let ran = Git { timeout: GIT_TIMEOUT }.call(dir, args, How { read: true, raw: true, ..How::default() });
    if ran.ok() {
        Ok(ran.out)
    } else {
        let why = ran.err.lines().next().unwrap_or("").trim();
        Err(format!("git {} in {}: {} {why}", args[0], dir.display(), ran.code))
    }
}

/// What the landings in `range` brought, and the first first-parent commit below it. One git process.
fn brought(dir: &Path, range: &str, tip: &str, cut: f64) -> Result<(Vec<Landed>, Option<String>), String> {
    let out = git(dir, &["log", "--numstat", "--no-renames", "--format=%x01%H%x00%ct%x00%P%x00%B%x00", range, "--"])?;
    let mut all = HashMap::new();
    for record in out.split('\u{1}').skip(1) {
        let f: Vec<&str> = record.splitn(5, '\0').collect();
        let [sha, at, parents, message, stat] = f[..] else { return Err(format!("git log in {} answered a short record", dir.display())) };
        let at: f64 = at.parse().map_err(|_| format!("git log in {} answered no time for {sha}", dir.display()))?;
        let parents: Vec<&str> = parents.split_whitespace().collect();
        let (mut added, mut removed) = (0, 0);
        for line in stat.lines() {
            let mut n = line.split('\t').map(|n| n.parse::<u64>().unwrap_or(0));
            added += n.next().unwrap_or(0);
            removed += n.next().unwrap_or(0);
        }
        all.insert(sha, (at, parents, named_tasks(message), added, removed));
    }
    let (mut chain, mut below) = (Vec::new(), Some(tip));
    while let Some((sha, commit)) = below.and_then(|s| all.get_key_value(s)) {
        chain.push((*sha, commit.0));
        below = commit.1.first().copied();
    }
    let (mut seen, mut out) = (BTreeSet::new(), Vec::new());
    for (landing, at) in chain.into_iter().rev() {
        let mut todo = vec![landing];
        while let Some(sha) = todo.pop() {
            let Some((_, parents, tasks, added, removed)) = all.get(sha) else { continue };
            if !seen.insert(sha) {
                continue;
            }
            todo.extend(parents.iter().copied());
            if parents.len() < 2 && !tasks.is_empty() && at > cut {
                out.push(Landed { at, sha: sha.to_owned(), tasks: tasks.clone(), added: *added, removed: *removed });
            }
        }
    }
    Ok((out, below.map(str::to_owned)))
}

/// Bring `held` up to the checkout's `origin/main`.
fn read_repo(path: &Path, held: Option<Repo>, now: f64) -> Result<Repo, String> {
    let cut = now - WINDOW_S;
    let tip = git(path, &["rev-parse", "--verify", "origin/main^{commit}"])?.trim().to_owned();
    if let Some(mut repo) = held.filter(|r| r.path == path) {
        repo.commits.retain(|c| c.at > cut);
        if repo.tip == tip {
            return Ok(repo);
        }
        // A tip that does not stand on the old one by first parents (rewritten, or unreadable) is read afresh.
        if let Ok((new, below)) = brought(path, &format!("{}..{tip}", repo.tip), &tip, cut) {
            if below.as_deref() == Some(repo.tip.as_str()) {
                repo.commits.extend(new);
                repo.tip = tip;
                return Ok(repo);
            }
        }
    }
    let age = format!("--max-age={}", cut as i64);
    let first = git(path, &["log", "--first-parent", &age, "--format=%H %P", &tip, "--"])?;
    let commits = match first.lines().rfind(|l| !l.trim().is_empty()) {
        None => Vec::new(),
        Some(oldest) => {
            let range = oldest.split_whitespace().nth(1).map_or_else(|| tip.clone(), |base| format!("{base}..{tip}"));
            brought(path, &range, &tip, cut)?.0
        }
    };
    Ok(Repo { path: path.to_path_buf(), tip, commits })
}

/// The file's document from what was read, keeping from `prev` what only memory knows.
fn judge(parts: &[Part], rows: &BTreeMap<String, std::sync::Arc<Map<String, Value>>>, repos: Option<&[&Repo]>, prev: &Value, now: f64) -> Vec<Value> {
    let row = |n: &u64| rows.get(&format!("task/{n}"));
    let ended = |n: &u64| row(n).is_some_and(|r| row_ended(r));
    let mut out = Vec::new();
    for p in parts {
        let was = prev["parts"].as_array().into_iter().flatten().find(|w| w["label"] == p.label.as_str()).unwrap_or(&Value::Null);
        let tasks: Vec<String> = p.tasks.iter().map(|n| format!("task/{n}")).collect();
        let open_pieces: Vec<&Piece> = p.pieces.iter().filter(|x| !x.ended && !x.tasks.first().is_some_and(&ended)).collect();
        let open = open_pieces.len();
        // The piece's own task may hold itself to a moment (`--after at:STAMP`) and name nothing else.
        let held_to_a_moment = |n: &u64| {
            row(n).is_some_and(|r| {
                let said = |k: &str| r.get(k).is_some_and(|v| !v.is_null() && v != "");
                let after = r.get("after").and_then(Value::as_array).filter(|a| !a.is_empty());
                !said("after_freed") && !said("waits_for") && after.is_some_and(|a| a.iter().all(|i| i.as_str().is_some_and(|i| i.starts_with("at:"))))
            })
        };
        let waiting = open_pieces.iter().find(|x| x.clock || x.tasks.first().is_some_and(&held_to_a_moment));
        let pieces = match &p.unread {
            Some(_) => json!({"all": Value::Null, "open": Value::Null, "since": was["pieces"]["since"].clone()}),
            None => {
                // The first good tick after an unread tick: carry the since from the unread tick, do not restart.
                // A fresh state (prev Null) has no since to carry, so it starts at now.
                let since = if (was["pieces"]["all"].is_null() && !was["pieces"]["since"].is_null()) || was["pieces"]["open"] == json!(open) {
                    was["pieces"]["since"].clone()
                } else {
                    json!(now as i64)
                };
                json!({"all": p.pieces.len(), "open": open, "since": since})
            }
        };
        // A landing names a task of the part, or the own task of one of its pieces.
        let ours: BTreeSet<u64> = p.tasks.iter().chain(p.pieces.iter().filter_map(|x| x.tasks.first())).copied().collect();
        let commits: Vec<&Landed> = repos.into_iter().flatten().flat_map(|r| &r.commits).filter(|c| c.tasks.iter().any(|t| ours.contains(t))).collect();
        let sum = |age: f64| {
            let in_it = commits.iter().filter(|c| c.at > now - age);
            let (n, added, removed) = in_it.fold((0, 0, 0), |(n, a, r), c| (n + 1, a + c.added, r + c.removed));
            repos.map(|_| json!({"commits": n, "added": added, "removed": removed}))
        };
        let newest = commits.iter().max_by(|a, b| a.at.total_cmp(&b.at).then_with(|| a.sha.cmp(&b.sha)));
        let known = was["last"].as_f64().filter(|_| was["tasks"] == json!(tasks));
        let (last, sha) = match newest {
            Some(c) if known.is_none_or(|k| c.at >= k) => (Some(c.at), json!(c.sha)),
            _ => (known, if known.is_some() { was["last_sha"].clone() } else { Value::Null }),
        };
        let done = p.unread.is_none() && !p.tasks.is_empty() && p.tasks.iter().all(&ended) && open == 0;
        let asked = p.tasks.iter().filter_map(|n| row(n)?.get("created")?.as_f64()).min_by(f64::total_cmp);
        let anchor = match (last, asked) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        let could_go_on = |n: &u64| !row(n).is_some_and(|r| {
            crate::actuator::standdown_rests_until(r, now, super::idleassigned::STANDDOWN_LIFT_S).is_some()
                || super::offer::is_waiting(r, now).is_some()
        });
        // The part's own tasks and the tasks its open pieces name: every one of the part is what the page shows.
        // A part with no open task at all is called still as before: nobody has a task on what is open there.
        let mut open = p.tasks.iter().chain(p.pieces.iter().filter(|x| !x.ended).flat_map(|x| &x.tasks)).filter(|n| !ended(n)).peekable();
        let working = open.peek().is_none() || open.any(|n| could_go_on(n));
        let stands = match () {
            () if done => None,
            () if p.tasks.is_empty() => Some("no task".to_owned()),
            () if p.keeper.is_none() => Some("no keeper".to_owned()),
            () if p.unread.is_some() => match last {
                Some(a) if now - a <= STILL_S => None,
                _ => was["stands"].as_str().filter(|s| *s != "waits for a clock").map(str::to_owned),
            },
            () if repos.is_some() && anchor.is_some_and(|a| now - a > STILL_S) && working => Some("no landing".to_owned()),
            () => waiting.map(|_| "waits for a clock".to_owned()),
        };
        let waits = waiting.filter(|_| stands.as_deref() == Some("waits for a clock")).map(|x| x.name.as_str());
        let stands_since = stands.as_deref().map(|kind| match anchor {
            Some(a) if kind == "no landing" => (a + STILL_S) as i64,
            _ => was["stands_since"].as_i64().filter(|_| was["stands"].as_str() == Some(kind) || was["stood"].as_str() == Some(kind)).unwrap_or(now as i64),
        });
        let sums = |age: f64| match &p.unread {
            Some(_) => Value::Null,
            None => sum(age).unwrap_or(Value::Null),
        };
        out.push(json!({"label": p.label, "title": p.title, "tasks": tasks, "keeper": p.keeper,
            "pieces": pieces, "why": p.unread,
            "h2": sums(STILL_S), "h24": sums(WINDOW_S), "last": last.map(|l| l as i64), "last_sha": sha,
            "stands": stands, "stands_since": stands_since, "waits": waits, "done": done}));
    }
    out
}

/// The last parts with nothing counted and no standstill: what the file says when the page or the record did not read.
fn unknown(prev: &Value) -> Vec<Value> {
    let mut parts = prev["parts"].as_array().cloned().unwrap_or_default();
    for p in &mut parts {
        // What stood, and since when, is remembered: a page caught mid-edit must not start a standstill over.
        if p["stands"].is_string() {
            p["stood"] = p["stands"].take();
        }
        for field in ["h2", "h24", "waits"] {
            p[field] = Value::Null;
        }
    }
    parts
}

/// The wake's key and words for one standing part.
fn wake(part: &Value, page: &str, lead: &str, now: f64) -> Option<(String, String)> {
    let kind = part["stands"].as_str()?;
    if kind != "no landing" && part["stands_since"].as_f64().is_none_or(|since| now - since < STILL_S) {
        return None;
    }
    let label = part["label"].as_str().unwrap_or("");
    let slug = |s: &str| s.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect::<Vec<_>>().join("-");
    // A landing ends "no landing", so its sha tells one such standstill from the next. The other kinds go on through
    // landings and are told apart by when they began.
    let turn = match kind {
        "no landing" => part["last_sha"].as_str().unwrap_or("0").to_owned(),
        _ => part["stands_since"].to_string(),
    };
    let key = format!("bones/plan-stands/{page}/{}@{}@{turn}", slug(label), slug(kind));
    let tasks: Vec<&str> = part["tasks"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    let tasks = tasks.join(", ");
    let keeper = part["keeper"].as_str().unwrap_or("");
    let name = format!("Part {label} ({})", part["title"].as_str().unwrap_or(""));
    let zone = fleetd_infra::time::Zone::local();
    let at = |t: i64| format!("{} {}", zone.day_clock(t, zone.date_at(now as i64)), zone.abbr_at(t));
    let what = match kind {
        "no task" => format!("{name} of the plan names no task. Give it one in the plan's table, or say there that it is dropped."),
        "no keeper" => format!("{name} of the plan has no keeper ({tasks}). Give it to somebody and name them in the plan's table."),
        "waits for a clock" => format!(
            "{name} of the plan waits only for a clock: \"{}\" names a time and no condition ({tasks}, keeper {keeper}). \
             Ask the keeper why it does not go now.",
            part["waits"].as_str().unwrap_or("")
        ),
        _ => {
            let since = part["stands_since"].as_i64().map_or_else(|| "?".into(), |t| at(t - STILL_S as i64));
            format!(
                "{name} of the plan stands still: no landing names its tasks since {since} ({tasks}, keeper {keeper}). \
                 Ask the keeper what stops it, or give it to somebody else."
            )
        }
    };
    Some((key, format!("[ACT] @{lead} {what}")))
}

/// One look: read, ask the lead, write `<root>/plan-parts.json`, wake the lead of each new standstill.
fn pass(root: &Path, k: &Knobs, binds: &Binds, held: &mut BTreeMap<String, Repo>, companions: &mut BTreeMap<u64, String>, told: &mut BTreeSet<String>, now: f64) -> Result<bool, String> {
    let file = root.join("plan-parts.json");
    // An unreadable or torn file is an empty memory.
    let prev: Value = fleetd_infra::fs::read_regular(&file).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or(Value::Null);
    let page = k.page.file_name().and_then(|n| n.to_str()).unwrap_or("plan").to_owned();

    let (mut repos_read, mut why_repo) = (Vec::new(), None::<String>);
    let mut said = Vec::new();
    for (name, path) in &k.repos {
        match read_repo(path, held.remove(name), now) {
            Ok(repo) => {
                said.push(json!({"name": name, "tip": repo.tip, "why": null}));
                held.insert(name.clone(), repo);
                repos_read.push(name);
            }
            Err(why) => {
                said.push(json!({"name": name, "tip": null, "why": why}));
                why_repo.get_or_insert(format!("repository {name} did not read: {why}"));
            }
        }
    }
    if k.repos.is_empty() {
        why_repo = Some(format!("{REPOS_KEY} names no repository"));
    }
    let repos: Vec<&Repo> = repos_read.iter().filter_map(|n| held.get(*n)).collect();

    let read = read_parts(k, companions)
        .and_then(|(parts, unread)| Ok((parts, (binds.rows)().map_err(|e| format!("the task rows did not read: {e}"))?, unread)));
    let (parts, why) = match &read {
        Ok((parts, rows, unread)) => {
            let judged = judge(parts, rows, why_repo.is_none().then_some(&repos[..]), &prev, now);
            let sibling = (!unread.is_empty()).then(|| unread.join("; "));
            let why = match (why_repo.as_ref(), sibling) {
                (Some(r), Some(s)) => Some(format!("{r}; {s}")),
                (Some(r), None) => Some(r.clone()),
                (None, Some(s)) => Some(s),
                (None, None) => None,
            };
            (judged, why)
        }
        Err(why) => (unknown(&prev), Some(why.clone())),
    };

    let standing: Vec<&Value> = parts.iter().filter(|p| p["stands"].is_string()).collect();
    let (mut sent, mut failed, mut nobody) = (false, Vec::new(), None::<String>);
    let lead = match (binds.lead)(&k.project) {
        Ok(lead) if !lead.trim().is_empty() => Some(lead),
        Ok(_) => {
            nobody = Some(format!("nobody is woken: {} names no lead", k.project));
            None
        }
        Err(e) => {
            nobody = Some(format!("{}: the lead did not read ({e})", k.project));
            None
        }
    };
    if let Some(lead) = lead.as_deref().filter(|_| !standing.is_empty()) {
        for (key, text) in standing.iter().filter_map(|p| wake(p, &page, lead, now)) {
            if told.contains(&key) {
                continue;
            }
            match tell_once(&binds.tell, told, lead, &text, key, &k.project) {
                Ok(key) => sent |= key.is_some(),
                Err(why) => failed.push(why),
            }
        }
    }
    if let Err(why) = read {
        failed.push(why);
    }
    if !standing.is_empty() {
        failed.extend(nobody.clone());
    }
    let why = why.or(nobody);
    let doc = json!({"schema": "plan-parts/1", "at": now as i64, "page": page, "why": why, "repos": said, "parts": parts});
    let mut same = prev.clone();
    if same.is_object() {
        same["at"] = json!(now as i64);
    }
    let changed = same != doc;
    if changed || prev["at"].as_f64().is_none_or(|at| now - at >= LOOK_S) {
        let mode = fleetd_infra::fs::ReplaceOptions { mode: 0o600 };
        if let Err(e) = fleetd_infra::fs::replace_atomic(&file, format!("{doc}\n").as_bytes(), mode) {
            failed.push(format!("{}: {e}", file.display()));
        }
    }
    if failed.is_empty() { Ok(changed || sent) } else { Err(failed.join("; ")) }
}

/// Mount the tick.
pub fn mount(bones: &Bones, binds: Binds) -> Result<(), String> {
    let mut held = BTreeMap::new();
    let mut companions = BTreeMap::new();
    mount_row_watch(
        bones,
        TICK,
        "the plan page tasks.plan_page names is read with its repositories and task rows into plan-parts.json, and each part that stands still pages its project's lead once",
        LOOK_S,
        move |root, now, told| {
            let outcome = match knobs(&values_arc(root)) {
                Ok(None) => Outcome::Unchanged,
                Ok(Some(k)) => match pass(root, &k, &binds, &mut held, &mut companions, told, now) {
                    Ok(true) => Outcome::Changed,
                    Ok(false) => Outcome::Unchanged,
                    Err(why) => Outcome::Failed(why),
                },
                Err(why) => Outcome::Failed(why),
            };
            (LOOK_S, outcome)
        },
    )
}

#[cfg(test)]
mod tests {
    use super::super::watch_test_support::{lead, lead_answering, sink, Said};
    use super::*;
    use std::process::Command;
    use std::sync::Arc;

    const PAGE: &str = "# The plan
| part | task | keeper | hands |
| --- | --- | --- | --- |
| A, B: the first two | 5001 | keeper-one | x |
| D: the front | task/5004 | keeper-two | x |
| H: what goes | 5008 | none | x |
| I: not yet asked for | ? | - | x |
## Pieces
| part | piece, as a person sees it | task or lane | who | state: begun | lines |
| --- | --- | --- | --- | --- | --- |
| B2 | a thing | task/5002 B1 (task/7777, 44:99) | a | begun; ON later | +1 |
| A/B | a second | 5003, lane/box-1230 | a | ON 10 PM | +1 |
| D | a third | lane/page-1230 | a | on main, not seen | +1 |
| D | broken row |
### H, what goes (task/5008)
| slice | what | when | who | state | lines out |
| --- | --- | --- | --- | --- | --- |
| A | old workers | tonight | a | GONE | 5 |
| A2 | old pairing | tonight | a | built | 5 |
";

    fn piece(name: &str, ended: bool, tasks: &[u64]) -> Piece {
        Piece { name: name.into(), ended, clock: false, tasks: tasks.to_vec() }
    }

    #[test]
    fn a_piece_that_names_only_a_time_waits_for_a_clock() {
        for cell in ["Saturday 6 AM", "Thursday after 6:20 AM", "Sat 6AM PT", "from 12-31 at 09:00"] {
            assert!(waits_for_a_clock(cell), "{cell}");
        }
        for cell in ["Saturday 6 AM, one day on the new rooms", "the moment the last caller moved", "seen for 24 h", "tonight", "tonight, by 4 AM", "until Friday", "before 6 AM", "from tonight", "built", "6", ""] {
            assert!(!waits_for_a_clock(cell), "{cell}");
        }
        let now = 1_800_000_000.0;
        let mut w = World::new("clock", now);
        land(&w.k.repos[0].1.clone(), "a", "task/5001", now - 60.0);
        let page = |when: &str| {
            format!("| part | task | keeper |\n| --- | --- | --- |\n| H: what goes | 5001 | keeper-one |\n### H, what goes\n| slice | what | when | state |\n| --- | --- | --- | --- |\n| B | old engine | {when} | built |\n")
        };
        let (tell, said) = sink();
        let (mut held, mut told) = (BTreeMap::new(), BTreeSet::new());
        std::fs::write(&w.k.page, page("the moment the last caller moved")).unwrap();
        let doc = w.look(&mut held, &mut told, &tell, now);
        assert_eq!(doc["parts"][0]["stands"], Value::Null, "{doc}");
        std::fs::write(&w.k.page, page("Saturday 6 AM")).unwrap();
        let doc = w.look(&mut held, &mut told, &tell, now);
        assert_eq!((&doc["parts"][0]["stands"], &doc["parts"][0]["waits"]), (&json!("waits for a clock"), &json!("old engine")), "{doc}");
        assert_eq!(count(&said), 0, "red on the page at once, the lead only after 2 hours");
        land(&w.k.repos[0].1.clone(), "b", "task/5001", now + STILL_S);
        w.look(&mut held, &mut told, &tell, now + STILL_S + 1.0);
        assert_eq!(count(&said), 1, "{:?}", said.lock().unwrap());
        // Neither another landing nor a page caught mid-edit makes it a new standstill.
        land(&w.k.repos[0].1.clone(), "c", "task/5001", now + STILL_S + 60.0);
        w.look(&mut held, &mut told, &tell, now + STILL_S + 90.0);
        std::fs::write(&w.k.page, "").unwrap();
        w.look(&mut held, &mut told, &tell, now + STILL_S + 120.0);
        std::fs::write(&w.k.page, page("Saturday 6 AM")).unwrap();
        w.look(&mut BTreeMap::new(), &mut BTreeSet::new(), &tell, now + STILL_S + 150.0);
        let said = said.lock().unwrap();
        assert!(said.iter().all(|s| s.2 == said[0].2), "{said:?}");
    }

    #[test]
    fn the_page_reads_into_parts_with_their_pieces() {
        let (parts, skipped) = parse(PAGE);
        assert_eq!(skipped, 1);
        assert_eq!(parts.iter().map(|p| p.label.as_str()).collect::<Vec<_>>(), ["A, B", "D", "H", "I"]);
        assert_eq!((parts[0].title.as_str(), &parts[0].tasks, parts[0].keeper.as_deref()), ("the first two", &vec![5001], Some("keeper-one")));
        assert_eq!(parts[0].pieces, [piece("a thing", false, &[5002, 7777]), piece("a second", true, &[5003])]);
        assert_eq!(parts[1].pieces, [piece("a third", false, &[])]);
        assert_eq!(parts[2].pieces.iter().map(|p| p.ended).collect::<Vec<_>>(), [true, false]);
        assert_eq!((&parts[3].tasks, &parts[3].keeper), (&vec![], &None));
    }

    #[test]
    fn on_with_a_clock_written_with_colon_or_dash_still_closes() {
        let page = "| part | task | keeper |\n| --- | --- | --- |\n| A: a | 5001 | keeper-one |\n## Pieces\n| part | piece, as a person sees it | task or lane | who | state | lines |\n| --- | --- | --- | --- | --- | --- |\n| A | a | 5001 | a | ON 6:20 AM | +1 |\n| A | b | 5001 | a | ON 12-31 at 09:00 | +1 |\n| A | c | 5001 | a | ON 12:34 AM, seen by fleet-demoqc-expert on the live site, phone and desk | +1 |\n| A | d | 5001 | a | **ON** 12:38 AM PT, seen by a helper of demoqb-expert-claude | +1 |\n";
        let (parts, _) = parse(page);
        assert_eq!(parts[0].pieces.iter().map(|p| p.ended).collect::<Vec<_>>(), [true, true, true, true]);
    }

    #[test]
    fn landed_slices_wait_for_deploy_and_seen_pieces_close() {
        let page = PAGE.replace("a | GONE | 5", "a | ON MAIN b87ca9b36493 | 5")
            .replace("a | built | 5", "a | GONE | 5")
            .replace("on main, not seen | +1", "on main, not seen | +1\n| D | voice | lane/voice-1230 | a | on main 43ffe65911ef; ON, seen 12:15 AM | +1\n| D | browser | lane/browser-1230 | a | ON with the next deploy | +1");
        let (parts, _) = parse(&page);
        assert_eq!(parts[1].pieces.iter().map(|p| p.ended).collect::<Vec<_>>(), [false, true, false]);
        assert_eq!(parts[2].pieces.iter().map(|p| p.ended).collect::<Vec<_>>(), [false, true]);
    }

    fn run(dir: &Path, at: f64, args: &[&str]) {
        let date = format!("@{} +0000", at as i64);
        let ok = Command::new("git")
            .current_dir(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
            .args(args)
            .env("GIT_AUTHOR_DATE", &date)
            .env("GIT_COMMITTER_DATE", &date)
            .output()
            .unwrap();
        assert!(ok.status.success(), "{args:?}: {}", String::from_utf8_lossy(&ok.stderr));
    }

    /// One landing at `landed`: a merge of a two-line commit written a day before it.
    fn land(dir: &Path, file: &str, task: &str, landed: f64) {
        run(dir, landed, &["checkout", "-q", "-b", file]);
        std::fs::write(dir.join(file), "one\ntwo\n").unwrap();
        run(dir, landed, &["add", file]);
        run(dir, landed - 2.0 * WINDOW_S, &["commit", "-qm", &format!("feat: {file} ({task})")]);
        run(dir, landed, &["checkout", "-q", "main"]);
        run(dir, landed, &["merge", "-q", "--no-ff", "-m", "land", file]);
        run(dir, landed, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    }

    fn row(n: u64, created: f64) -> (String, Arc<Map<String, Value>>) {
        let Value::Object(m) = json!({"state": "active", "created": created}) else { unreachable!() };
        (format!("task/{n}"), Arc::new(m))
    }

    fn row_held(n: u64, created: f64, standdown: Value, waits_for: Value, due: Value) -> (String, Arc<Map<String, Value>>) {
        let Value::Object(mut m) = json!({"state": "active", "created": created}) else { unreachable!() };
        for (k, v) in [("standdown", standdown), ("waits_for", waits_for), ("due", due)] {
            if !v.is_null() {
                m.insert(k.into(), v);
            }
        }
        (format!("task/{n}"), Arc::new(m))
    }

    struct World {
        root: PathBuf,
        k: Knobs,
        rows: Rows,
        companions: BTreeMap<u64, String>,
    }

    impl Drop for World {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    impl World {
        fn new(tag: &str, now: f64) -> Self {
            let root = std::env::temp_dir().join(format!("planstand-{tag}-{}", std::process::id()));
            let repo = root.join("repo");
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(&repo).unwrap();
            run(&repo, now, &["init", "-q", "-b", "main"]);
            run(&repo, now - 3.0 * WINDOW_S, &["commit", "-q", "--allow-empty", "-m", "start"]);
            run(&repo, now, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
            let page = root.join("plan.md");
            std::fs::write(&page, "| part | task | keeper |\n| --- | --- | --- |\n| E: teams | 5001 | keeper-one |\n").unwrap();
            let rows: Arc<BTreeMap<_, _>> = Arc::new([row(5001, now - WINDOW_S)].into_iter().collect());
            let k = Knobs { project: "proj-a".into(), page, repos: vec![("one".into(), repo)] };
            World { root, k, rows: Arc::new(move || Ok(Arc::clone(&rows))), companions: BTreeMap::new() }
        }

        fn with_rows(tag: &str, now: f64, rows: Vec<(String, Arc<Map<String, Value>>)>) -> Self {
            let mut w = Self::new(tag, now);
            let map: Arc<BTreeMap<_, _>> = Arc::new(rows.into_iter().collect());
            w.rows = Arc::new(move || Ok(Arc::clone(&map)));
            w
        }

        fn look(&mut self, held: &mut BTreeMap<String, Repo>, told: &mut BTreeSet<String>, tell: &Tell, now: f64) -> Value {
            self.look_with(&lead(), held, told, tell, now)
        }

        fn look_with(&mut self, lead: &LeadOf, held: &mut BTreeMap<String, Repo>, told: &mut BTreeSet<String>, tell: &Tell, now: f64) -> Value {
            let binds = Binds { rows: Arc::clone(&self.rows), lead: Arc::clone(lead), tell: Arc::clone(tell) };
            let _ = pass(&self.root, &self.k, &binds, held, &mut self.companions, told, now);
            serde_json::from_slice(&std::fs::read(self.root.join("plan-parts.json")).unwrap()).unwrap()
        }
    }

    fn count(said: &Said) -> usize {
        said.lock().unwrap().len()
    }

    #[test]
    fn one_standstill_is_one_row_across_looks_a_restart_and_the_window() {
        let now = 1_800_000_000.0;
        let mut w = World::new("one", now);
        let repo = w.k.repos[0].1.clone();
        land(&repo, "a", "task/5001", now - 3.0 * 3600.0);
        land(&repo, "b", "task/50011", now - 60.0);
        let (tell, said) = sink();
        let (mut held, mut told) = (BTreeMap::new(), BTreeSet::new());
        let doc = w.look(&mut held, &mut told, &tell, now);
        let part = &doc["parts"][0];
        assert_eq!(part["stands"], "no landing", "{doc}");
        assert_eq!(part["h2"], json!({"commits": 0, "added": 0, "removed": 0}));
        assert_eq!(part["h24"], json!({"commits": 1, "added": 2, "removed": 0}));
        assert_eq!(part["last"], (now - 3.0 * 3600.0) as i64);
        w.look(&mut held, &mut told, &tell, now + 300.0);
        assert_eq!(count(&said), 1, "{:?}", said.lock().unwrap());
        let (who, text, key) = said.lock().unwrap()[0].clone();
        assert_eq!(who, "proj-a-lead");
        assert!(text.starts_with("[ACT] @proj-a-lead Part E (teams) of the plan stands still"), "{text}");
        assert!(key.starts_with("bones/plan-stands/plan.md/E@no-landing@"), "{key}");
        // A restart, and after it the landing falls out of the window: the same key, which the chat already holds.
        let kept = key.clone();
        let reused: Tell = Arc::new(move |_, _, k| {
            assert_eq!(k, kept);
            Err(format!("{} again", fleetd_bones::bnw::REUSED))
        });
        let (mut held, mut told) = (BTreeMap::new(), BTreeSet::new());
        w.look(&mut held, &mut told, &reused, now + 600.0);
        let doc = w.look(&mut BTreeMap::new(), &mut BTreeSet::new(), &reused, now + 2.0 * WINDOW_S);
        assert_eq!((doc["parts"][0]["h24"]["commits"].as_u64(), &doc["parts"][0]["stands"]), (Some(0), &json!("no landing")));
        // A new landing, then a new standstill: one more.
        let later = now + 2.0 * WINDOW_S;
        land(&repo, "c", "task/5001", later);
        let doc = w.look(&mut held, &mut told, &tell, later + 60.0);
        assert_eq!(doc["parts"][0]["stands"], Value::Null, "{doc}");
        land(&repo, "d", "task/9", later + 120.0);
        w.look(&mut held, &mut told, &tell, later + 3.0 * 3600.0);
        assert_eq!(count(&said), 2, "{:?}", said.lock().unwrap());
        assert_ne!(said.lock().unwrap()[1].2, key);
    }

    #[test]
    fn a_project_nobody_can_be_woken_says_so_in_the_files_why() {
        let now = 1_800_000_000.0;
        let mut w = World::new("nolead", now);
        let (tell, said) = sink();
        // A lead that answers Err: the file's why names it, and the parts keep their counts and stands.
        let doc = w.look_with(&lead_answering(Err("the team did not read")), &mut BTreeMap::new(), &mut BTreeSet::new(), &tell, now);
        assert!(doc["why"].as_str().unwrap().contains("the team did not read"), "{doc}");
        assert_eq!(doc["parts"][0]["stands"], "no landing", "{doc}");
        assert!(doc["parts"][0]["h2"].is_object() && doc["parts"][0]["h24"].is_object(), "{doc}");
        assert_eq!(count(&said), 0);
        // A project that names no lead: the file says so in words, and nobody is sent.
        let doc = w.look_with(&lead_answering(Ok("")), &mut BTreeMap::new(), &mut BTreeSet::new(), &tell, now);
        assert_eq!(doc["why"], json!("nobody is woken: proj-a names no lead"), "{doc}");
        assert_eq!(count(&said), 0);
    }

    #[test]
    fn what_does_not_read_is_unknown_and_wakes_nobody() {
        let now = 1_800_000_000.0;
        let mut w = World::new("unknown", now);
        w.k.repos.push(("two".into(), w.root.join("absent")));
        let (tell, said) = sink();
        let doc = w.look(&mut BTreeMap::new(), &mut BTreeSet::new(), &tell, now);
        assert_eq!((&doc["parts"][0]["h2"], &doc["parts"][0]["h24"], &doc["parts"][0]["stands"]), (&Value::Null, &Value::Null, &Value::Null), "{doc}");
        assert!(doc["why"].as_str().unwrap().contains("two") && doc["repos"][1]["why"].is_string(), "{doc}");
        w.k.repos.pop();
        std::fs::remove_file(&w.k.page).unwrap();
        let doc = w.look(&mut BTreeMap::new(), &mut BTreeSet::new(), &tell, now);
        assert!(doc["why"].as_str().unwrap().starts_with("the page did not read"), "{doc}");
        assert_eq!((doc["parts"].as_array().map(Vec::len), &doc["parts"][0]["h2"]), (Some(1), &Value::Null));
        assert_eq!(count(&said), 0);
    }

    #[test]
    fn a_part_whose_every_open_task_rests_or_waits_is_not_called_still() {
        let now = 1_800_000_000.0;
        let (tell, said) = sink();
        let repo_row = |w: &World| w.k.repos[0].1.clone();
        // A part whose one open task rests until a time ahead: nothing landed for hours, and no wake.
        let mut w = World::with_rows("rests", now, vec![row_held(5001, now - WINDOW_S, json!({"reason": "waiting on the owner", "until": now + 3.0 * 86400.0}), Value::Null, Value::Null)]);
        land(&repo_row(&w), "a", "task/5001", now - 6.0 * 3600.0);
        let doc = w.look(&mut BTreeMap::new(), &mut BTreeSet::new(), &tell, now);
        assert_eq!(doc["parts"][0]["stands"], Value::Null, "{doc}");
        assert_eq!(count(&said), 0, "{:?}", said.lock().unwrap());
        // A part whose one open task waits for a named row until a due still ahead: not called still.
        let mut w = World::with_rows("waits", now, vec![row_held(5001, now - WINDOW_S, Value::Null, json!("task/6002 the release"), json!(now + 86400.0))]);
        land(&repo_row(&w), "a", "task/5001", now - 6.0 * 3600.0);
        let doc = w.look(&mut BTreeMap::new(), &mut BTreeSet::new(), &tell, now);
        assert_eq!(doc["parts"][0]["stands"], Value::Null, "{doc}");
        assert_eq!(count(&said), 0, "{:?}", said.lock().unwrap());
        // One open task that could go on is enough for the call as today, beside the resting one.
        let mut w = World::with_rows("mixed", now, vec![
            row_held(5001, now - WINDOW_S, json!({"reason": "waiting on the owner", "until": now + 3.0 * 86400.0}), Value::Null, Value::Null),
            row(5002, now - WINDOW_S),
        ]);
        std::fs::write(&w.k.page, "| part | task | keeper |\n| --- | --- | --- |\n| E: teams | 5001, 5002 | keeper-one |\n").unwrap();
        land(&repo_row(&w), "a", "task/5001", now - 6.0 * 3600.0);
        land(&repo_row(&w), "b", "task/5002", now - 6.0 * 3600.0);
        let doc = w.look(&mut BTreeMap::new(), &mut BTreeSet::new(), &tell, now);
        assert_eq!(doc["parts"][0]["stands"], "no landing", "{doc}");
        // A clock that has run out counts as one that could go on: its rest no longer silences the part.
        let mut w = World::with_rows("passed", now, vec![row_held(5001, now - WINDOW_S, json!({"reason": "waiting on the owner", "until": now - 60.0}), Value::Null, Value::Null)]);
        land(&repo_row(&w), "a", "task/5001", now - 6.0 * 3600.0);
        let doc = w.look(&mut BTreeMap::new(), &mut BTreeSet::new(), &tell, now);
        assert_eq!(doc["parts"][0]["stands"], "no landing", "{doc}");
        // A wait whose due has come is no wait either: the part is called as today.
        let mut w = World::with_rows("due-passed", now, vec![row_held(5001, now - WINDOW_S, Value::Null, json!("task/6002 the release"), json!(now - 60.0))]);
        land(&repo_row(&w), "a", "task/5001", now - 6.0 * 3600.0);
        let doc = w.look(&mut BTreeMap::new(), &mut BTreeSet::new(), &tell, now);
        assert_eq!(doc["parts"][0]["stands"], "no landing", "{doc}");
    }

    #[test]
    fn the_referenced_function_table_fills_part_i() {
        let now = 1_800_000_000.0;
        let mut w = World::new("plan-part-i", now);
        land(&w.k.repos[0].1, "a", "task/5001", now - 60.0);
        std::fs::write(&w.k.page, "| part | task | keeper | hands | new lines |\n| --- | --- | --- | --- | --- |\n| I: one home (page 67, one line per function) | 5001 | keeper-one | x | 0 |\n").unwrap();
        let sibling = w.k.page.with_file_name("67-one-table.md");
        std::fs::write(&sibling, "| # | Function | Best today | How the other gets it | What disagrees today | Who | Lines out | State |\n| --- | --- | --- | --- | --- | --- | --- | --- |\n| 1 | Shared name | Fleet | read | none | worker 5001 | 0 | on main, not live |\n| 2 | Shared answer | Fleet | read | none | FREE | 0 | open |\n").unwrap();
        let (tell, _said) = sink();
        let (mut held, mut told) = (BTreeMap::new(), BTreeSet::new());
        let doc = w.look(&mut held, &mut told, &tell, now);
        assert_eq!(doc["parts"][0]["pieces"]["all"], 2, "{doc}");
        assert_eq!(doc["parts"][0]["pieces"]["open"], 2, "{doc}");
        // The sibling goes away: its name is said in the file's why, and the counts are UNKNOWN, never zero.
        std::fs::remove_file(sibling).unwrap();
        let after = w.look(&mut held, &mut told, &tell, now + 300.0);
        assert!(after["why"].as_str().unwrap().contains("67-one-table.md"), "{after}");
        assert_eq!(after["parts"][0]["pieces"]["all"], Value::Null, "{after}");
        assert_eq!(after["parts"][0]["pieces"]["open"], Value::Null, "{after}");
    }
}
