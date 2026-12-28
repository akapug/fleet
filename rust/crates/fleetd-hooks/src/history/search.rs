//! One search for a brief: three questions to cv's index, then the closest briefs read whole.
//!
//! cv ranks whole transcripts, where any long session holds every word. What tells is the older brief: its words
//! are weighed by how rare they are in briefs ([`TABLE`]) and the two briefs compared as a whole.
//!
//! What is told is what the closest session found, in its own last words. Its address alone was opened by 2 of 26.
use fleetd_infra::cv::{cv_here, CvOff};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{BufRead, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use serde_json::Value;

const TABLE: &str = include_str!("words.txt");
/// A word the table does not list, per thousand briefs.
const RARE: f64 = 5.0;
/// The most a name of a seat or a person weighs: every brief holds some.
const NAME_WEIGHT: f64 = 1.6;
const BRIEF_CHARS: usize = 4000;
const HITS: &str = "80";
/// The closest candidates by their first line, whose briefs are then read.
const READ: usize = 14;
const TOLD: usize = 3;
const NOTE_CHARS: usize = 890;
const LINES: usize = 5;
const LINE_CHARS: usize = 230;
/// The least a line's words weigh in common with the ask for the session to be about it, and the same for one task row.
const ON_SUBJECT: f64 = 12.0;
const ON_SUBJECT_SAME_ROW: f64 = 5.0;
/// The same for a session with one such line and no more.
const ON_SUBJECT_ALONE: f64 = 20.0;
/// `agent-` and eight digits: what `cv show` takes.
pub(super) const SHORT_ID: usize = 14;
const CV_TIMEOUT: Duration = Duration::from_secs(10);
const CV_MAX_BYTES: usize = 4 * 1024 * 1024;
const TRANSCRIPT_MAX_BYTES: usize = 64 * 1024 * 1024;
const HEAD_BYTES: u64 = 512 * 1024;
const ZST_HEAD_INITIAL_BYTES: u64 = 32 * 1024;
const TAIL_INITIAL_BYTES: u64 = 64 * 1024;
const TAIL_BYTES: u64 = 512 * 1024;
/// A last answer shorter than this is "done" or a late notice; the report stands before it.
const REPORT_CHARS: usize = 200;

pub(super) struct Ask {
    text: String,
    cwd: String,
}

impl Ask {
    pub(super) fn text(&self) -> &str {
        &self.text
    }
    pub(super) fn brief(text: &str, cwd: String) -> Self {
        Self { text: text.chars().take(BRIEF_CHARS).collect(), cwd }
    }
}

pub(super) struct Session {
    pub(super) id: String,
    day: String,
    seat: String,
    asked: String,
    /// What it found on this subject, from its last answer.
    pub(super) found: Vec<String>,
    score: f64,
}

#[derive(Default)]
pub(super) struct Got {
    pub(super) sessions: Vec<Session>,
    pub(super) words: Vec<String>,
    pub(super) fault: Option<String>,
}

/// Where this host keeps what a search reads.
pub(super) struct Place {
    /// The program to ask, the fault of a set path that does not run, or why there is no cv here.
    pub(super) cv: Result<Result<String, String>, CvOff>,
    homes: Vec<PathBuf>,
    projects: Vec<PathBuf>,
    /// An old project name and the one that took over its work.
    renamed: Vec<(String, String)>,
    names: BTreeSet<String>,
    least: f64,
}

fn list(value: Option<&Value>) -> Vec<String> {
    value.and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect()
}

fn json_file(path: &Path) -> Value {
    // fail-open-allow: the file only sharpens a search; without it the search is wider or silent
    std::fs::read(path).ok().and_then(|raw| serde_json::from_slice(&raw).ok()).unwrap_or(Value::Null)
}

impl Place {
    pub(super) fn new<'a>(global: &Path, setting: impl Fn(&str) -> Option<&'a Value>) -> Self {
        let register = fleetd_seats::record::Register::new(global.join("fleetd-front/seats"), global.join("seats"));
        let seats = register.names().unwrap_or_default().into_iter();
        let mut names: BTreeSet<String> = seats.flat_map(|s| words(&s)).map(|w| stem(&w).to_owned()).collect();
        // This host's private names: read to weigh them less, never told.
        strings(&json_file(&global.join("local-names.json")), &mut |s| names.extend(words(s).iter().map(|w| stem(w).to_owned())));
        let mut projects = Vec::new();
        if let Some(rows) = json_file(&global.join("registry.json")).get("projects").and_then(Value::as_object) {
            projects.extend(rows.values().filter_map(|p| p.get("path").unwrap_or(p).as_str()).map(PathBuf::from));
        }
        /// Historical project rename mappings (`old=new`) applied during start-history search.
        const START_HISTORY_RENAMED: [&str; 2] = ["helm=fleet", "fabric=fleet"];
        /// Minimum match score for a start-history hit.
        const START_HISTORY_MATCH: f64 = 0.2;
        Self {
            cv: cv_here(setting("sessions.cv_exe").and_then(Value::as_str).unwrap_or_default()),
            homes: fleetd_seats::home::config_homes(&list(setting("door.hook_homes")), global.parent().unwrap_or(global)),
            projects,
            renamed: START_HISTORY_RENAMED.iter().filter_map(|r| r.split_once('=')).map(|(a, b)| (a.to_owned(), b.to_owned())).collect(),
            names,
            least: START_HISTORY_MATCH,
        }
    }

    /// The project a path lies in, by the first word of the first folder that is not itself a folder of projects:
    /// `/src/shop-wt/lane-3` and `/src/shop` are both `shop`. None outside every folder of projects.
    fn project(&self, path: &str) -> Option<String> {
        let mut at = PathBuf::from("/");
        for part in path.split('/').filter(|p| !p.is_empty()) {
            let beside_projects = self.projects.iter().any(|p| p.parent() == Some(at.as_path()));
            at.push(part);
            if part.starts_with('.') {
                return None;
            }
            let holds_projects = !part.contains("-wt") && !part.contains("worktrees") && self.projects.iter().any(|p| p != &at && p.starts_with(&at));
            if beside_projects && !holds_projects {
                let name = part.split('-').next().unwrap_or(part);
                return Some(self.renamed.iter().find(|(old, _)| old == name).map_or(name, |(_, new)| new).to_owned());
            }
        }
        None
    }

    fn projects_of(&self, cwd: &str, text: &str) -> BTreeSet<String> {
        std::iter::once(cwd).chain(paths(text).filter(|w| w.starts_with('/'))).filter_map(|p| self.project(p)).collect()
    }

    /// The one project that holds what a brief's `changes:` names, a path from the top of its repository.
    fn project_changed(&self, text: &str) -> BTreeSet<String> {
        let said = text.lines().filter_map(|l| l.split_once("changes:")).map(|(_, rest)| rest.split('|').next().unwrap_or(rest));
        let named: Vec<&str> = said.flat_map(paths).map(|p| p.trim_matches(['.', '/'])).filter(|p| p.contains('/') && !p.contains("..") && !p.contains('*')).take(4).collect();
        let holds = |at: &&PathBuf| named.iter().any(|n| at.join(n).exists());
        let found: BTreeSet<String> = self.projects.iter().filter(holds).filter_map(|p| self.project(p.to_str()?)).collect();
        if found.len() == 1 { found } else { BTreeSet::new() }
    }

    fn weigh(&self, concept: &str) -> f64 {
        let often = table().often.get(concept).copied().unwrap_or(RARE);
        let weight = (1000.0 / often).ln();
        if self.names.contains(concept) { weight.min(NAME_WEIGHT) } else { weight }
    }

    /// The transcript of a helper's session, plain or packed. cv's index does not say where it lies.
    fn transcript(&self, parent: &str, id: &str) -> Option<PathBuf> {
        let folders = self.homes.iter().filter_map(|h| std::fs::read_dir(h.join("projects")).ok()).flatten().flatten();
        folders.map(|f| f.path().join(parent).join("subagents")).find_map(|dir| {
            [format!("{id}.jsonl"), format!("{id}.jsonl.zst")].into_iter().map(|n| dir.join(n)).find(|p| p.is_file())
        })
    }
}

fn paths(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| c.is_whitespace() || "`'\"(),;:|<>=".contains(c))
}

fn strings(value: &Value, take: &mut impl FnMut(&str)) {
    match value {
        Value::String(s) => take(s),
        Value::Array(items) => items.iter().for_each(|v| strings(v, take)),
        Value::Object(map) => map.iter().for_each(|(k, v)| {
            take(k);
            strings(v, take);
        }),
        _ => {}
    }
}

// ---- words -----------------------------------------------------------------------------------------------------------

struct Table {
    /// A word's stem and in how many of a thousand briefs it stands.
    often: HashMap<&'static str, f64>,
    /// A word's stem and the words that say the same.
    same: HashMap<&'static str, Vec<&'static str>>,
}

fn table() -> &'static Table {
    static ONCE: OnceLock<Table> = OnceLock::new();
    ONCE.get_or_init(|| {
        let mut table = Table { often: HashMap::new(), same: HashMap::new() };
        for line in TABLE.lines().filter(|l| !l.starts_with('#')) {
            let Some((head, rest)) = line.split_once(' ') else { continue };
            let group: Vec<&'static str> = rest.split(' ').collect();
            match head.parse::<f64>() {
                Ok(often) => table.often.extend(group.into_iter().map(|w| (w, often))),
                Err(_) => table.same.extend(group.iter().map(|w| (stem(w), group.clone()))),
            }
        }
        table
    })
}

fn stem(word: &str) -> &str {
    ["ations", "ation", "ingly", "ings", "ing", "ies", "ers", "ed", "es", "er", "ly", "s"].iter().filter_map(|end| word.strip_suffix(end)).find(|w| w.len() >= 4).unwrap_or(word)
}

/// The word's stem, or the one its group goes by.
fn concept(word: &str) -> String {
    let stem = stem(word);
    table().same.get(stem).map_or(stem, |group| self::stem(group[0])).to_owned()
}

fn is_sha(word: &str) -> bool {
    word.len() >= 7 && word.bytes().all(|b| b.is_ascii_hexdigit()) && word.bytes().any(|b| b.is_ascii_digit())
}

/// Lower-case words of three letters and more; no paths, addresses, shas or job ids.
fn words(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for token in text.split_whitespace() {
        let bare = token.trim_start_matches(|c: char| c.is_ascii_punctuation() && c != '/' && c != '~');
        if bare.starts_with(['/', '~']) || bare.contains("://") || bare.starts_with("job_") {
            continue;
        }
        for word in bare.to_ascii_lowercase().split(|c: char| !c.is_ascii_alphanumeric() && c != '_') {
            if word.len() >= 3 && word.starts_with(|c: char| c.is_ascii_lowercase()) && !is_sha(word) {
                out.push(word.to_owned());
            }
        }
    }
    out
}

/// What a brief is about: its fault and cure twice, its other labelled lines, and how it begins.
fn gist(text: &str) -> String {
    const LABELS: [(&str, usize); 8] = [("CLASS", 2), ("CURE", 2), ("SEEN", 1), ("FACT", 1), ("DEFECT", 1), ("EVIDENCE", 1), ("Goal", 1), ("WHY", 1)];
    let mut out: String = text.chars().take(700).collect();
    for (label, times) in LABELS {
        for (at, _) in text.match_indices(label) {
            let rest = &text[at + label.len()..];
            let Some(rest) = rest.trim_start().strip_prefix(':') else { continue };
            let said: String = rest.lines().next().unwrap_or_default().chars().take(500).collect();
            for _ in 0..times {
                out.push(' ');
                out.push_str(&said);
            }
        }
    }
    out
}

/// The concepts of a text, each with its weight and the word that stands for it most.
type Weights = BTreeMap<String, (f64, String)>;

/// A concept that weighs less says nothing about a brief.
const TELLING: f64 = 1.2;
/// An ask with fewer telling concepts is short: there the common words count too, on both sides.
const SHORT: usize = 6;

/// The concepts of a text heavier than `least`, each with its weight and the word that stands for it most.
fn weights(place: &Place, text: &str, least: f64) -> Weights {
    let mut seen: BTreeMap<String, BTreeMap<String, usize>> = BTreeMap::new();
    for word in words(&gist(text)) {
        *seen.entry(concept(&word)).or_default().entry(word).or_default() += 1;
    }
    let each = seen.iter().filter(|(c, _)| place.weigh(c) > least);
    each.map(|(c, forms)| {
        let times: usize = forms.values().sum();
        let form = forms.iter().max_by_key(|(_, n)| **n).map(|(w, _)| w.clone()).unwrap_or_default();
        (c.clone(), ((1.0 + (times as f64).ln()) * place.weigh(c), form))
    }).collect()
}

fn likeness(a: &Weights, b: &Weights, same_row: bool, short: bool) -> f64 {
    let shared: Vec<f64> = a.iter().filter_map(|(c, (w, _))| Some(w * b.get(c)?.0)).collect();
    let held: f64 = a.iter().filter(|(c, _)| b.contains_key(*c)).map(|(_, (w, _))| w).sum();
    // One or two rare words in common are chance, and so is a part of a lane's few words.
    let enough = shared.len() >= 3 && (!short || held > 0.6 * a.values().map(|(w, _)| w).sum::<f64>());
    if same_row || enough { shared.iter().sum::<f64>() / (size(a) * size(b)).max(f64::MIN_POSITIVE) } else { 0.0 }
}

fn size(of: &Weights) -> f64 {
    of.values().map(|(w, _)| w * w).sum::<f64>().sqrt()
}

/// Two briefs without the lines both hold word for word. A parent that starts many helpers gives each the same frame, and
/// the frame says nothing about the work. A brief that is little else is the same brief sent again: None.
fn without_frame(place: &Place, ask: &str, old: &str, least: f64) -> Option<(Weights, Weights)> {
    let lines = |text: &str| -> Vec<String> { text.lines().map(|l| l.split_whitespace().collect::<Vec<_>>().join(" ")).collect() };
    let (ask_lines, old_lines) = (lines(ask), lines(old));
    let frame: BTreeSet<&String> = ask_lines.iter().filter(|l| l.len() >= 30 && old_lines.contains(l)).collect();
    if frame.is_empty() {
        return None;
    }
    let rest = |all: &[String]| weights(place, &all.iter().filter(|l| !frame.contains(l)).cloned().collect::<Vec<_>>().join("\n"), least);
    let own = rest(&ask_lines);
    (size(&own) > 0.4 * size(&weights(place, ask, least))).then(|| (own, rest(&old_lines)))
}

fn rows(text: &str) -> BTreeSet<&str> {
    let digits = |s: &str| s.bytes().take_while(u8::is_ascii_digit).count();
    text.match_indices("task/").map(|(at, _)| &text[at..at + 5 + digits(&text[at + 5..])]).filter(|r| r.len() > 6).take(2).collect()
}

// ---- the search ------------------------------------------------------------------------------------------------------

fn queries(ask: &Ask, own: &Weights) -> (Vec<String>, Vec<String>) {
    let mut top: Vec<&(f64, String)> = own.values().collect();
    top.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    top.truncate(14);
    let each: Vec<String> = top.iter().map(|(_, word)| table().same.get(stem(word)).map_or_else(|| word.clone(), |g| format!("({})", g.join(" OR ")))).collect();
    let mut pairs = Vec::new();
    for i in 0..each.len().min(5) {
        pairs.extend(each[i + 1..each.len().min(5)].iter().map(|other| format!("({} {other})", each[i])));
    }
    let mut out = vec![each.join(" OR "), each[..each.len().min(6)].join(" OR "), pairs.join(" OR ")];
    out.push(rows(&ask.text).iter().map(|r| format!("\"{r}\"")).collect::<Vec<_>>().join(" OR "));
    out.retain(|q| !q.is_empty());
    out.dedup();
    (out, top.iter().map(|(_, w)| w.clone()).collect())
}

fn cv(program: &str, query: &str) -> Result<Vec<Value>, String> {
    let mut cmd = Command::new(program);
    cmd.args(["--frozen", "search", "--json", "--limit", HITS, query]);
    let got = fleetd_infra::child::capped(&mut cmd, None, CV_TIMEOUT, CV_MAX_BYTES).map_err(|e| format!("cv did not start: {e}"))?;
    if !got.ok() {
        return Err(format!("cv search exited {:?}: {}", got.code(), got.err_text().chars().take(160).collect::<String>()));
    }
    let mut doc: Value = serde_json::from_slice(&got.out).map_err(|e| format!("cv search answered no JSON: {e}"))?;
    match doc["hits"].take() {
        Value::Array(hits) => Ok(hits),
        _ => Err("cv search answered no hits list".into()),
    }
}

pub(super) fn run(place: &Place, who: &str, ask: &Ask) -> Got {
    let mut own = weights(place, &ask.text, TELLING);
    let short = own.len() < SHORT;
    let least = if short { 0.05 } else { TELLING };
    if short {
        own = weights(place, &ask.text, least);
    }
    let (questions, words) = queries(ask, &own);
    let mut got = Got { words, ..Got::default() };
    let program = match &place.cv {
        Ok(Ok(program)) => program.as_str(),
        Ok(Err(why)) => {
            got.fault = Some(why.clone());
            return got;
        }
        Err(_) => return got,
    };
    let ways: [&dyn Fn() -> BTreeSet<String>; 2] = [&|| place.projects_of(&ask.cwd, &ask.text), &|| place.project_changed(&ask.text)];
    let projects = ways.iter().map(|way| way()).find(|found| !found.is_empty()).unwrap_or_default();
    if projects.is_empty() {
        got.fault = Some("no project: neither the folder nor the brief names one".into());
        return got;
    }
    let mut hits: BTreeMap<String, (f64, Value)> = BTreeMap::new();
    let answers: Vec<_> = std::thread::scope(|s| {
        let asked: Vec<_> = questions.iter().map(|q| s.spawn(move || fleetd_infra::dutyio::fold("history-search", move || cv(program, q)))).collect();
        asked.into_iter().map(|t| t.join().unwrap_or_else(|_| Err("the search thread ended early".into()))).collect()
    });
    for answer in answers {
        match answer {
            Ok(found) => for (at, hit) in found.into_iter().enumerate() {
                let Some(id) = hit["id"].as_str().map(str::to_owned) else { continue };
                // Helpers' sessions alone: a seat's holds its talk with a person.
                if hit["agent_id"].is_string() && !id.contains(who) {
                    hits.entry(id).or_insert((0.0, hit)).0 += 1.0 / (20 + at) as f64;
                }
            },
            Err(why) => got.fault = Some(why),
        }
    }
    let line = |hit: &Value| format!("{} {}", hit["title"].as_str().unwrap_or_default(), hit["snippet"].as_str().unwrap_or_default());
    let named = rows(&ask.text);
    let mut near: Vec<(f64, String, Value)> = hits.into_iter().map(|(id, (rank, hit))| {
        let first = line(&hit);
        let held: BTreeSet<String> = self::words(&first).iter().map(|w| concept(w)).collect();
        let mut heavy: Vec<f64> = own.keys().map(|c| place.weigh(c)).collect();
        heavy.sort_by(|a, b| b.total_cmp(a));
        let most = heavy.iter().take(8).sum::<f64>().max(1.0);
        let shared: f64 = own.keys().filter(|c| held.contains(*c)).map(|c| place.weigh(c)).sum();
        let row = if named.iter().any(|r| first.contains(r)) { 0.5 } else { 0.0 };
        (rank + shared / most + row, id, hit)
    }).collect();
    near.sort_by(|a, b| b.0.total_cmp(&a.0));
    let mut read = 0;
    for (_, id, hit) in near {
        if read == READ {
            break;
        }
        let cwd = hit["cwd"].as_str().unwrap_or_default();
        if place.project(cwd).is_some_and(|p| !projects.contains(&p)) {
            continue;
        }
        let Some(path) = hit["parent_id"].as_str().and_then(|parent| place.transcript(parent, &id)) else { continue };
        read += 1;
        let Some(asked) = brief(&path) else { continue };
        // A helper of a seat that sits above the projects: its brief says which one it worked on.
        if place.project(cwd).is_none() && place.projects_of("", &asked).is_disjoint(&projects) {
            continue;
        }
        let same_row = named.iter().any(|r| rows(&asked).contains(r));
        let brief_text: String = asked.chars().take(BRIEF_CHARS).collect();
        let (about, old) = without_frame(place, &ask.text, &brief_text, least).unwrap_or_else(|| (own.clone(), weights(place, &brief_text, least)));
        let score = likeness(&about, &old, same_row, short) + if same_row { 0.15 } else { 0.0 };
        if score < place.least {
            continue;
        }
        let Some(ended) = tail_answer(&path) else { continue };
        let (found, best) = findings(&about, &ended, same_row);
        if !found.is_empty() {
            let day = hit["created_at"].as_str().and_then(|t| t.get(5..10)).unwrap_or("?").to_owned();
            let asked = one_line(&subject(&path).unwrap_or(asked));
            got.sessions.push(Session { id, day, seat: seat(&path, cwd), asked, found, score: score + best.min(60.0) / 200.0 });
        }
    }
    got.sessions.sort_by(|a, b| b.score.total_cmp(&a.score));
    got.sessions.dedup_by(|a, b| a.asked == b.asked);
    got.sessions.truncate(TOLD);
    if !got.sessions.is_empty() {
        got.fault = None;
    }
    got
}

/// Whose helper it was: the seat folder of its account home, else of its working folder, else the project folder.
fn seat(transcript: &Path, cwd: &str) -> String {
    let path = transcript.to_string_lossy();
    let after = |text: &str, mark: &str| text.split_once(mark).and_then(|(_, r)| r.split('/').next()).map(str::to_owned);
    after(&path, "/instances/").or_else(|| after(cwd, "/seats/")).or_else(|| after(&path, "/seats/")).unwrap_or_else(|| cwd.rsplit('/').next().unwrap_or("?").to_owned())
}

// ---- transcripts -----------------------------------------------------------------------------------------------------

pub(super) struct First {
    pub(super) text: String,
    pub(super) at: f64,
}

pub(super) fn said(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts.iter().filter(|p| p["type"] == "text").filter_map(|p| p["text"].as_str()).collect::<Vec<_>>().join(" "),
        _ => String::new(),
    }
}

/// Where fleet's own lines start at the end of a brief (rules/spawn_lastgood.ts MARK): none of them is the caller's words.
pub(super) const FLEET_MARK: &str = "\n\n[fleet wrote the lines below, not your caller]";

fn first_in(text: impl BufRead) -> Option<First> {
    // fail-open-allow: a line that does not read is not the brief
    let row = text.lines().take(8).map_while(Result::ok).filter_map(|l| serde_json::from_str::<Value>(&l).ok()).find(|r| r["type"] == "user")?;
    let mut said = said(&row["message"]["content"]);
    said.truncate(said.find(FLEET_MARK).unwrap_or(said.len()));
    Some(First { text: said, at: fleetd_infra::time::strptime_head_epoch(row["timestamp"].as_str()?)? as f64 })
}

/// The prompt a session began with, and when.
pub(super) fn first_prompt(path: &Path) -> Option<First> {
    // fail-open-allow: no transcript, no brief to search for
    first_in(std::io::BufReader::new(std::fs::File::open(path).ok()?.take(HEAD_BYTES)))
}

/// Of a headless helper's session: everything before its order, which stands behind the harness's own first
/// records.
const ORDER_BYTES: u64 = 8 * 1024 * 1024;

/// The order a headless helper's own session was given: its first prompt that is not the "ready" one before it
/// ([`fleetd_seats::recipe::BEFORE_ORDER`]). Err says why there is none.
pub(super) fn order(path: &Path) -> Result<String, String> {
    let file = fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), true).map_err(|e| e.to_string())?;
    for line in std::io::BufReader::new(file.take(ORDER_BYTES)).lines() {
        let line = line.map_err(|e| e.to_string())?;
        if !line.contains(r#""type":"user""#) { continue; }
        // fail-open-allow: a line that does not read is not the order
        let Ok(row) = serde_json::from_str::<Value>(&line) else { continue };
        let said = said(&row["message"]["content"]);
        if row["type"] == "user" && row["isMeta"] != true && row["isCompactSummary"] != true && !said.trim().is_empty() && said.trim() != fleetd_seats::recipe::BEFORE_ORDER {
            return Ok(said);
        }
    }
    Err("no order in its first records".to_owned())
}

/// The few words its parent named a helper's work with.
fn subject(transcript: &Path) -> Option<String> {
    let name = transcript.file_name()?.to_str()?.split(".jsonl").next()?;
    let meta = json_file(&transcript.with_file_name(format!("{name}.meta.json")));
    meta["description"].as_str().filter(|d| !d.trim().is_empty()).map(str::to_owned)
}

const ENDS_CACHE_MAX: usize = 512;
const ENDS_CACHE_MAX_BYTES: usize = 4 * 1024 * 1024;

#[derive(Clone)]
struct CachedEnds {
    brief: Option<String>,
    ended: Option<String>,
}

struct EndsEntry {
    stamp: fleetd_infra::filecache::FileStamp,
    value: CachedEnds,
    bytes: usize,
    tick: u64,
}

#[derive(Default)]
struct EndsCache {
    tick: u64,
    total_bytes: usize,
    entries: HashMap<PathBuf, EndsEntry>,
}

impl EndsCache {
    fn get(&mut self, path: &Path, stamp: fleetd_infra::filecache::FileStamp) -> Option<CachedEnds> {
        let tick = self.tick.wrapping_add(1);
        let entry = self.entries.get_mut(path)?;
        if entry.stamp != stamp {
            return None;
        }
        self.tick = tick;
        entry.tick = tick;
        Some(entry.value.clone())
    }

    fn put(&mut self, path: PathBuf, stamp: fleetd_infra::filecache::FileStamp, value: CachedEnds) {
        let bytes = path.as_os_str().len()
            + value.brief.as_ref().map_or(0, String::len)
            + value.ended.as_ref().map_or(0, String::len)
            + 128;
        if bytes > ENDS_CACHE_MAX_BYTES {
            return;
        }
        if let Some(old) = self.entries.remove(&path) {
            self.total_bytes = self.total_bytes.saturating_sub(old.bytes);
        }
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        self.total_bytes = self.total_bytes.saturating_add(bytes);
        self.entries.insert(path, EndsEntry { stamp, value, bytes, tick });
        while self.entries.len() > ENDS_CACHE_MAX || self.total_bytes > ENDS_CACHE_MAX_BYTES {
            let Some(oldest) = self.entries.iter().min_by_key(|(_, e)| e.tick).map(|(k, _)| k.clone()) else {
                break;
            };
            if let Some(dropped) = self.entries.remove(&oldest) {
                self.total_bytes = self.total_bytes.saturating_sub(dropped.bytes);
            }
        }
    }
}

fn ends_cache() -> &'static Mutex<EndsCache> {
    static CACHE: OnceLock<Mutex<EndsCache>> = OnceLock::new();
    CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| {
            let r = fleetd_infra::heap::Reading::new(
                "hooks.start_history.ends",
                "history/search.rs:ENDS_CACHE",
                "stat-keyed helper transcript head+tail extracts",
            )
            .bound(ENDS_CACHE_MAX)
            .bound_bytes(ENDS_CACHE_MAX_BYTES as u64);
            Some(vec![r.read(ends_cache(), |r, c| {
                r.entries(c.entries.len()).bytes(c.total_bytes as u64)
            })])
        });
        Mutex::new(EndsCache::default())
    })
}

fn brief_uncached(path: &Path) -> Option<String> {
    if path.extension().is_some_and(|e| e == "zst") {
        // fail-open-allow: a packed session that cannot decode is not told
        let head = fleetd_infra::transcript::head(path, ZST_HEAD_INITIAL_BYTES).ok()?;
        if let Some(first) = first_in(&head[..]) {
            return Some(first.text);
        }
        if (head.len() as u64) < ZST_HEAD_INITIAL_BYTES {
            return None;
        }
        // fail-open-allow: a packed session that cannot decode is not told
        let full_head = fleetd_infra::transcript::head(path, HEAD_BYTES).ok()?;
        return first_in(&full_head[..]).map(|f| f.text);
    }
    // fail-open-allow: a session that cannot be read is not told
    let file = std::fs::File::open(path).ok()?;
    first_in(std::io::BufReader::with_capacity(8192, file.take(HEAD_BYTES))).map(|f| f.text)
}

fn tail_uncached(path: &Path) -> Option<String> {
    if path.extension().is_some_and(|e| e == "zst") {
        // fail-open-allow: a packed session that cannot decode is not told
        let (_, tail) = fleetd_infra::transcript::zst_head_and_tail(
            path,
            0,
            TAIL_BYTES,
            TRANSCRIPT_MAX_BYTES as u64,
        )
        .ok()?;
        return Some(last_answer(&tail));
    }
    // fail-open-allow: a session that cannot be read is not told
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    if len > TAIL_INITIAL_BYTES {
        file.seek(SeekFrom::Start(len - TAIL_INITIAL_BYTES)).ok()?;
        let mut small = Vec::new();
        // fail-open-allow: a session that cannot be read is not told
        file.by_ref().take(TAIL_INITIAL_BYTES).read_to_end(&mut small).ok()?;
        let ans = last_answer(&small);
        if ans.len() >= REPORT_CHARS {
            return Some(ans);
        }
    }
    file.seek(SeekFrom::Start(len.saturating_sub(TAIL_BYTES))).ok()?;
    let mut tail = Vec::new();
    // fail-open-allow: a session that cannot be read is not told
    file.take(TAIL_BYTES).read_to_end(&mut tail).ok()?;
    Some(last_answer(&tail))
}

fn brief(path: &Path) -> Option<String> {
    let stamp = fleetd_infra::filecache::FileStamp::of_file(path);
    if let Some(st) = stamp {
        if let Some(hit) = ends_cache().lock().unwrap_or_else(|e| e.into_inner()).get(path, st) {
            return hit.brief;
        }
    }
    let got = brief_uncached(path);
    if let Some(st) = stamp {
        if st.settled() && fleetd_infra::filecache::FileStamp::of_file(path) == Some(st) {
            ends_cache().lock().unwrap_or_else(|e| e.into_inner()).put(
                path.to_path_buf(),
                st,
                CachedEnds { brief: got.clone(), ended: None },
            );
        }
    }
    got
}

fn tail_answer(path: &Path) -> Option<String> {
    let stamp = fleetd_infra::filecache::FileStamp::of_file(path);
    let mut prior_brief = None;
    if let Some(st) = stamp {
        if let Some(hit) = ends_cache().lock().unwrap_or_else(|e| e.into_inner()).get(path, st) {
            if let Some(ended) = hit.ended {
                return Some(ended);
            }
            prior_brief = hit.brief;
        }
    }
    let ended = tail_uncached(path)?;
    if let Some(st) = stamp {
        if st.settled() && fleetd_infra::filecache::FileStamp::of_file(path) == Some(st) {
            if prior_brief.is_none() {
                prior_brief = brief_uncached(path);
            }
            ends_cache().lock().unwrap_or_else(|e| e.into_inner()).put(
                path.to_path_buf(),
                st,
                CachedEnds { brief: prior_brief, ended: Some(ended.clone()) },
            );
        }
    }
    Some(ended)
}

#[cfg(test)]
fn ends_uncached(path: &Path) -> Option<(String, String)> {
    if path.extension().is_some_and(|e| e == "zst") {
        // fail-open-allow: a packed session that cannot decode is not told
        let (head, tail) = fleetd_infra::transcript::zst_head_and_tail(
            path,
            HEAD_BYTES,
            TAIL_BYTES,
            TRANSCRIPT_MAX_BYTES as u64,
        )
        .ok()?;
        let first = first_in(&head[..])?;
        return Some((first.text, last_answer(&tail)));
    }
    let asked = brief_uncached(path)?;
    let ended = tail_uncached(path)?;
    Some((asked, ended))
}

/// A session's brief and its last real answer, reusing a bounded stat-keyed cache for settled regular files
/// so repeated `start-history` searches do not re-read or re-decompress immutable archived helper transcripts.
#[cfg(test)]
pub(super) fn ends(path: &Path) -> Option<(String, String)> {
    let stamp = fleetd_infra::filecache::FileStamp::of_file(path);
    if let Some(st) = stamp {
        if let Some(hit) = ends_cache().lock().unwrap_or_else(|e| e.into_inner()).get(path, st) {
            return match (hit.brief, hit.ended) {
                (Some(b), Some(e)) => Some((b, e)),
                (None, _) => None,
                (Some(b), None) => tail_answer(path).map(|e| (b, e)),
            };
        }
    }
    let value = ends_uncached(path);
    if let Some(st) = stamp {
        if st.settled() && fleetd_infra::filecache::FileStamp::of_file(path) == Some(st) {
            let cached = match &value {
                Some((b, e)) => CachedEnds { brief: Some(b.clone()), ended: Some(e.clone()) },
                None => CachedEnds { brief: None, ended: None },
            };
            ends_cache().lock().unwrap_or_else(|e| e.into_inner()).put(path.to_path_buf(), st, cached);
        }
    }
    value
}

/// The last answer that is a report: not a short sign-off after it, nor the harness's own words when an account ran out.
fn last_answer(tail: &[u8]) -> String {
    const HARNESS: [&str; 6] = ["API Error", "[Request", "You've hit", "No response", "This session belongs", "Your account"];
    let mut longest = String::new();
    // fail-open-allow: a cut or foreign line holds no answer
    let rows = tail.rsplit(|b| *b == b'\n').filter_map(|l| serde_json::from_slice::<Value>(l).ok()).filter(|r| r["type"] == "assistant");
    for text in rows.map(|r| said(&r["message"]["content"])).filter(|t| !t.trim().is_empty() && !HARNESS.iter().any(|h| t.starts_with(h))).take(12) {
        if text.len() >= REPORT_CHARS {
            return text;
        }
        if text.len() > longest.len() {
            longest = text;
        }
    }
    longest
}

/// A line that says how something came out: what was found, refused, landed or left.
fn says_an_end(line: &str) -> bool {
    const WORDS: &[&str] = &["real", "fix", "fixed", "break", "blocker", "split", "hold", "verdict", "landed", "unlanded", "cause", "caused", "causes", "because", "broken",
        "never", "cannot", "wrong", "cure", "cures", "cured", "defect", "already", "stopped", "missing", "not", "fail", "failed", "fails", "refuses", "refused", "rejected"];
    line.split(|c: char| !c.is_ascii_alphanumeric()).any(|w| w.len() >= 8 && is_sha(w) || WORDS.contains(&w.to_ascii_lowercase().as_str()))
}

/// A line of the report's frame, a proof that a test ran, or the word of a session that only waits.
fn is_frame(line: &str) -> bool {
    const HEADS: &[&str] = &["CASE", "OUT", "CLASS", "CURE", "GUARD", "PRIOR-ART", "ANGLES", "OPS", "LAYER", "PARKED", "parked", "Read at", "Read on", "Not checked", "Green on"];
    line.chars().count() < 30 || HEADS.iter().any(|h| line.starts_with(h)) || ["one criterion", "this agent is paused", "- job: job_", "rustfmt"].iter().any(|h| line.contains(h))
}

/// The lines of a last answer that say what came of this subject, in their order, and how much the best of them has in
/// common with it. None when no line is about it: a likeness of the briefs alone is not worth a reader's time.
fn findings(about: &Weights, answer: &str, same_row: bool) -> (Vec<String>, f64) {
    let mut lines: Vec<(f64, f64, usize, String)> = Vec::new();
    for (at, line) in answer.lines().map(|l| one_line(l.trim_start_matches(['-', '>', ' ', '•', '*']))).enumerate() {
        if is_frame(&line) || !says_an_end(&line) {
            continue;
        }
        let line = cut(&line, LINE_CHARS);
        let held: BTreeSet<String> = words(&line).iter().map(|w| concept(w)).collect();
        let common: f64 = about.iter().filter(|(c, _)| held.contains(*c)).map(|(_, (w, _))| w).sum();
        let sha = line.split(|c: char| !c.is_ascii_alphanumeric()).any(|w| w.len() >= 8 && is_sha(w));
        // The first such line is mostly the verdict.
        let worth = common + if sha { 3.0 } else { 0.0 } + if lines.is_empty() { 4.0 } else { 0.0 };
        lines.push((worth, common, at, line));
    }
    let best = lines.iter().map(|l| l.1).fold(0.0, f64::max);
    // Of a short ask no line can weigh that much: half of all it says will do.
    let half = about.values().map(|(w, _)| w).sum::<f64>() / 2.0;
    if best < half.min(if same_row { ON_SUBJECT_SAME_ROW } else { ON_SUBJECT }) {
        return (Vec::new(), best);
    }
    lines.sort_by(|a, b| b.0.total_cmp(&a.0));
    let mut room = 620;
    let mut kept: Vec<(usize, String)> = Vec::new();
    for (_, common, at, line) in lines {
        let size = line.chars().count() + 3;
        if kept.len() < LINES && size <= room && (common >= ON_SUBJECT_SAME_ROW || same_row && kept.len() < 2) {
            room -= size;
            kept.push((at, line));
        }
    }
    if kept.len() == 1 && !same_row && best < half.min(ON_SUBJECT_ALONE) {
        return (Vec::new(), best);
    }
    kept.sort();
    (kept.into_iter().map(|(_, line)| line).collect(), best)
}

/// What a caller that acts on a finding repeats: its shas, jobs and lanes, but for those its own brief names.
pub(super) fn handles(found: &[String], brief: &str) -> Vec<String> {
    let words = found.iter().flat_map(|l| l.split(|c: char| c.is_whitespace() || "()[],;:'\"".contains(c))).map(|w| w.trim_end_matches(['.', '…']));
    let mut out: Vec<String> = words.filter(|w| w.starts_with("job_") && w.len() > 12 || w.starts_with("lane/") && w.len() > 8 || w.len() >= 8 && is_sha(w)).map(|w| if is_sha(w) { w[..8].to_owned() } else { w.to_owned() }).collect();
    out.retain(|w| !brief.contains(w.as_str()));
    out
}

fn one_line(text: &str) -> String {
    fleetd_infra::mask::mask_text(&text.replace(['*', '`', '#', '|'], "")).split_whitespace().collect::<Vec<_>>().join(" ")
}

fn cut(text: &str, chars: usize) -> String {
    if text.chars().count() <= chars {
        return text.to_owned();
    }
    let kept: String = text.chars().take(chars.saturating_sub(1)).collect();
    format!("{}…", kept.rsplit_once(' ').map_or(kept.as_str(), |(head, _)| head))
}

/// The note, under 900 characters: what the closest session found, then where to read it and the next closest. None when
/// nothing fits.
pub(super) fn render(got: &Got) -> Option<String> {
    let (first, others) = got.sessions.split_first()?;
    let short = |s: &Session| s.id[..SHORT_ID.min(s.id.len())].to_owned();
    let head = format!("history: a helper of {} had work like this on {} ({}). From its own report, a lead to check, not an order:", cut(&first.seat, 24), first.day, cut(&first.asked, 60));
    let more = if others.is_empty() { String::new() } else { format!("; near it: {}", others.iter().map(short).collect::<Vec<_>>().join(", ")) };
    let foot = format!("All of it: cv show {} --last 3{more}", short(first));
    let mut note = head;
    for line in &first.found {
        if note.chars().count() + line.chars().count() + foot.chars().count() + 4 <= NOTE_CHARS {
            note.push_str(&format!("\n- {line}"));
        }
    }
    Some(format!("{note}\n{foot}"))
}

#[cfg(test)]
mod live_register_tests {
    use super::*;

    #[test]
    fn a_private_name_is_learned_from_the_live_register_and_no_frozen_record() {
        let global = std::env::temp_dir().join(format!("frozen-records-search-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&global);
        let (live, old) = (global.join("fleetd-front/seats"), global.join("seats"));
        std::fs::create_dir_all(&live).unwrap();
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(live.join("zyxlive.json"), r#"{"seat":"zyxlive"}"#).unwrap();
        std::fs::write(old.join("qvwfrozen.json"), r#"{"seat":"qvwfrozen","session":"other"}"#).unwrap();
        let place = Place::new(&global, |_| None);
        assert!(place.names.contains(stem("zyxlive")), "{:?}", place.names);
        assert!(!place.names.contains(stem("qvwfrozen")), "{:?}", place.names);
        let _ = std::fs::remove_dir_all(&global);
    }
}
