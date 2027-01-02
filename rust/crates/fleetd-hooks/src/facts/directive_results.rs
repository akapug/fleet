
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::UNIX_EPOCH;

use fleetd_infra::filecache::{FileStamp, StatCache};
use fleetd_infra::fs::open_no_follow;
use fleetd_infra::time::UtcTimestamp;
use fleetd_tasks::{record, Tasks};
use serde_json::{json, Map, Value};

use super::ownerwords::{OpenDirective, OwnerMessage};
use super::LiveFactContext;

/// First 8 hex chars of an owner-words UUID (`his_asks::JOIN_PREFIX`).
const JOIN_PREFIX: usize = 8;
/// Clock slop so results stamped slightly before the prompt's recorded second still join.
const RESULT_SLOP_S: f64 = 60.0;
/// Maximum tail bytes read from reply logs, `dm-<seat>.jsonl`, or active transcript.
const REPLY_TAIL_BYTES: u64 = 64 * 1024;
/// Roll `.state/owner-replies/<key>.jsonl` before it exceeds this size.
const REPLY_LOG_MAX_BYTES: u64 = 256 * 1024;
/// Maximum chars kept per stored owner reply (head + tail preserved when longer).
const REPLY_TEXT_MAX_CHARS: usize = 2048;
/// Maximum characters for one rendered page/detail token inside a directive suffix.
const DETAIL_MAX_CHARS: usize = 90;
/// Maximum cached `his-asks.jsonl` / reply-tail entries.
const CACHE_CAP: usize = 16;
/// Maximum cached standalone `Tasks` folds when `ctx.tasks` is not bound.
const TASKS_CACHE_MAX: usize = 8;

/// Ready result found for one task linked to an open directive.
#[derive(Clone, Debug)]
struct ReadyResult {
    task_id: String,
    detail: String,
    at: f64,
    has_page: bool,
}

#[derive(Clone, Debug)]
struct OwnerReply {
    at: f64,
    text: String,
}

#[derive(Clone)]
struct HisAskEntry {
    records: Vec<String>,
    state: String,
    task: String,
    ts: f64,
    parts: Option<String>,
}

/// Same last-row view as ready results. A part without a task still keeps the order near the front.
pub(super) fn open_order_parts(global_dir: &Path) -> HashMap<String, String> {
    let mut parts = HashMap::new();
    for ask in read_his_asks(global_dir).iter() {
        let Some(index) = &ask.parts else { continue };
        if matches!(ask.state.as_str(), "works" | "built" | "dropped" | "answered") { continue; }
        for record in ask.records.iter().filter(|r| r.len() >= 8) {
            parts.insert(record.clone(), index.clone());
        }
    }
    parts
}

fn his_asks_cache() -> &'static Mutex<StatCache<PathBuf, Arc<Vec<HisAskEntry>>>> {
    static CACHE: OnceLock<Mutex<StatCache<PathBuf, Arc<Vec<HisAskEntry>>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(StatCache::new(CACHE_CAP)))
}

fn standalone_tasks_cache() -> &'static Mutex<HashMap<PathBuf, Arc<Tasks>>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, Arc<Tasks>>>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

fn tail_reply_cache() -> &'static Mutex<StatCache<PathBuf, Arc<Vec<OwnerReply>>>> {
    static CACHE: OnceLock<Mutex<StatCache<PathBuf, Arc<Vec<OwnerReply>>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(StatCache::new(CACHE_CAP)))
}

fn safe_key(raw: &str) -> Option<String> {
    let seg: String = raw
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') { c } else { '_' })
        .collect();
    let trimmed = seg.trim_matches('.');
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn reply_log_path(global_dir: &Path, key: &str) -> Option<PathBuf> {
    Some(global_dir.join(".state/owner-replies").join(format!("{}.jsonl", safe_key(key)?)))
}

fn trim_reply_text(text: &str) -> String {
    let total = text.chars().count();
    if total <= REPLY_TEXT_MAX_CHARS {
        return text.to_string();
    }
    let half = REPLY_TEXT_MAX_CHARS / 2;
    let head: String = text.chars().take(half).collect();
    let tail: String = text.chars().skip(total.saturating_sub(half)).collect();
    format!("{head}\n...\n{tail}")
}

/// Record that this seat/session sent real prose to the owner at `at` (never called for `.`, bare counts,
/// or passive `ACL<n> //` headlines), keeping its text so only the directives it actually names are cleared.
pub(crate) fn note_owner_reply(global_dir: &Path, session: &str, seat: Option<&str>, at: f64, text: &str) {
    if !at.is_finite() || at <= 0.0 || text.trim().is_empty() {
        return;
    }
    let line = format!("{}\n", json!({ "at": at, "text": trim_reply_text(text) }));
    if let Some(seat) = seat.filter(|s| !s.is_empty()) {
        if let Some(path) = reply_log_path(global_dir, seat) {
            let _ = crate::settle::append_log(
                &path,
                line.as_bytes(),
                Some(crate::settle::Roll::Before(REPLY_LOG_MAX_BYTES)),
                None,
            );
        }
    }
    if !session.is_empty() && seat != Some(session) {
        if let Some(path) = reply_log_path(global_dir, session) {
            let _ = crate::settle::append_log(
                &path,
                line.as_bytes(),
                Some(crate::settle::Roll::Before(REPLY_LOG_MAX_BYTES)),
                None,
            );
        }
    }
}

fn read_his_asks(global_dir: &Path) -> Arc<Vec<HisAskEntry>> {
    let path = global_dir.join(".state/his-asks.jsonl");
    let Ok(meta) = fs::symlink_metadata(&path) else {
        return Arc::new(Vec::new());
    };
    if !meta.file_type().is_file() {
        return Arc::new(Vec::new());
    }
    let stamp = FileStamp::from_meta(&meta);
    if stamp.settled() {
        let mut cache = his_asks_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(hit) = cache.get_matching(&path, &stamp) {
            return Arc::clone(hit);
        }
    }
    let Ok(bytes) = fleetd_infra::fs::read_regular(&path) else {
        return Arc::new(Vec::new());
    };
    let mut latest: BTreeMap<String, HisAskEntry> = BTreeMap::new();
    for line in String::from_utf8_lossy(&bytes).lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(trimmed) else { continue };
        let Some(id) = obj.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) else { continue };
        let records: Vec<String> = obj
            .get("records")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
        if records.is_empty() {
            continue;
        }
        let state = obj.get("state").and_then(Value::as_str).unwrap_or("").to_string();
        let task = obj.get("task").and_then(Value::as_str).unwrap_or("").to_string();
        let ts = obj
            .get("ts")
            .and_then(epoch_of_val)
            .or_else(|| obj.get("at").and_then(epoch_of_val))
            .unwrap_or(0.0);
        let parts = obj.get("parts").and_then(Value::as_array).filter(|p| !p.is_empty())
            .filter(|_| obj.get("same").and_then(Value::as_str).unwrap_or("").is_empty())
            .map(|p| fleetd_infra::ownerwords::part_index(p));
        latest.insert(id.to_string(), HisAskEntry { records, state, task, ts, parts });
    }
    let entries = Arc::new(latest.into_values().collect::<Vec<_>>());
    if stamp.settled() {
        let approx = entries.len().saturating_mul(128) + 64;
        his_asks_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .put(path, stamp, Arc::clone(&entries), approx);
    }
    entries
}

/// native-only: stat-only existence check on `settings.ledger_file` alongside the routed union paths so standalone callers without a ledger skip opening `Tasks`; rows are always read through `Tasks::task_union_nonblocking` (native + routed merged)
fn tasks_for_directives(ctx: &LiveFactContext) -> Option<(Arc<Tasks>, fleetd_tasks::settings::Settings)> {
    let root = &ctx.global_dir;
    let settings = fleetd_tasks::settings::Settings::load(root).ok()?;
    if let Some(tasks) = ctx.tasks.get().filter(|t| t.root() == root) {
        return Some((Arc::clone(tasks), settings));
    }
    let has_native = root.join(&settings.ledger_file).is_file();
    let has_explicit_union = !settings.union_fab_home.is_empty()
        && fleetd_tasks::union::Paths::of(&settings)
            .ok()
            .is_some_and(|p| p.ledger.is_file() || p.routes.is_file());
    if !has_native && !has_explicit_union {
        return None;
    }
    let mut held = standalone_tasks_cache().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(tasks) = held.get(root) {
        return Some((Arc::clone(tasks), settings));
    }
    let tasks = Arc::new(Tasks::open(root));
    if held.len() >= TASKS_CACHE_MAX {
        held.clear();
    }
    held.insert(root.clone(), Arc::clone(&tasks));
    Some((tasks, settings))
}

fn epoch_of_val(v: &Value) -> Option<f64> {
    v.as_f64()
        .or_else(|| v.as_i64().map(|n| n as f64))
        .or_else(|| v.as_str().and_then(epoch_of_str))
}

fn epoch_of_str(s: &str) -> Option<f64> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return None;
    }
    UtcTimestamp::parse_iso_utc(trimmed)
        .map(UtcTimestamp::as_unix_f64)
        .or_else(|| trimmed.parse::<f64>().ok().filter(|n| n.is_finite()))
}

fn record_prefix8(id: &str) -> Option<String> {
    let p: String = id.chars().take(JOIN_PREFIX).collect();
    (p.len() == JOIN_PREFIX && p.bytes().all(|b| b.is_ascii_hexdigit())).then(|| p.to_ascii_lowercase())
}

fn text_has_hex_token(text: &str, prefix8: &str) -> bool {
    text.split(|c: char| !c.is_ascii_hexdigit())
        .any(|tok| tok.len() == prefix8.len() && tok.eq_ignore_ascii_case(prefix8))
}

fn text_cites_owner_record(text: &str, prefix8: &str) -> bool {
    let low = text.to_ascii_lowercase();
    if !low.contains(prefix8) {
        return false;
    }
    const CUES: &[&str] = &[
        "owner-words:", "owner_words:", "owner:", "owner-record:", "owner_record:",
        "owner-directive:", "owner_directive:", "record ", "directive ",
    ];
    CUES.iter().any(|cue| {
        let mut from = 0;
        while let Some(rel) = low[from..].find(cue) {
            let after = &low[from + rel + cue.len()..];
            let trimmed = after.trim_start_matches(|c: char| c.is_whitespace() || matches!(c, '#' | '[' | '(' | '"' | '\''));
            if let Some(rest) = trimmed.strip_prefix(prefix8) {
                if rest.bytes().next().is_none_or(|b| !b.is_ascii_hexdigit()) {
                    return true;
                }
            }
            from += rel + cue.len();
        }
        false
    })
}

fn row_names_record(row: &Map<String, Value>, prefix8: &str, check_prose: bool) -> bool {
    if row
        .get("refs")
        .and_then(Value::as_array)
        .is_some_and(|refs| refs.iter().filter_map(Value::as_str).any(|r| text_has_hex_token(r, prefix8)))
    {
        return true;
    }
    if check_prose {
        for key in ["title", "next", "note"] {
            if let Some(s) = row.get(key).and_then(Value::as_str) {
                if text_cites_owner_record(s, prefix8) {
                    return true;
                }
            }
        }
    }
    false
}

fn is_abandoned(row: &Map<String, Value>) -> bool {
    ["state", "status"].iter().any(|k| {
        let st = record::s(row, k);
        st.starts_with("abandoned")
            || st.starts_with("dropped")
            || st.starts_with("cancelled")
            || st.starts_with("canceled")
    })
}

fn is_non_result_close(why: &str) -> bool {
    let low = why
        .trim_start_matches(|c: char| !c.is_ascii_alphanumeric())
        .to_ascii_lowercase();
    const NON_RESULTS: &[&str] = &[
        "duplicate", "withdrawn", "superseded", "abandoned", "cancelled", "canceled",
        "dropped", "wontfix", "won't fix", "invalid", "misread:",
    ];
    NON_RESULTS.iter().any(|p| low.starts_with(p))
}

fn normalize_page_path(raw: &str) -> Option<String> {
    let trimmed = raw
        .trim()
        .trim_matches(|c: char| matches!(c, '"' | '\'' | '`' | '(' | ')' | '[' | ']' | '<' | '>'))
        .trim_end_matches(|c: char| matches!(c, '.' | ',' | ';' | ':' | ')' | ']' | '"' | '\'' | '`'));
    if trimmed.is_empty() || trimmed.len() > 240 {
        return None;
    }
    // Reject source code file:line citations (e.g. `docs/install.md:124`) — those are diagnostics, not pages.
    if let Some((_, after)) = trimmed.rsplit_once(':') {
        if !after.is_empty() && after.bytes().all(|b| b.is_ascii_digit() || b == b'-') {
            return None;
        }
    }
    let low = trimmed.to_ascii_lowercase();
    let is_doc_ext = [".md", ".html", ".htm", ".tsv", ".csv", ".pdf"].iter().any(|ext| low.ends_with(ext));
    let is_journal_dir = trimmed.ends_with('/')
        && (low.contains("fleet-journal/") || low.contains("journal/") || low.contains("reports/"));
    if !is_doc_ext && !is_journal_dir {
        return None;
    }
    if !trimmed.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.')) {
        return None;
    }
    // Strip absolute host prefix up to well-known doc roots so the prompt line stays compact.
    let display = ["fleet-journal/", "journal/", "docs/", "reports/"]
        .iter()
        .find_map(|root| {
            let needle = format!("/{root}");
            trimmed.find(&needle).map(|idx| &trimmed[idx + 1..])
        })
        .unwrap_or(trimmed);
    let compact: String = display.chars().take(DETAIL_MAX_CHARS).collect();
    Some(compact)
}

fn page_basename(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    trimmed.rsplit('/').next().unwrap_or(trimmed).to_ascii_lowercase()
}

fn extract_pages(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for raw in text.split_whitespace() {
        let candidate = raw.split_once('=').map_or(raw, |(_, rhs)| rhs);
        if let Some(page) = normalize_page_path(candidate) {
            if !out.contains(&page) {
                out.push(page);
            }
        }
    }
    out
}

fn is_negative_comment(text: &str) -> bool {
    let said = text.trim_start_matches(|ch: char| !ch.is_ascii_alphanumeric());
    let mut words = said.split(|ch: char| !ch.is_ascii_alphanumeric()).filter(|w| !w.is_empty());
    let Some(w0) = words.next() else { return false };
    let w1 = words.next().map(str::to_ascii_lowercase);
    let w2 = words.next().map(str::to_ascii_lowercase);
    matches!(
        (w0.to_ascii_lowercase().as_str(), w1.as_deref(), w2.as_deref()),
        ("not", Some("seen" | "met" | "ready"), _)
            | ("unmet" | "reverted" | "withdrawn", _, _)
            | ("seen", Some("in"), Some("part"))
    )
}

fn is_seen_comment(text: &str) -> bool {
    if is_negative_comment(text) {
        return false;
    }
    let said = text.trim_start_matches(|ch: char| !ch.is_ascii_alphanumeric());
    let first = said.split(|ch: char| !ch.is_ascii_alphanumeric()).find(|w| !w.is_empty());
    first == Some("SEEN")
}

fn has_deliverable_cue(text: &str) -> bool {
    let low = text.to_ascii_lowercase();
    const CUES: &[&str] = &[
        "first version:", "report:", "page:", "table:", "summary:", "findings:", "review:",
        "result:", "deliverable:", "draft:", "written:", "wrote ", "published:", "works:",
        "works,", "done:", "ready:", "measured:", "verdict:", "answer:", "recommendation:",
        "analysis:", "written ", "saved to ", "landed ",
    ];
    CUES.iter().any(|cue| low.contains(cue))
}

fn comment_is_blocked_or_unready(text: &str) -> bool {
    let low = text.to_ascii_lowercase();
    let trimmed = low.trim_start_matches(|c: char| !c.is_ascii_alphanumeric());
    trimmed.starts_with("blocked")
        || trimmed.starts_with("failed")
        || trimmed.starts_with("stalled")
        || trimmed.starts_with("starting")
        || low.contains("not ready yet")
        || low.contains("no host of the round answers yet")
}

fn closed_at(row: &Map<String, Value>) -> Option<f64> {
    row.get("closed")
        .and_then(|c| c.get("at"))
        .and_then(epoch_of_val)
        .or_else(|| row.get("closed_at").and_then(epoch_of_val))
        .or_else(|| row.get("touched").and_then(epoch_of_val))
        .or_else(|| row.get("at").and_then(epoch_of_val))
        .or_else(|| row.get("last_updated").and_then(epoch_of_val))
}

fn task_result(row: &Map<String, Value>, directive_at: f64, his_asks_state: Option<&str>) -> Option<ReadyResult> {
    if is_abandoned(row) {
        return None;
    }
    let id = record::s(row, "id");
    if id.is_empty() {
        return None;
    }
    let floor = directive_at - RESULT_SLOP_S;
    let mut assignment_pages: HashSet<String> = HashSet::new();
    for key in ["title", "next"] {
        if let Some(s) = row.get(key).and_then(Value::as_str) {
            for p in extract_pages(s) {
                assignment_pages.insert(p.to_ascii_lowercase());
                assignment_pages.insert(page_basename(&p));
            }
        }
    }
    let is_new_page = |p: &String| {
        !assignment_pages.contains(&p.to_ascii_lowercase()) && !assignment_pages.contains(&page_basename(p))
    };

    if record::closed(row) {
        let why = row
            .get("closed")
            .and_then(|c| c.get("why"))
            .and_then(Value::as_str)
            .or_else(|| row.get("closed_reason").and_then(Value::as_str))
            .unwrap_or("");
        if !why.is_empty() && is_non_result_close(why) {
            return None;
        }
        let at = closed_at(row)?;
        if at < floor {
            return None;
        }
        let mut page = extract_pages(why).into_iter().find(is_new_page);
        if page.is_none() {
            if let Some(comments) = row.get("comments").and_then(Value::as_array) {
                for c in comments.iter().rev() {
                    let text = ["text", "body"].iter().find_map(|k| c.get(*k).and_then(Value::as_str)).unwrap_or("");
                    if let Some(p) = extract_pages(text).into_iter().find(is_new_page) {
                        page = Some(p);
                        break;
                    }
                }
            }
        }
        let (detail, has_page) = if let Some(p) = page {
            (p, true)
        } else if let Some(sha) = row
            .get("closed_commit")
            .and_then(Value::as_object)
            .and_then(|o| o.get("sha"))
            .and_then(Value::as_str)
            .filter(|s| s.len() >= 7)
        {
            (format!("done {}", &sha[..sha.len().min(8)]), false)
        } else if his_asks_state == Some("built") {
            ("built and unseen".to_string(), false)
        } else {
            ("done".to_string(), false)
        };
        return Some(ReadyResult { task_id: id.to_string(), detail, at, has_page });
    }

    // Open task: inspect comments chronologically for a written deliverable page or explicit SEEN verdict.
    let fallback_at = row
        .get("touched")
        .and_then(epoch_of_val)
        .or_else(|| row.get("at").and_then(epoch_of_val))
        .unwrap_or(0.0);
    let mut best: Option<ReadyResult> = None;
    if let Some(comments) = row.get("comments").and_then(Value::as_array) {
        for c in comments {
            let text = ["text", "body"].iter().find_map(|k| c.get(*k).and_then(Value::as_str)).unwrap_or("");
            if text.trim().is_empty() {
                continue;
            }
            let at = ["at", "ts"]
                .iter()
                .find_map(|k| c.get(*k).and_then(epoch_of_val))
                .unwrap_or(fallback_at);
            if at < floor {
                continue;
            }
            if is_negative_comment(text) {
                if best.as_ref().is_some_and(|prev| at >= prev.at) {
                    best = None;
                }
                continue;
            }
            if comment_is_blocked_or_unready(text) {
                continue;
            }
            let new_page = extract_pages(text).into_iter().find(is_new_page);
            let candidate = if let Some(p) = new_page {
                (is_seen_comment(text) || has_deliverable_cue(text)).then_some((p, true))
            } else if is_seen_comment(text) {
                Some(("SEEN".to_string(), false))
            } else {
                None
            };
            if let Some((detail, has_page)) = candidate {
                if best.as_ref().is_none_or(|prev| at >= prev.at) {
                    best = Some(ReadyResult { task_id: id.to_string(), detail, at, has_page });
                }
            }
        }
    }
    if best.is_some() {
        return best;
    }

    // Open task with an observed landing SHA after the directive was given.
    if let Some(obs) = row.get("observed").and_then(Value::as_object) {
        let sha = obs.get("sha").and_then(Value::as_str).filter(|s| s.len() >= 7);
        let at = obs.get("ts").and_then(epoch_of_val).unwrap_or(fallback_at);
        if let Some(sha) = sha.filter(|_| at >= floor) {
            return Some(ReadyResult {
                task_id: id.to_string(),
                detail: format!("landed {}", &sha[..sha.len().min(8)]),
                at,
                has_page: false,
            });
        }
    }
    None
}

fn read_tail(path: &Path, max_bytes: u64) -> Option<(Vec<u8>, bool)> {
    let mut file = open_no_follow(path, fs::OpenOptions::new().read(true), true).ok()?; // fail-open-allow: advisory owner-directive status never blocks prompts on an absent/unreadable DM or transcript tail
    let len = file.metadata().ok()?.len();
    let start = len.saturating_sub(max_bytes);
    if start > 0 {
        file.seek(SeekFrom::Start(start)).ok()?;
    }
    let mut buf = Vec::with_capacity((len - start) as usize);
    file.take(len - start).read_to_end(&mut buf).ok()?; // fail-open-allow: advisory owner-directive status never blocks prompts on an unreadable DM or transcript tail
    Some((buf, start > 0))
}

fn mtime_epoch(meta: &fs::Metadata) -> f64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(f64::INFINITY, |d| d.as_secs_f64())
}

fn cached_tail_replies<F>(path: &Path, floor: f64, parse_line: F) -> Arc<Vec<OwnerReply>>
where
    F: Fn(&str) -> Option<OwnerReply>,
{
    let Ok(meta) = fs::symlink_metadata(path) else {
        return Arc::new(Vec::new());
    };
    if !meta.file_type().is_file() || mtime_epoch(&meta) + 2.0 < floor {
        return Arc::new(Vec::new());
    }
    let stamp = FileStamp::from_meta(&meta);
    if stamp.settled() {
        if let Some(cached) = tail_reply_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_matching(path, &stamp)
        {
            return Arc::clone(cached);
        }
    }
    let mut rows = Vec::new();
    if let Some((buf, truncated)) = read_tail(path, REPLY_TAIL_BYTES) {
        let (begin, end) = crate::transcript_tail::complete_line_bounds(&buf, truncated);
        for line in String::from_utf8_lossy(&buf[begin..end]).lines() {
            if let Some(reply) = parse_line(line) {
                rows.push(reply);
            }
        }
    }
    let approx = rows.iter().map(|r| r.text.len() + 32).sum::<usize>() + 64;
    let arc = Arc::new(rows);
    if stamp.settled() {
        tail_reply_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .put(path.to_path_buf(), stamp, Arc::clone(&arc), approx);
    }
    arc
}

fn push_reply_log(path: &Path, floor: f64, out: &mut Vec<OwnerReply>) {
    let rolled = PathBuf::from(format!("{}.1", path.display()));
    for candidate in [rolled.as_path(), path] {
        let entries = cached_tail_replies(candidate, floor, |line| {
            let Ok(Value::Object(row)) = serde_json::from_str::<Value>(line.trim()) else {
                return None;
            };
            let at = row.get("at").and_then(epoch_of_val)?;
            let text = row.get("text").and_then(Value::as_str).filter(|s| !s.trim().is_empty())?;
            Some(OwnerReply { at, text: text.to_string() })
        });
        out.extend(entries.iter().filter(|r| r.at >= floor).cloned());
    }
}

fn push_dm_owner_replies(ctx: &LiveFactContext, seat: &str, names: &[String], floor: f64, out: &mut Vec<OwnerReply>) {
    let dm_path = ctx
        .chat_dir()
        .join("rooms")
        .join(format!("{}.jsonl", fleetd_chat::store::dm_room(seat)));
    let entries = cached_tail_replies(&dm_path, floor, |line| {
        let Ok(Value::Object(row)) = serde_json::from_str::<Value>(line.trim()) else {
            return None;
        };
        let from = row.get("from").and_then(Value::as_str).unwrap_or("");
        if !names.iter().any(|name| from.eq_ignore_ascii_case(name)) {
            return None;
        }
        if row.get("helper").is_some_and(|v| !v.is_null()) || row.get("auto") == Some(&Value::Bool(true)) {
            return None;
        }
        let text = row.get("text").and_then(Value::as_str).unwrap_or("");
        if text.starts_with("[fleet ") || text.starts_with("[fab ") || text.starts_with("[auto") {
            return None;
        }
        if !fleetd_infra::statusline::is_reply(text) {
            return None;
        }
        let at = row.get("ts").and_then(epoch_of_val)?;
        Some(OwnerReply { at, text: trim_reply_text(text) })
    });
    out.extend(entries.iter().filter(|r| r.at >= floor).cloned());
}

fn extract_transcript_assistant_text(line: &str) -> Option<String> {
    let Value::Object(rec) = serde_json::from_str::<Value>(line.trim()).ok()? else {
        return None;
    };
    let text = rec
        .get("message")
        .and_then(|m| m.get("content"))
        .and_then(Value::as_array)?
        .iter()
        .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
        .filter_map(|b| b.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n");
    (!text.trim().is_empty()).then(|| trim_reply_text(&text))
}

fn push_transcript_owner_replies(ctx: &LiveFactContext, floor: f64, out: &mut Vec<OwnerReply>) {
    let Some(raw_path) = ctx.payload.get("transcript_path").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
        return;
    };
    let entries = cached_tail_replies(Path::new(raw_path), floor, |line| {
        let Some(crate::powercompact::Step::Said { ts, last: true, words, .. }) =
            crate::powercompact::step(line)
        else {
            return None;
        };
        let at = epoch_of_str(&ts)?;
        let text = extract_transcript_assistant_text(line).unwrap_or(words);
        (!text.trim().is_empty()).then_some(OwnerReply { at, text })
    });
    out.extend(entries.iter().filter(|r| r.at >= floor).cloned());
}

fn recent_owner_replies(ctx: &LiveFactContext, seat: Option<&str>, floor: f64) -> Vec<OwnerReply> {
    let mut out = Vec::new();
    // What it said before a rename stands under the old name, in its reply log and its own lines of the DM lane.
    let names = super::seat_names(&ctx.global_dir, ctx.front_state_root(), seat);
    for name in &names {
        if let Some(path) = reply_log_path(&ctx.global_dir, name) {
            push_reply_log(&path, floor, &mut out);
        }
        push_dm_owner_replies(ctx, name, &names, floor, &mut out);
    }
    if let Some(sid) = ctx.session_id().filter(|s| !s.is_empty() && seat != Some(*s)) {
        if let Some(path) = reply_log_path(&ctx.global_dir, sid) {
            push_reply_log(&path, floor, &mut out);
        }
    }
    push_transcript_owner_replies(ctx, floor, &mut out);
    out
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')
}

fn contains_bounded_ci<L, R>(
    haystack: &str,
    needle: &str,
    left_ok_at: L,
    right_ok_at: R,
) -> bool
where
    L: Fn(&[u8], usize) -> bool,
    R: Fn(&[u8], usize) -> bool,
{
    if needle.is_empty() || needle.len() > haystack.len() {
        return false;
    }
    let h = haystack.to_ascii_lowercase();
    let n = needle.to_ascii_lowercase();
    let hb = h.as_bytes();
    let mut from = 0;
    while let Some(rel) = h[from..].find(&n) {
        let start = from + rel;
        let end = start + n.len();
        if (start == 0 || left_ok_at(hb, start - 1)) && (end == hb.len() || right_ok_at(hb, end)) {
            return true;
        }
        let step = h[start..].chars().next().map_or(1, char::len_utf8);
        from = start + step;
    }
    false
}

fn page_right_ok(hb: &[u8], end: usize) -> bool {
    !is_ident_byte(hb[end])
        && !(hb[end] == b'.' && hb.get(end + 1).is_some_and(|b| b.is_ascii_alphanumeric()))
}

fn is_generic_page_basename(base: &str) -> bool {
    matches!(
        base,
        "readme.md"
            | "index.md"
            | "index.html"
            | "index.htm"
            | "notes.md"
            | "todo.md"
            | "changelog.md"
            | "summary.md"
            | "report.md"
    )
}

fn result_commit_sha(res: &ReadyResult) -> Option<&str> {
    if res.has_page {
        return None;
    }
    let rest = res
        .detail
        .strip_prefix("done ")
        .or_else(|| res.detail.strip_prefix("landed "))?;
    let sha = rest.trim();
    (sha.len() >= 7 && sha.bytes().all(|b| b.is_ascii_hexdigit())).then_some(sha)
}

fn text_names_result(text: &str, res: &ReadyResult) -> bool {
    if res.task_id.contains('/')
        && contains_bounded_ci(
            text,
            &res.task_id,
            |hb, i| !hb[i].is_ascii_alphanumeric(),
            |hb, i| !hb[i].is_ascii_alphanumeric(),
        )
    {
        return true;
    }
    if res.has_page {
        if contains_bounded_ci(
            text,
            &res.detail,
            |hb, i| !hb[i].is_ascii_alphanumeric(),
            page_right_ok,
        ) {
            return true;
        }
        let base = page_basename(&res.detail);
        if !base.is_empty()
            && !is_generic_page_basename(&base)
            && contains_bounded_ci(text, &base, |hb, i| !is_ident_byte(hb[i]), page_right_ok)
        {
            return true;
        }
    }
    if let Some(sha) = result_commit_sha(res) {
        if text.split(|c: char| !c.is_ascii_hexdigit()).any(|tok| {
            let n = tok.len().min(sha.len());
            n >= 7 && tok[..n].eq_ignore_ascii_case(&sha[..n])
        }) {
            return true;
        }
    }
    false
}

fn text_names_id(text: &str, id: &str) -> bool {
    if id.len() >= 8
        && contains_bounded_ci(
            text,
            id,
            |hb, i| !is_ident_byte(hb[i]),
            |hb, i| !is_ident_byte(hb[i]),
        )
    {
        return true;
    }
    let shown: String = id.chars().take(13).collect();
    if shown.len() == 13
        && shown.contains('-')
        && contains_bounded_ci(
            text,
            &shown,
            |hb, i| !hb[i].is_ascii_alphanumeric(),
            |hb, i| !hb[i].is_ascii_alphanumeric(),
        )
    {
        return true;
    }
    if let Some(p8) = record_prefix8(id) {
        if contains_bounded_ci(
            text,
            &p8,
            |hb, i| !hb[i].is_ascii_hexdigit(),
            |hb, i| !hb[i].is_ascii_hexdigit(),
        ) {
            return true;
        }
    }
    false
}

fn text_names_directive(text: &str, d: &OpenDirective) -> bool {
    if text_names_id(text, &d.id) {
        return true;
    }
    if let Some(relay) = &d.relay {
        if text_names_id(text, &relay.source_id) {
            return true;
        }
    }
    let slug = d.slug.trim();
    if slug.len() < 3 {
        return false;
    }
    // Avoid matching a default 6-char hex prefix that happens to be an English word (e.g. "decade",
    // "facade") unless it contains a digit or appears bracketed as `[slug]`.
    let default_hex6 = slug.len() == 6
        && slug.bytes().all(|b| b.is_ascii_hexdigit())
        && d.id.get(..6).is_some_and(|p| p.eq_ignore_ascii_case(slug));
    if default_hex6 && !slug.bytes().any(|b| b.is_ascii_digit()) {
        return text.to_ascii_lowercase().contains(&format!("[{}]", slug.to_ascii_lowercase()));
    }
    contains_bounded_ci(
        text,
        slug,
        |hb, i| !is_ident_byte(hb[i]),
        |hb, i| !is_ident_byte(hb[i]),
    )
}

fn is_result_told(
    d: &OpenDirective,
    res: &ReadyResult,
    replies: &[OwnerReply],
    owner_msgs: &[OwnerMessage],
) -> bool {
    if replies.iter().any(|rep| {
        rep.at >= res.at
            && (text_names_result(&rep.text, res) || text_names_directive(&rep.text, d))
    }) {
        return true;
    }
    let source_id = d.relay.as_ref().map(|r| r.source_id.as_str());
    owner_msgs.iter().any(|msg| {
        msg.at >= res.at
            && msg.id != d.id
            && source_id != Some(msg.id.as_str())
            && (text_names_result(&msg.text, res)
                || (!msg.text.trim().ends_with('?') && text_names_directive(&msg.text, d)))
    })
}

/// For each open directive in `shown` that already has a linked result ready and no owner-facing prose reply
/// since, return its rendered `"RESULT READY, not told to him: ..."` suffix keyed by `d.id`.
pub(super) fn ready_results_for(
    ctx: &LiveFactContext,
    seat: Option<&str>,
    shown: &[OpenDirective],
) -> HashMap<String, String> {
    if shown.is_empty() {
        return HashMap::new();
    }
    let targets: Vec<(&OpenDirective, String)> = shown
        .iter()
        .filter_map(|d| {
            let rec = d.relay.as_ref().map_or(d.id.as_str(), |r| r.source_id.as_str());
            Some((d, record_prefix8(rec)?))
        })
        .collect();
    if targets.is_empty() {
        return HashMap::new();
    }

    let his_asks = read_his_asks(&ctx.global_dir);
    let mut per_dir: HashMap<String, Vec<ReadyResult>> = HashMap::new();
    // Map task_id -> Vec<(directive_id, directive_at, his_ask_state)> from his-asks.jsonl.
    let mut ask_tasks: HashMap<String, Vec<(String, f64, String)>> = HashMap::new();
    for entry in his_asks.iter() {
        for (d, prefix8) in &targets {
            if !entry.records.iter().any(|r| record_prefix8(r).as_deref() == Some(prefix8.as_str())) {
                continue;
            }
            if !entry.task.is_empty() {
                ask_tasks
                    .entry(entry.task.clone())
                    .or_default()
                    .push((d.id.clone(), d.at, entry.state.clone()));
            }
            if matches!(entry.state.as_str(), "built" | "works") && entry.ts >= d.at - RESULT_SLOP_S {
                let task_id = if entry.task.is_empty() { entry.state.clone() } else { entry.task.clone() };
                let detail = if entry.state == "built" { "built and unseen" } else { "works" };
                per_dir.entry(d.id.clone()).or_default().push(ReadyResult {
                    task_id,
                    detail: detail.to_string(),
                    at: entry.ts,
                    has_page: false,
                });
            }
        }
    }

    if let Some((tasks, settings)) = tasks_for_directives(ctx) {
        if let Ok(Some((view, _))) = tasks.task_union_nonblocking(&settings) {
            for row in view.values() {
                let id = record::s(row, "id");
                if id.is_empty() || is_abandoned(row) {
                    continue;
                }
                let is_open = !record::closed(row);
                let ask_links = ask_tasks.get(id);
                for (d, prefix8) in &targets {
                    let ask_state = ask_links
                        .and_then(|links| links.iter().find(|(did, _, _)| did == &d.id))
                        .map(|(_, _, st)| st.as_str());
                    if ask_state.is_none() && !row_names_record(row, prefix8, is_open) {
                        continue;
                    }
                    if let Some(res) = task_result(row, d.at, ask_state) {
                        let slot = per_dir.entry(d.id.clone()).or_default();
                        if let Some(existing) = slot.iter_mut().find(|e| e.task_id == res.task_id) {
                            // Prefer the task ledger's richer page/detail over generic his-asks state.
                            if res.has_page || !existing.has_page || res.at >= existing.at {
                                *existing = res;
                            }
                        } else {
                            slot.push(res);
                        }
                    }
                }
            }
        }
    }

    let mut min_at = f64::INFINITY;
    for list in per_dir.values() {
        for r in list {
            min_at = min_at.min(r.at);
        }
    }
    if !min_at.is_finite() {
        return HashMap::new();
    }

    let replies = recent_owner_replies(ctx, seat, min_at);
    let owner_msgs = super::ownerwords::owner_messages_since(ctx, seat, min_at);
    let dir_by_id: HashMap<&str, &OpenDirective> =
        shown.iter().map(|d| (d.id.as_str(), d)).collect();
    let mut out = HashMap::new();
    for (did, mut list) in per_dir {
        let Some(&directive) = dir_by_id.get(did.as_str()) else {
            continue;
        };
        list.retain(|r| !is_result_told(directive, r, &replies, &owner_msgs));
        if list.is_empty() {
            continue;
        }
        list.sort_by(|a, b| b.has_page.cmp(&a.has_page).then_with(|| b.at.total_cmp(&a.at)).then_with(|| a.task_id.cmp(&b.task_id)));
        let shown_items: Vec<String> = list
            .iter()
            .take(2)
            .map(|r| format!("{}, {}", r.task_id, r.detail))
            .collect();
        let more = if list.len() > 2 { format!(" (+{} more)", list.len() - 2) } else { String::new() };
        out.insert(did, format!("RESULT READY, not told to him: {}{more}", shown_items.join("; ")));
    }
    out
}
