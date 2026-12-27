//! Reads:
//! - `inject.jit_entry_chars`, `inject.cut_marker`, `inject.cut_exception_words`
//! - `inject.entry_render`, `inject.pointer_gloss_chars`
//! - `inject.cooldown_escape_pct`, `inject.window_cap_ladder`, `inject.prose_budget_by`
//! - `inject.prompt_budget`, `inject.prompt_pinned_pct`
//! - `inject.lean_keeps`, `inject.seat_keeps`

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::OnceLock;

use fleetd_infra::crypto::sha256_hex;
use fleetd_infra::fs::read_regular;
use fleetd_infra::regex::{python as compile_python_regex, Regex};
use fleetd_store::store_model::{routes, StoreEntry};
use serde_json::Value;

type Settings = BTreeMap<String, Value>;

pub(crate) const LINE_CAP: usize = 400;
const FIRST_SENTENCE_MIN: usize = 24;
pub(crate) const LINE_KINDS: &[&str] = &["store", "who", "nudges", "brief", "posture", "phase", "state", "reflex"];

fn setting<'a>(settings: &'a Settings, key: &str) -> Option<&'a Value> {
    settings.get(key).or_else(|| crate::facts::catalog_default(key))
}

fn setting_usize_opt(settings: &Settings, key: &str) -> Option<usize> {
    setting(settings, key)
        .and_then(|v| v.as_u64().or_else(|| v.as_f64().filter(|f| f.is_finite() && *f >= 0.0).map(|f| f as u64)))
        .and_then(|n| usize::try_from(n).ok())
}

fn setting_usize(settings: &Settings, key: &str) -> usize {
    setting_usize_opt(settings, key)
        .unwrap_or_else(|| fleetd_infra::settings_read::fleet_default_usize(key))
}

/// `inject.prompt_budget` (0 leaves each lane on its own cap).
/// Note: reads the call's effective settings directly so unit tests with an empty `BTreeMap` keep `0`.
pub(crate) fn prompt_budget(settings: &Settings) -> usize {
    settings
        .get("inject.prompt_budget")
        .and_then(|v| v.as_u64().or_else(|| v.as_f64().filter(|f| f.is_finite() && *f >= 0.0).map(|f| f as u64)))
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or(0)
}

/// Pinned share of `prompt_budget` under `inject.prompt_pinned_pct`, capped by `pinned_budget`.
pub(crate) fn prompt_pinned_budget(settings: &Settings, budget: usize, pinned_budget: usize) -> usize {
    let pct = setting_usize(settings, "inject.prompt_pinned_pct").min(100);
    let share = budget.saturating_mul(pct) / 100;
    pinned_budget.min(share)
}

pub(crate) fn jit_entry_chars(settings: &Settings) -> usize {
    setting_usize(settings, "inject.jit_entry_chars").clamp(24, LINE_CAP)
}

pub(crate) fn entry_render(settings: &Settings) -> &'static str {
    match setting(settings, "inject.entry_render").and_then(Value::as_str).map(str::trim) {
        Some("gloss") => "gloss",
        _ => "pointer",
    }
}

pub(crate) fn pointer_gloss_chars(settings: &Settings) -> usize {
    fleetd_infra::settings_read::off_if_unread(setting_usize_opt(settings, "inject.pointer_gloss_chars")).min(300)
}

pub(crate) fn cooldown_escape(settings: &Settings) -> f64 {
    let pct = setting(settings, "inject.cooldown_escape_pct")
        .and_then(|v| v.as_f64().or_else(|| v.as_i64().map(|i| i as f64)))
        .filter(|v| v.is_finite() && *v >= 100.0)
        .unwrap_or_else(|| fleetd_infra::settings_read::fleet_default_f64("inject.cooldown_escape_pct"));
    pct / 100.0
}

/// Whether an entry already fired in this context at `prior_score` with the same `prior_fp` stays suppressed.
/// A prior delivery at score 0 never escapes by score; a rewritten entry (`prior_fp != cur_fp`) always re-fires.
pub(crate) fn is_cooled(
    settings: &Settings,
    prior_score: Option<f64>,
    prior_fp: Option<&str>,
    cur_score: f64,
    cur_fp: &str,
) -> bool {
    let Some(prior) = prior_score else {
        return false;
    };
    if prior_fp.is_some_and(|fp| !fp.is_empty() && fp != cur_fp) {
        return false;
    }
    if prior <= 0.0 {
        return true;
    }
    cur_score + 1e-12 < prior * cooldown_escape(settings)
}

/// Content fingerprint of a store entry (for cooldown invalidation and pointer re-fire detection).
pub(crate) fn entry_content_fp(entry: &StoreEntry) -> String {
    let raw = format!("{}\0{}\0{}", entry.entry_type, entry.gloss.trim(), entry.statement.trim());
    sha256_hex(raw.as_bytes())[..16].to_string()
}

fn entry_tag(entry: &StoreEntry) -> String {
    match entry.entry_type.as_str() {
        "prior" => format!("PRIOR {:.2}", entry.confidence),
        "heuristic" => "HEURISTIC".to_string(),
        "premise" => "PREMISE".to_string(),
        "move" => "MOVE".to_string(),
        "lexicon" => "LEXICON".to_string(),
        "reference" => "REF".to_string(),
        other => other.to_ascii_uppercase(),
    }
}

fn provisional_prefix(entry: &StoreEntry) -> &'static str {
    if entry.status == "provisional" { "[provisional] " } else { "" }
}

fn sentence_end_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| compile_python_regex(r"[.!?]\s+").expect("sentence end regex"))
}

fn first_sentence(text: &str) -> &str {
    let trimmed = text.trim();
    for m in sentence_end_re().find_iter(trimmed) {
        // Include the punctuation char (byte at m.start()) in the head.
        let punct_end = m.start() + trimmed[m.start()..].chars().next().map_or(1, char::len_utf8);
        let head = trimmed[..punct_end].trim();
        if head.chars().count() >= FIRST_SENTENCE_MIN {
            return head;
        }
    }
    trimmed
}

fn count_sentences(rest: &str) -> usize {
    let mut parts = 0usize;
    let mut last = 0usize;
    for m in sentence_end_re().find_iter(rest) {
        let seg = rest[last..=m.start()].trim();
        if !seg.is_empty() {
            parts += 1;
        }
        last = m.end();
    }
    if !rest[last..].trim().is_empty() {
        parts += 1;
    }
    parts.max(1)
}

fn find_exception_word(rest: &str, words: &[String]) -> Option<String> {
    if words.is_empty() {
        return None;
    }
    let mut sorted = words.to_vec();
    sorted.sort_by_key(|a| std::cmp::Reverse(a.len()));
    let low = rest.to_ascii_lowercase();
    let bytes = low.as_bytes();
    for w in sorted {
        let needle = w.to_ascii_lowercase();
        if needle.is_empty() {
            continue;
        }
        let mut from = 0usize;
        while let Some(rel) = low[from..].find(&needle) {
            let start = from + rel;
            let end = start + needle.len();
            let left_ok = start == 0 || !bytes[start - 1].is_ascii_alphabetic();
            let right_ok = end == bytes.len() || !bytes[end].is_ascii_alphabetic();
            if left_ok && right_ok {
                return Some(needle);
            }
            from = start + 1;
        }
    }
    None
}

pub(crate) fn cut_mark(settings: &Settings, full_text: &str, shown: &str) -> String {
    let enabled = setting(settings, "inject.cut_marker")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| fleetd_infra::settings_read::fleet_default_bool("inject.cut_marker"));
    if !enabled {
        return String::new();
    }
    let words: Vec<String> = match setting(settings, "inject.cut_exception_words").and_then(Value::as_array) {
        Some(arr) => arr
            .iter()
            .filter_map(Value::as_str)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect(),
        None => fleetd_infra::settings_read::fleet_default_words("inject.cut_exception_words"),
    };
    let clean = shown.trim_end_matches('…').trim_end();
    if !full_text.starts_with(clean) {
        return String::new();
    }
    let rest = full_text[clean.len()..].trim();
    if rest.is_empty() {
        return String::new();
    }
    let count = count_sentences(rest);
    let plural = if count == 1 { "" } else { "s" };
    match find_exception_word(rest, &words) {
        Some(word) => format!(" [cut +{count} sentence{plural}: exception '{word}']"),
        None => format!(" [cut +{count} sentence{plural}]"),
    }
}

fn cut_to_cap(line: &str, cap: usize) -> String {
    if line.chars().count() <= cap {
        return line.to_string();
    }
    let keep = cap.saturating_sub(1);
    let mut slice: String = line.chars().take(keep).collect();
    if let Some(sp) = slice.rfind(' ') {
        if sp > slice.len() / 2 {
            slice.truncate(sp);
        }
    }
    let trimmed = slice.trim_end().trim_end_matches([',', ';', ':']);
    format!("{trimmed}…")
}

pub(crate) fn pointer_line(entry: &StoreEntry, settings: &Settings) -> String {
    let tag = entry_tag(entry);
    let gloss = entry.gloss.trim();
    let cap = pointer_gloss_chars(settings);
    let tail = if !gloss.is_empty() && gloss.chars().count() <= cap {
        format!(" {gloss}")
    } else {
        String::new()
    };
    let sep = if tag.is_empty() { "" } else { " " };
    format!("{}{tag}{sep}{}:{tail}", provisional_prefix(entry), entry.id)
}

/// Format one JIT store entry respecting `inject.entry_render`, `inject.pointer_gloss_chars`,
/// `inject.jit_entry_chars`, `inject.cut_marker`, and `inject.cut_exception_words`.
pub(crate) fn render_jit_entry(
    entry: &StoreEntry,
    settings: &Settings,
    already_in_context: bool,
) -> String {
    let is_routed = !routes(&entry.keywords).is_empty();
    if already_in_context && !is_routed && entry_render(settings) == "pointer" {
        return pointer_line(entry, settings);
    }
    let gloss = entry.gloss.trim();
    if !gloss.is_empty() {
        return cut_to_cap(gloss, LINE_CAP);
    }
    let full = entry.statement.trim();
    let cap = jit_entry_chars(settings);
    let body = first_sentence(full);
    let mut mark = cut_mark(settings, full, body);
    if body.chars().count() + mark.chars().count() <= cap {
        return format!("{body}{mark}");
    }
    let mut out = body.to_string();
    for _ in 0..3 {
        let room = cap.saturating_sub(mark.chars().count()).max(FIRST_SENTENCE_MIN + 1);
        out = cut_to_cap(body, room);
        mark = cut_mark(settings, full, &out);
        if out.chars().count() + mark.chars().count() <= cap {
            break;
        }
    }
    if out.chars().count() + mark.chars().count() <= cap {
        format!("{out}{mark}")
    } else {
        cut_to_cap(&out, cap)
    }
}

/// Parse `inject.window_cap_ladder` into `[(window_tokens, cap_bytes)]` sorted largest-window first.
pub(crate) fn window_tiers(settings: &Settings) -> Vec<(i64, usize)> {
    let Some(arr) = setting(settings, "inject.window_cap_ladder").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in arr {
        let Some(text) = item.as_str() else { continue };
        let Some((left, right)) = text.split_once(':') else { continue };
        let (Ok(win), Ok(cap)) = (left.trim().parse::<i64>(), right.trim().parse::<usize>()) else {
            continue;
        };
        out.push((win, cap));
    }
    out.sort_by_key(|a| std::cmp::Reverse(a.0));
    out
}

/// Resolve the seat's context window tokens from `<global_dir>/.state/autofold-fill.json`,
/// falling back to `seat.model_windows` for `FLEET_MODEL_FAMILY` / seat record if present.
/// Unreadable or unknown -> None (keeps flat arrival cap unchanged).
pub(crate) fn seat_window_tokens(
    global_dir: &Path,
    settings: &Settings,
    environ: &BTreeMap<String, String>,
    seat: Option<&str>,
) -> Option<i64> {
    if let Some(seat) = seat.filter(|s| !s.is_empty()) {
        let fill_path = global_dir.join(".state").join("autofold-fill.json");
        if let Ok(bytes) = read_regular(&fill_path) {
            if let Ok(Value::Object(doc)) = serde_json::from_slice::<Value>(&bytes) {
                if let Some(win) = doc
                    .get(seat)
                    .and_then(Value::as_object)
                    .and_then(|r| r.get("window"))
                    .and_then(Value::as_i64)
                    .filter(|&w| w > 0)
                {
                    return Some(win);
                }
            }
        }
    }
    let arr = setting(settings, "seat.model_windows").and_then(Value::as_array)?;
    let lookup = |model: &str| {
        let model = model.trim();
        if model.is_empty() {
            return None;
        }
        let mut found = None;
        for item in arr {
            let Some(word) = item.as_str() else { continue };
            let Some((k, v)) = word.split_once('=') else { continue };
            if k.trim().eq_ignore_ascii_case(model) {
                if let Ok(n) = v.trim().parse::<i64>() {
                    if n > 0 {
                        found = Some(n);
                    }
                }
            }
        }
        found
    };
    environ
        .get("FLEET_MODEL_ID")
        .and_then(|m| lookup(m))
        .or_else(|| environ.get("FLEET_MODEL_FAMILY").and_then(|m| lookup(m)))
}

/// Narrow or widen `flat` to the tier the seat's context window reaches (`inject.window_cap_ladder`).
pub(crate) fn window_cap(settings: &Settings, seat_window: Option<i64>, flat: usize) -> usize {
    let Some(window) = seat_window.filter(|&w| w > 0) else {
        return flat;
    };
    let tiers = window_tiers(settings);
    if tiers.is_empty() {
        return flat;
    }
    for &(need, cap) in &tiers {
        if window >= need {
            return cap;
        }
    }
    tiers.last().map_or(flat, |&(_, cap)| cap)
}

pub(crate) fn seat_prose_budget(
    global_dir: &Path,
    settings: &Settings,
    environ: &BTreeMap<String, String>,
    seat: Option<&str>,
) -> Option<usize> {
    let words: Vec<(String, usize)> = setting(settings, "inject.prose_budget_by")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter_map(|w| w.split_once('='))
        .filter_map(|(k, v)| Some((k.trim().to_ascii_lowercase(), v.trim().parse::<usize>().ok().filter(|n| *n > 0)?)))
        .collect();
    let named = |name: &str| {
        let name = name.trim().to_ascii_lowercase();
        words.iter().find(|(k, _)| !name.is_empty() && *k == name).map(|(_, n)| *n)
    };
    seat.and_then(named)
        .or_else(|| environ.get("FLEET_MODEL_ID").and_then(|m| named(m)))
        .or_else(|| environ.get("FLEET_MODEL_FAMILY").and_then(|m| named(m)))
        .or_else(|| {
            seat_window_tokens(global_dir, settings, environ, seat).map(|w| window_cap(settings, Some(w), usize::MAX))
        })
        .filter(|n| *n > 0 && *n != usize::MAX)
}

/// Whether this prompt runs under the lean profile (`FLEET_PROFILE=lean`, else `<home>/.fab/_global/profile` == "lean").
pub(crate) fn is_lean_profile(environ: &BTreeMap<String, String>, home: Option<&str>) -> bool {
    if let Some(val) = environ.get("FLEET_PROFILE") {
        return val.trim() == "lean";
    }
    let Some(home) = home.filter(|s| !s.is_empty()) else {
        return false;
    };
    let path = Path::new(home).join(".fab").join("_global").join("profile");
    match read_regular(&path) {
        Ok(bytes) => String::from_utf8(bytes)
            .ok()
            .and_then(|s| s.lines().next().map(|l| l.trim() == "lean"))
            .unwrap_or(false),
        Err(_) => false,
    }
}

/// Line kinds kept under the lean profile (`inject.lean_keeps`, else its shipped default).
/// Returns `None` outside lean (every kind rides).
pub(crate) fn lean_keeps(
    settings: &Settings,
    environ: &BTreeMap<String, String>,
    home: Option<&str>,
) -> Option<BTreeSet<String>> {
    if !is_lean_profile(environ, home) {
        return None;
    }
    let allowed: BTreeSet<&str> = LINE_KINDS.iter().copied().collect();
    let keep: BTreeSet<String> = match setting(settings, "inject.lean_keeps").and_then(Value::as_array) {
        Some(arr) => arr
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|w| allowed.contains(*w))
            .map(str::to_string)
            .collect(),
        None => ["store", "posture", "reflex", "state"].into_iter().map(str::to_string).collect(),
    };
    Some(keep)
}

/// What one prompt's text is held to: the seat's own word (`inject.seat_keeps`, fleetd_infra::seatkeeps), which is its
/// whole list; for a seat with no word, the lean profile's [`lean_keeps`], which speaks only of [`LINE_KINDS`].
pub(crate) struct Keeps {
    seat: Option<BTreeSet<String>>,
    lean: Option<BTreeSet<String>>,
}

impl Keeps {
    pub(crate) fn keeps(&self, kind: &str) -> bool {
        match &self.seat {
            Some(kept) => kept.contains(kind),
            None => !LINE_KINDS.contains(&kind) || self.lean.as_ref().is_none_or(|kept| kept.contains(kind)),
        }
    }

    /// Whether the seat has a word: the away notice is said to it whatever the word holds.
    pub(crate) fn by_seat(&self) -> bool {
        self.seat.is_some()
    }
}

/// `seat_words` is the live `inject.seat_keeps`, so a word set now holds the next prompt.
pub(crate) fn keeps(
    settings: &Settings,
    seat_words: Option<&Value>,
    environ: &BTreeMap<String, String>,
    home: Option<&str>,
    seat: Option<&str>,
) -> Keeps {
    Keeps { seat: fleetd_infra::seatkeeps::of_value(seat_words, seat), lean: lean_keeps(settings, environ, home) }
}
