//! Prompt-time self-sense sensors: checks the seat's recent transcript lines against opened files
//! and the owner-words record for unbacked wait claims.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use fleetd_infra::fs::{open_no_follow, read_regular};
use fleetd_infra::json;
use fleetd_infra::time::UtcTimestamp;
use serde_json::{json, Value};

use crate::prompt_lanes::join_within_budget;
use crate::settle::{atomic_write_no_sync};

const TAG: &str = "[self-sense] ";
const MB: u64 = 1024 * 1024;

#[derive(Clone, Debug)]
struct PersonSpec {
    name: String,
    aliases: Vec<String>,
}

#[derive(Clone, Debug)]
pub(crate) struct SelfSenseConfig {
    pub(crate) seats: BTreeSet<String>,
    pub(crate) first_read_mb: u64,
    pub(crate) step_read_mb: u64,
    pub(crate) journal_dir: String,
    pub(crate) opened_share: f64,
    people: Vec<PersonSpec>,
    pub(crate) wait_days: f64,
    pub(crate) wait_overlap: usize,
    pub(crate) wait_rare_share: f64,
}

fn words_setting(settings: &BTreeMap<String, Value>, key: &str, default: &[&str]) -> Vec<String> {
    match settings.get(key).and_then(Value::as_array) {
        Some(arr) => arr
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect(),
        None => default.iter().map(|s| (*s).to_owned()).collect(),
    }
}

fn int_setting(settings: &BTreeMap<String, Value>, key: &str, default: i64, min: i64, max: i64) -> i64 {
    settings
        .get(key)
        .and_then(|v| v.as_i64().or_else(|| v.as_f64().filter(|f| f.is_finite()).map(|f| f as i64)))
        .unwrap_or(default)
        .clamp(min, max)
}

fn float_setting(settings: &BTreeMap<String, Value>, key: &str, default: f64, min: f64, max: f64) -> f64 {
    settings
        .get(key)
        .and_then(|v| v.as_f64().filter(|f| f.is_finite()))
        .unwrap_or(default)
        .clamp(min, max)
}

fn parse_people(raw: &[String]) -> Vec<PersonSpec> {
    let mut out = Vec::new();
    for entry in raw {
        let Some((name, rest)) = entry.split_once('=') else {
            let clean = entry.trim().to_ascii_lowercase();
            if !clean.is_empty() {
                out.push(PersonSpec { aliases: vec![clean.clone()], name: clean });
            }
            continue;
        };
        let clean = name.trim().to_ascii_lowercase();
        if clean.is_empty() {
            continue;
        }
        let mut aliases: Vec<String> = rest
            .split('|')
            .map(|a| a.trim().to_ascii_lowercase())
            .filter(|a| !a.is_empty())
            .collect();
        if !aliases.iter().any(|a| a == &clean) {
            aliases.push(clean.clone());
        }
        out.push(PersonSpec { name: clean, aliases });
    }
    out
}

impl SelfSenseConfig {
    pub(crate) fn from_settings(settings: &BTreeMap<String, Value>) -> Self {
        let seats = words_setting(settings, "selfsense.seats", &[])
            .into_iter()
            .map(|s| s.to_ascii_lowercase())
            .collect();
        let first_read_mb = int_setting(settings, "selfsense.first_read_mb", 16, 1, 512) as u64;
        let step_read_mb = int_setting(settings, "selfsense.step_read_mb", 16, 1, 512) as u64;
        let journal_dir = settings
            .get("selfsense.journal_dir")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_owned();
        let opened_share = float_setting(settings, "selfsense.opened_share", 0.5, 0.0, 1.0);
        let people_raw = words_setting(settings, "selfsense.people", &["owner=owner|you|your"]);
        let people = parse_people(&people_raw);
        let wait_days = float_setting(settings, "selfsense.wait_days", 7.0, 0.0, 365.0);
        let wait_overlap = int_setting(settings, "selfsense.wait_overlap", 2, 1, 20) as usize;
        let wait_rare_share = float_setting(settings, "selfsense.wait_rare_share", 0.02, 0.0, 1.0);
        Self {
            seats,
            first_read_mb,
            step_read_mb,
            journal_dir,
            opened_share,
            people,
            wait_days,
            wait_overlap,
            wait_rare_share,
        }
    }

    pub(crate) fn enabled_for(&self, seat: Option<&str>) -> bool {
        if self.seats.is_empty() {
            return false;
        }
        if self.seats.contains("*") {
            return true;
        }
        seat.map(str::trim)
            .filter(|s| !s.is_empty())
            .is_some_and(|s| self.seats.contains(&s.to_ascii_lowercase()))
    }
}

struct CursorState {
    offset: u64,
    opened: BTreeMap<String, usize>,
}

fn cursor_path(global_dir: &Path, session: &str) -> PathBuf {
    global_dir.join(".state").join("selfsense").join(format!("{}.json", fleetd_infra::text::pk_slug(session, 60)))
}

fn load_cursor(path: &Path) -> Option<CursorState> {
    let bytes = read_regular(path).ok()?;
    let doc: Value = json::decode(&bytes).ok()?;
    let offset = doc.get("offset").and_then(Value::as_u64)?;
    let mut opened = BTreeMap::new();
    if let Some(obj) = doc.get("opened").and_then(Value::as_object) {
        for (k, v) in obj {
            if let Some(n) = v.as_u64() {
                opened.insert(k.clone(), n as usize);
            }
        }
    }
    Some(CursorState { offset, opened })
}

fn save_cursor(path: &Path, state: &CursorState) {
    let doc = json!({
        "offset": state.offset,
        "opened": state.opened,
    });
    if let Ok(text) = json::encode(&doc) {
        let _ = atomic_write_no_sync(path, &text, 0o600);
    }
}

struct TranscriptChunk {
    text: String,
    new_offset: u64,
    truncated_first_read: bool,
}

fn read_transcript_chunk(
    transcript: &Path,
    prior_offset: Option<u64>,
    first_read_bytes: u64,
    step_read_bytes: u64,
) -> Option<TranscriptChunk> {
    // fail-open-allow: a self-sense sensor never stalls a prompt; an unreadable transcript answers no lines
    let mut file = open_no_follow(transcript, OpenOptions::new().read(true), false).ok()?;
    let total_len = file.metadata().ok()?.len();
    let (start, truncated_first_read) = match prior_offset {
        None => {
            if total_len > first_read_bytes {
                (total_len - first_read_bytes, true)
            } else {
                (0, false)
            }
        }
        Some(prev) => {
            let base = if prev > total_len { 0 } else { prev };
            let delta = total_len.saturating_sub(base);
            if delta > step_read_bytes {
                (total_len - step_read_bytes, false)
            } else {
                (base, false)
            }
        }
    };
    if start >= total_len {
        return Some(TranscriptChunk { text: String::new(), new_offset: total_len, truncated_first_read: false });
    }
    // A read that starts inside a line drops that partial line; one that starts on a line boundary (the cursor a
    // previous read left at the end of a newline-terminated line) keeps its first whole line.
    let mut partial = start > 0;
    if partial {
        let mut prev = [0u8; 1];
        if file.seek(SeekFrom::Start(start - 1)).is_ok() && file.read_exact(&mut prev).is_ok() && prev[0] == b'\n' {
            partial = false;
        }
    }
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = Vec::new();
    file.read_to_end(&mut buf).ok()?;
    let mut text = String::from_utf8_lossy(&buf).into_owned();
    if partial {
        if let Some(nl) = text.find('\n') {
            text = text[nl + 1..].to_owned();
        }
    }
    Some(TranscriptChunk { text, new_offset: total_len, truncated_first_read })
}

fn extract_read_opens_and_assistant_text(chunk: &str, opened: &mut BTreeMap<String, usize>) -> Vec<String> {
    let mut assistant_texts = Vec::new();
    for line in chunk.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(doc) = serde_json::from_str::<Value>(trimmed) else { continue };
        let role = doc
            .get("role")
            .and_then(Value::as_str)
            .or_else(|| doc.get("message").and_then(|m| m.get("role")).and_then(Value::as_str))
            .unwrap_or("");
        let content = doc
            .get("content")
            .or_else(|| doc.get("message").and_then(|m| m.get("content")));
        if let Some(Value::String(s)) = content {
            if role == "assistant" {
                assistant_texts.push(s.clone());
            }
        } else if let Some(Value::Array(items)) = content {
            for item in items {
                let kind = item.get("type").and_then(Value::as_str).unwrap_or("");
                if kind == "text" && role == "assistant" {
                    if let Some(t) = item.get("text").and_then(Value::as_str) {
                        assistant_texts.push(t.to_owned());
                    }
                } else if kind == "tool_use" {
                    let tool = item.get("name").and_then(Value::as_str).unwrap_or("");
                    if matches!(tool, "Read" | "read_file" | "view_file") {
                        if let Some(inp) = item.get("input").and_then(Value::as_object) {
                            let path = inp
                                .get("file_path")
                                .or_else(|| inp.get("path"))
                                .or_else(|| inp.get("Path"))
                                .and_then(Value::as_str);
                            if let Some(p) = path.filter(|s| !s.is_empty()) {
                                let lines_read = inp
                                    .get("limit")
                                    .and_then(Value::as_u64)
                                    .map(|n| n as usize)
                                    .unwrap_or(usize::MAX);
                                let entry = opened.entry(p.to_owned()).or_insert(0);
                                *entry = (*entry).saturating_add(lines_read);
                            }
                        }
                    }
                }
            }
        }
    }
    assistant_texts
}

fn is_dated_report_name(tok: &str) -> bool {
    let b = tok.as_bytes();
    b.len() >= 14
        && tok.ends_with(".md")
        && b[0..4].iter().all(u8::is_ascii_digit)
        && b[4] == b'-'
        && b[5..7].iter().all(u8::is_ascii_digit)
        && b[7] == b'-'
        && b[8..10].iter().all(u8::is_ascii_digit)
        && b[10] == b'-'
}

fn extract_named_documents(texts: &[String], journal_dir: &str) -> Vec<(String, PathBuf)> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for text in texts {
        for raw in text.split_whitespace() {
            let tok = raw.trim_matches(|c: char| matches!(c, '`' | '"' | '\'' | '(' | ')' | '[' | ']' | ',' | '.' | ':' | ';'));
            if tok.is_empty() {
                continue;
            }
            if tok.starts_with('/') && tok.len() > 2 && tok.contains('.') && !tok.contains("..") {
                let p = PathBuf::from(tok);
                if seen.insert(p.clone()) {
                    out.push((tok.to_owned(), p));
                }
            } else if !journal_dir.is_empty() && is_dated_report_name(tok) && !tok.contains('/') {
                let p = Path::new(journal_dir).join(tok);
                if seen.insert(p.clone()) {
                    out.push((tok.to_owned(), p));
                }
            }
        }
    }
    out
}

fn content_words(text: &str) -> BTreeSet<String> {
    const STOP: &[&str] = &[
        "that", "this", "with", "from", "have", "will", "would", "could", "should", "they", "them",
        "their", "there", "here", "when", "where", "what", "which", "about", "into", "until",
        "wait", "waiting", "waits", "blocked", "owner", "your", "please", "before", "after",
    ];
    let mut out = BTreeSet::new();
    let mut cur = String::new();
    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            cur.push(ch.to_ascii_lowercase());
        } else if !cur.is_empty() {
            let w = cur.trim_matches('-');
            if w.len() >= 4 && !STOP.contains(&w) {
                out.insert(w.to_owned());
            }
            cur.clear();
        }
    }
    let w = cur.trim_matches('-');
    if w.len() >= 4 && !STOP.contains(&w) {
        out.insert(w.to_owned());
    }
    out
}

fn sentence_mentions_wait_on<'a>(sentence: &str, people: &'a [PersonSpec]) -> Option<&'a str> {
    let low = sentence.to_ascii_lowercase();
    let has_wait = low.contains("waiting on")
        || low.contains("wait on")
        || low.contains("waits on")
        || low.contains("waiting for")
        || low.contains("blocked on");
    if !has_wait {
        return None;
    }
    let tokens: Vec<&str> = low
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-')
        .filter(|s| !s.is_empty())
        .collect();
    for person in people {
        if person.aliases.iter().any(|alias| tokens.contains(&alias.as_str())) {
            return Some(person.name.as_str());
        }
    }
    None
}

struct OwnerRow {
    at: f64,
    text: String,
    words: BTreeSet<String>,
}

fn load_owner_rows(global_dir: &Path, settings: &BTreeMap<String, Value>) -> Vec<OwnerRow> {
    let rec_setting = settings.get(fleetd_infra::ownerwords::RECORD_KEY).and_then(Value::as_str);
    let path = fleetd_infra::ownerwords::record_path(global_dir, rec_setting, None);
    let Ok(bytes) = read_regular(&path) else { return Vec::new() };
    let Ok(raw) = std::str::from_utf8(&bytes) else { return Vec::new() };
    let mut rows = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(doc) = serde_json::from_str::<Value>(trimmed) else { continue };
        let text = doc
            .get("text")
            .or_else(|| doc.get("words"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if text.is_empty() {
            continue;
        }
        let at = doc
            .get("at")
            .and_then(Value::as_str)
            .and_then(UtcTimestamp::parse_iso_utc)
            .map_or(0.0, UtcTimestamp::as_unix_f64);
        let words = content_words(text);
        rows.push(OwnerRow { at, text: text.to_owned(), words });
    }
    rows
}

fn row_asks_to_wait(text: &str) -> bool {
    let low = text.to_ascii_lowercase();
    low.contains("wait") || low.contains("hold") || low.contains("pause") || low.contains("dont start") || low.contains("don't start")
}

fn hhmm_utc(now_s: f64) -> String {
    let secs = (now_s.max(0.0) as u64) % 86_400;
    format!("{:02}:{:02}Z", secs / 3600, (secs % 3600) / 60)
}

/// Evaluate self-sense sensors for a prompt turn. Returns `None` unless `selfsense.seats` opts the
/// seat in and at least one sensor produces a finding.
#[allow(clippy::too_many_arguments)]
pub(crate) fn sense_turn(
    global_dir: &Path,
    settings: &BTreeMap<String, Value>,
    seat: Option<&str>,
    session: Option<&str>,
    transcript_path: Option<&str>,
    now_s: f64,
    budget: usize,
) -> Option<String> {
    if budget == 0 {
        return None;
    }
    let cfg = SelfSenseConfig::from_settings(settings);
    if !cfg.enabled_for(seat) {
        return None;
    }
    let transcript = transcript_path.map(str::trim).filter(|s| !s.is_empty()).map(Path::new)?;
    let sid = session.map(str::trim).filter(|s| !s.is_empty()).unwrap_or("default");
    let cpath = cursor_path(global_dir, sid);
    let prior = load_cursor(&cpath);
    let prior_offset = prior.as_ref().map(|c| c.offset);
    let mut opened = prior.map(|c| c.opened).unwrap_or_default();
    let chunk = read_transcript_chunk(
        transcript,
        prior_offset,
        cfg.first_read_mb.saturating_mul(MB),
        cfg.step_read_mb.saturating_mul(MB),
    )?;
    let assistant_texts = extract_read_opens_and_assistant_text(&chunk.text, &mut opened);
    save_cursor(&cpath, &CursorState { offset: chunk.new_offset, opened: opened.clone() });

    let mut lines: Vec<String> = Vec::new();
    let since_suffix = if chunk.truncated_first_read {
        format!(" (since {})", hhmm_utc(now_s))
    } else {
        String::new()
    };

    // Opened sensor: check documents named in recent assistant turns against lines opened.
    for (display, doc_path) in extract_named_documents(&assistant_texts, &cfg.journal_dir) {
        let Ok(bytes) = read_regular(&doc_path) else { continue };
        let Ok(body) = std::str::from_utf8(&bytes) else { continue };
        let total = body.lines().count();
        if total == 0 {
            continue;
        }
        let key = doc_path.to_string_lossy().into_owned();
        let seen_lines = opened
            .get(&key)
            .or_else(|| opened.get(&display))
            .copied()
            .unwrap_or(0)
            .min(total);
        let share = (seen_lines as f64) / (total as f64);
        if share < cfg.opened_share {
            lines.push(format!(
                "{TAG}you named {display}: {seen_lines} of {total} lines opened{since_suffix}"
            ));
        }
    }

    // Waits sensor: check wait claims against recent owner-words rows.
    let mut wait_claims: Vec<(&str, String)> = Vec::new();
    for text in &assistant_texts {
        for sent in text.split(['.', '!', '?', '\n']) {
            let trimmed = sent.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some(person) = sentence_mentions_wait_on(trimmed, &cfg.people) {
                wait_claims.push((person, trimmed.to_owned()));
            }
        }
    }
    if !wait_claims.is_empty() {
        let owner_rows = load_owner_rows(global_dir, settings);
        let total_rows = owner_rows.len();
        let mut df: BTreeMap<String, usize> = BTreeMap::new();
        for row in &owner_rows {
            for w in &row.words {
                *df.entry(w.clone()).or_insert(0) += 1;
            }
        }
        let cutoff = now_s - cfg.wait_days * 86_400.0;
        for (person, claim) in wait_claims {
            let claim_words = content_words(&claim);
            let rare_claim: BTreeSet<&String> = claim_words
                .iter()
                .filter(|w| {
                    if total_rows == 0 {
                        return true;
                    }
                    let count = df.get(*w).copied().unwrap_or(0);
                    (count as f64) / (total_rows as f64) <= cfg.wait_rare_share
                })
                .collect();
            let backed = owner_rows.iter().any(|row| {
                if row.at < cutoff || !row_asks_to_wait(&row.text) {
                    return false;
                }
                let shared = rare_claim.iter().filter(|w| row.words.contains(**w)).count();
                shared >= cfg.wait_overlap
            });
            if !backed {
                lines.push(format!(
                    "{TAG}you said waiting on {person} with no matching ask in last {:.0}d{since_suffix}",
                    cfg.wait_days
                ));
            }
        }
    }

    join_within_budget(&lines, budget)
}
