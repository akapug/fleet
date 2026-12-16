//! `lane.spawn_lines` (gen3 fleetd-rulehost `laneledger.rs` `spawn_lines`, hotfix fd5eb1d97dca): the capacity-note
//! spawn lines, weighed on the call path against the lane view the resident publishes off it
//! (`<global>/.state/native-lane-spawn.json`, duty 8's `lane_spawn` tick — gen3 `laneledger.spawn_view` over
//! `native-lane-spawn.json`). The view carries each known seat's exception line and its live lanes' line heads and
//! subjects; the overlap with THIS call's brief is the only part that needs the call, so it is computed here.
//!
//! The note is ADVICE, never a hold: a view that does not read — none published, stale, malformed, or no row for this
//! seat — skips the lane lines (`[]`), as gen3 counted `(advisory-skip)/capacity-note/lane.spawn_lines:<why>`; it never
//! defers the rule and never refuses the call.

use std::collections::BTreeSet;

use serde_json::{json, Map, Value};

use super::{catalog_default, LiveFactContext, LiveReader};

/// The lane spawn-note readers, by fact name ([`super::live_reader`]).
pub(crate) static READERS: &[(&str, LiveReader)] = &[("lane.spawn_lines", read_lane_spawn_lines)];

/// `laneledger.NOTE_TAIL`: how every overlap line ends, after its reason.
const NOTE_TAIL: &str = ". A note, not a refusal: check it is not a duplicate before it spawns.";

/// `lane_ledger.overlap_stopwords`' catalog default (gen3 `laneledger.STOPWORDS`).
const STOPWORDS: &[&str] = &[
    "the", "and", "for", "with", "from", "into", "fleet", "fix", "fixes", "add", "adds", "make", "one", "its", "not", "new",
    "old", "lane", "lanes", "build", "builder", "port", "test", "tests", "read", "when", "that", "this", "seat", "seats",
    "main", "wt",
];

// -- settings: the call's effective settings, the catalog default where a key is unset ------------------------------

fn setting<'a>(ctx: &'a LiveFactContext, key: &str) -> Option<&'a Value> {
    ctx.settings
        .get(key)
        .filter(|v| !v.is_null())
        .or_else(|| catalog_default(key))
}

fn set_f64(ctx: &LiveFactContext, key: &str, default: f64) -> f64 {
    match setting(ctx, key) {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(default),
        Some(Value::Bool(b)) => f64::from(u8::from(*b)),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(default),
        _ => default,
    }
}

fn set_i64(ctx: &LiveFactContext, key: &str, default: i64) -> i64 {
    match setting(ctx, key) {
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f.trunc() as i64)).unwrap_or(default),
        Some(Value::Bool(b)) => i64::from(*b),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(default),
        _ => default,
    }
}

fn set_list(ctx: &LiveFactContext, key: &str, default: &[&str]) -> Vec<String> {
    match setting(ctx, key).and_then(Value::as_array) {
        Some(list) => list.iter().filter_map(Value::as_str).map(str::to_owned).collect(),
        _ => default.iter().map(|s| s.to_string()).collect(),
    }
}

// -- the subject words (`words`, `candidates`, `class_of`, `worktree_pattern`) -----------------------------------------

fn word_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// `candidates(text)` over `_PATH = (?<![\w.~$/-])(/(?:[\w.@+-]+/)*[\w.@+-]+)`: the absolute paths a brief names.
fn candidates(text: &str) -> Vec<String> {
    let seg = |c: char| word_char(c) || matches!(c, '.' | '@' | '+' | '-');
    let chars: Vec<char> = text.chars().collect();
    let mut out: Vec<String> = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] != '/' || (i > 0 && (word_char(chars[i - 1]) || matches!(chars[i - 1], '.' | '~' | '$' | '/' | '-'))) {
            i += 1;
            continue;
        }
        let mut j = i + 1;
        let mut end = None;
        loop {
            let start = j;
            while j < chars.len() && seg(chars[j]) {
                j += 1;
            }
            if j == start {
                break;
            }
            end = Some(j);
            if j + 1 < chars.len() && chars[j] == '/' && seg(chars[j + 1]) {
                j += 1;
                continue;
            }
            break;
        }
        let Some(end) = end else {
            i += 1;
            continue;
        };
        let path: String = chars[i..end].iter().collect();
        let path = path.trim_end_matches(['.', ',', ':', ';', ')']).to_string();
        if path.matches('/').count() >= 2 && !out.contains(&path) {
            out.push(path);
        }
        if out.len() >= 24 {
            break;
        }
        i = end;
    }
    out
}

/// `class_of(text)` over `(?im)^[ \t]*CLASS:[ \t]*\`?([a-z0-9][a-z0-9-]{2,})`.
fn class_of(text: &str) -> Option<String> {
    for line in text.split('\n') {
        let rest = line.trim_start_matches([' ', '\t']);
        if rest.len() < 6 || !rest.is_char_boundary(6) || !rest[..6].eq_ignore_ascii_case("class:") {
            continue;
        }
        let rest = rest[6..].trim_start_matches([' ', '\t']);
        let rest = rest.strip_prefix('\u{60}').unwrap_or(rest);
        let word: String = rest.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '-').collect();
        if word.len() >= 3 && word.starts_with(|c: char| c.is_ascii_alphanumeric()) {
            return Some(word.trim_end_matches('-').to_string());
        }
    }
    None
}

/// `re.search(lane_ledger.worktree_pattern, path)` for the catalog's `-wt[/-]`; another pattern is no regex this port
/// reads, so it is read as the literal text it names.
fn worktree_pattern(ctx: &LiveFactContext, path: &str) -> bool {
    match setting(ctx, "lane_ledger.worktree_pattern").and_then(Value::as_str) {
        None | Some("-wt[/-]") => path.contains("-wt/") || path.contains("-wt-"),
        Some("") => false,
        Some(other) => path.contains(other),
    }
}

/// `words(text)`: the label's content words, stopwords and short or numeric ones dropped, a plural folded.
fn words(ctx: &LiveFactContext, text: &str) -> BTreeSet<String> {
    let stop: BTreeSet<String> = set_list(ctx, "lane_ledger.overlap_stopwords", STOPWORDS).into_iter().collect();
    let mut out = BTreeSet::new();
    let low = text.to_lowercase();
    for w in low.split(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit())).filter(|w| !w.is_empty()) {
        if w.len() < 3 || stop.contains(w) || w.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        out.insert(if w.len() > 4 && w.ends_with('s') { w[..w.len() - 1].to_string() } else { w.to_string() });
    }
    out
}

// -- the published view (`native-lane-spawn.json`, `{"v":1,"at","max_age_s","seats":{...}}`) ---------------------------

fn read_view(ctx: &LiveFactContext) -> Option<Map<String, Value>> {
    let path = ctx.global_dir.join(".state").join("native-lane-spawn.json");
    let doc = super::seat::read_json_cached(&path).ok()??;
    let doc = doc.as_object()?.clone();
    if doc.get("v").and_then(Value::as_i64) != Some(1) {
        return None;
    }
    let at = doc.get("at").and_then(Value::as_f64)?;
    let max_age = doc.get("max_age_s").and_then(Value::as_f64).filter(|n| *n >= 0.0)?;
    // Fresh by `at + max_age_s`, never from the future (gen3 `capacity_note_facts::snapshot`).
    let age = ctx.now_epoch - at;
    if age < 0.0 || age > max_age {
        return None;
    }
    Some(doc)
}

// -- the overlap (`subject`, `overlap`, `spawn_lines`), over the published view ---------------------------------------

/// `re.split(lane_ledger.worktree_pattern, name)[-1]` as `worktree_pattern` reads the pattern: the catalog's `-wt[/-]`
/// (a basename holds no `/`, so `-wt-`), another one as its literal text; left to right, matches never overlapping.
fn pattern_tail<'a>(ctx: &LiveFactContext, name: &'a str) -> &'a str {
    let sep = match setting(ctx, "lane_ledger.worktree_pattern").and_then(Value::as_str) {
        None | Some("-wt[/-]") => "-wt-",
        Some("") => return name,
        Some(other) => other,
    };
    let mut at = 0;
    let mut tail = name;
    while let Some(i) = name[at..].find(sep) {
        at += i + sep.len();
        tail = &name[at..];
    }
    tail
}

fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}


/// `str(value)` for a meta field.
fn py_text(v: &Value) -> String {
    match v {
        Value::String(t) => t.clone(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Null => "None".into(),
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

/// A subject (`subject`'s dict): its words, its trees and its CLASS.
struct Subject {
    words: BTreeSet<String>,
    trees: BTreeSet<String>,
    class: Option<String>,
}

/// `subject(label, brief, None, None, class_of(brief))`: a spawn's own subject, from its description and prompt.
fn brief_subject(ctx: &LiveFactContext, label: &str, brief: &str) -> Subject {
    let mut trees = BTreeSet::new();
    for path in candidates(brief) {
        if worktree_pattern(ctx, &path) {
            trees.insert(pattern_tail(ctx, basename(path.trim_end_matches('/'))).to_string());
        }
    }
    let text = std::iter::once(label.to_string()).chain(trees.iter().cloned()).collect::<Vec<_>>().join(" ");
    Subject { words: words(ctx, &text), trees: trees.into_iter().filter(|t| !t.is_empty()).collect(), class: class_of(brief) }
}

/// `overlap(new, row, other)`: why the new spawn's subject overlaps a live lane's, or None.
fn overlap(ctx: &LiveFactContext, new: &Subject, other: &Subject) -> Option<String> {
    if let Some(class) = new.class.as_ref().filter(|c| !c.is_empty()) {
        if other.class.as_ref() == Some(class) {
            return Some(format!("same CLASS {class}"));
        }
    }
    if let Some(same) = new.trees.intersection(&other.trees).next() {
        return Some(format!("same worktree {same}"));
    }
    let shared: Vec<&String> = new.words.intersection(&other.words).collect();
    let least = new.words.len().min(other.words.len()).max(1);
    let min_words = usize::try_from(set_i64(ctx, "lane_ledger.overlap_min_words", 2)).unwrap_or(0);
    let min_share = set_f64(ctx, "lane_ledger.overlap_min_share", 0.5);
    if !shared.is_empty() && shared.len() >= min_words.min(least) && shared.len() as f64 / least as f64 >= min_share {
        let named: Vec<&str> = shared.iter().take(4).map(|s| s.as_str()).collect();
        return Some(format!("shared words {}", named.join(", ")));
    }
    None
}

fn string_set(v: Option<&Value>) -> Result<BTreeSet<String>, String> {
    let list = v.and_then(Value::as_array).ok_or("a lane's subject list is not a list")?;
    list.iter().map(|w| w.as_str().map(str::to_string).ok_or_else(|| "a subject word is not a string".to_string())).collect()
}

/// `spawn_lines(ledger, payload, seat)` from the seat's view as `laneledger.spawn_view` publishes it: the exception line,
/// then each published lane whose subject overlaps this call's brief (`ctx.payload`'s tool_input description and prompt),
/// at most `lane_ledger.note_max_names` of them. A view of another shape is an Err: its caller skips the lines.
fn spawn_lines(ctx: &LiveFactContext, view: &Map<String, Value>) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    match view.get("exception") {
        None | Some(Value::Null) => {}
        Some(Value::String(said)) => out.push(said.clone()),
        Some(_) => return Err("the exception line is not a string".into()),
    }
    let lanes = view.get("lanes").and_then(Value::as_array).ok_or("the view's lanes are not a list")?;
    let tin = ctx.payload.get("tool_input").and_then(Value::as_object);
    // `str(tin.get(k) or "")`: a falsy value is no text.
    let text = |k: &str| tin.and_then(|t| t.get(k)).filter(|v| fleetd_infra::json::truthy(v)).map(py_text).unwrap_or_default();
    let new = brief_subject(ctx, &text("description"), &text("prompt"));
    let cap = usize::try_from(set_i64(ctx, "lane_ledger.note_max_names", 5)).unwrap_or(0);
    let mut said = Vec::new();
    for lane in lanes {
        let lane = lane.as_object().ok_or("a lane is not an object")?;
        let head = lane.get("head").and_then(Value::as_str).ok_or("a lane has no head")?;
        let class = match lane.get("class") {
            None | Some(Value::Null) => None,
            Some(Value::String(c)) => Some(c.clone()),
            Some(_) => return Err("a lane's CLASS is not a string".into()),
        };
        let other = Subject { words: string_set(lane.get("words"))?, trees: string_set(lane.get("trees"))?, class };
        if let Some(why) = overlap(ctx, &new, &other) {
            said.push(format!("{head}{why}{NOTE_TAIL}"));
        }
    }
    said.truncate(cap);
    out.extend(said);
    Ok(out)
}

/// `laneledger.spawn_lines(ledger, payload, seat)`: `[]` on any fault — the note is advice, so an unpublished, stale,
/// unlisted or malformed view skips the lane lines and the rest of capacity-note still answers (never a deferral).
fn read_lane_spawn_lines(ctx: &LiveFactContext, args: &Value) -> Result<Value, String> {
    let seat = args.as_str().unwrap_or("");
    let empty = || json!([]);
    let Some(doc) = read_view(ctx) else { return Ok(empty()) };
    let Some(view) = doc
        .get("seats")
        .and_then(Value::as_object)
        .and_then(|s| s.get(seat))
        .and_then(Value::as_object)
    else {
        return Ok(empty());
    };
    Ok(spawn_lines(ctx, view)
        .map(|lines| Value::Array(lines.into_iter().map(Value::String).collect()))
        .unwrap_or_else(|_| empty()))
}
