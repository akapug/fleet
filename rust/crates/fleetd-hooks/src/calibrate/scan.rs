
use super::propose::StoreSnap;
use super::{
    append_jsonl, has_val, jbool, jf64, jstr, now_epoch_f64, read_json_or, sha256_hex,
    write_json_atomic, Cfg, BLOCK, CLI_NAMES, STEER, WHISPER,
};
use fleetd_infra::fs::{open_no_follow, read_regular, replace_atomic, ReplaceOptions};
use fleetd_infra::regex::{python as py_regex, Regex};
use fleetd_infra::time::days_from_civil;
use serde_json::{json, Map, Value};
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

const CORRECTION_OPENERS: [&str; 7] = ["no", "nope", "stop", "never", "wrong", "don't", "dont"];
/// Command pass-flag regexes that mark a retried block as overridden legitimately.
const DEFAULT_PASS_PATTERNS: [&str; 5] = [
    r"\bFLEET_[A-Z0-9_]*(?:SKIP|BYPASS|ALLOW|FORCE|OK)[A-Z0-9_]*=",
    r"--force\b", r"--no-verify\b", r"--reason\b", r"--i-know\b",
];
/// Prompt openers and phrases that mark an inferred owner correction.
const DEFAULT_CORRECTION_WORDS: [&str; 13] = [
    "no", "nope", "why did you", "why are you", "stop", "again",
    "i told you", "i said", "wrong", "don't", "dont", "not what i", "never",
];
/// Transcript root templates scanned by calibration.
const ROOTS: [&str; 1] = ["{fleet}/fleet-claude-home/projects"];
/// Number of subsequent tool calls observed after a firing to label its outcome.
const WINDOW_CALLS: usize = 5;
/// Token Jaccard overlap threshold for judging a retried command as the same words.
const SAME_WORDS_OVERLAP: f64 = 0.6;
/// Character cap on prompt excerpts stored for replay cases.
const CASE_CHARS: usize = 40;
/// Maximum bag-of-words entries retained per transcript turn for similarity matching.
const BAG_WORDS: usize = 2000;
/// Turns looked back from a correction to attribute missed rules.
const MISS_LOOKBACK_TURNS: usize = 3;
/// Maximum missed rules attributed to a single owner correction.
const MISS_RULES_PER_CORRECTION: usize = 2;
/// Whether owner corrections are appended to the corrections census ledger.
const CORRECTIONS_CENSUS: bool = true;
/// Trailing seconds of a live transcript held open before finalising pending labels.
const OPEN_WINDOW_S: f64 = 1800.0;
/// Seconds scanned before a label's timestamp when relabelling block outcomes.
const RELABEL_LEAD_S: f64 = 120.0;
/// Seconds scanned after a label's timestamp when relabelling block outcomes.
const RELABEL_TAIL_S: f64 = 1800.0;
/// What this pass drops beyond the shared masker: any 32-character run, short keys, and a secret said in words.
const SECRETISH_RE: &str = r#"(sk-[A-Za-z0-9]{8,}|gh[pousr]_[A-Za-z0-9]{8,}|AKIA[0-9A-Z]{8,}|[A-Za-z0-9+/=_-]{32,}|(?i:password|passwd|passphrase|secret|token|api[ _-]?key|bearer)["'\\]*\s*(?:[:=]|(?:is|was)\b))"#;

struct Patterns {
    store_line: Regex, debug_head: Regex, debug_fired: Regex, store_in_note: Regex,
    note: Regex, refusal: Regex, word: Regex, secretish: Regex, quoted: Regex,
    hole: Regex, store_get: Regex, pass: Option<Regex>,
}

impl Patterns {
    fn new() -> Self {
        Self {
            store_line: py_regex(r"^(PREMISE|PRIOR|MOVE|HEURISTIC|TERM|LEXICON|REF|REFERENCE|CAPABILITY)(?: [0-9.]+)? ([a-z0-9][a-z0-9._-]{5,}):").expect("re"),
            debug_head: py_regex(r"^\[fleet whisper.debug\]").expect("re"),
            debug_fired: py_regex(r"^\+ (?:[a-z]+:)?([a-z0-9][a-z0-9._:-]{3,})\s+(?:word:([^\s]+)|(\S+))").expect("re"),
            store_in_note: py_regex(r"\b(PREMISE|PRIOR|MOVE|HEURISTIC|TERM|LEXICON|REF|REFERENCE|CAPABILITY)(?: [0-9.]+)? ([a-z0-9][a-z0-9._-]{5,}):").expect("re"),
            note: py_regex(r"^\[fleet(?: ([a-z0-9-]+))?\]\s*(.*)").expect("re"),
            refusal: py_regex(r"(?s)\[fleet ([a-z0-9-]+)\][^A-Za-z]*(BLOCKED|REFUSED|refused)?:?\s*(.*)").expect("re"),
            word: py_regex(r"[a-z][a-z0-9_-]*").expect("re"),
            secretish: py_regex(SECRETISH_RE).expect("re"),
            quoted: py_regex(r"`([^`\n]{1,240})`").expect("re"),
            hole: py_regex(r"<[^<>\n]*>").expect("re"),
            store_get: py_regex(r"\bstore\s+get\b").expect("re"),
            pass: py_regex(&DEFAULT_PASS_PATTERNS.join("|")).ok(),
        }
    }
}

/// Whether a text holds something that looks like a secret: this pass's own pattern, or anything the one masker
/// (`fleetd_infra::mask`) would hide. A false hit costs an excerpt, a miss writes a key to disk.
pub(crate) fn is_secretish(text: &str) -> bool {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| py_regex(SECRETISH_RE).expect("re")).is_match(text) || fleetd_infra::mask::mask_text(text) != text
}

pub(crate) fn line_time(raw: &[u8]) -> Option<i64> {
    let needle = b"\"timestamp\":";
    let mut start = 0;
    while let Some(rel) = raw[start..].windows(needle.len()).position(|w| w == needle) {
        let mut p = start + rel + needle.len();
        while p < raw.len() && raw[p].is_ascii_whitespace() { p += 1; }
        if p + 20 <= raw.len() && raw[p] == b'"' {
            let s = &raw[p + 1..p + 20];
            if s[4] == b'-' && s[7] == b'-' && s[10] == b'T' && s[13] == b':' && s[16] == b':'
                && [0, 1, 2, 3, 5, 6, 8, 9, 11, 12, 14, 15, 17, 18].iter().all(|&i| s[i].is_ascii_digit())
            {
                let d2 = |i: usize| ((s[i] - b'0') as i64) * 10 + (s[i + 1] - b'0') as i64;
                let (y, mo, d, h, mi, sec) = (d2(0) * 100 + d2(2), d2(5), d2(8), d2(11), d2(14), d2(17));
                if (1..=12).contains(&mo) && (1..=31).contains(&d) && (0..=23).contains(&h) && (0..=59).contains(&mi) && (0..=59).contains(&sec) {
                    return Some(days_from_civil(y, mo, d) * 86400 + h * 3600 + mi * 60 + sec);
                }
            }
        }
        start = p;
    }
    None
}

fn split_segments(command: &str) -> Vec<&str> {
    let (mut out, b, mut seg_start, mut i) = (Vec::new(), command.as_bytes(), 0, 0);
    while i < b.len() {
        if (b[i] == b'&' || b[i] == b'|') && b.get(i + 1) == Some(&b[i]) {
            out.push(&command[seg_start..i]);
            i += 2;
            seg_start = i;
        } else if b[i] == b';' || b[i] == b'|' {
            out.push(&command[seg_start..i]);
            i += 1;
            seg_start = i;
        } else {
            i += 1;
        }
    }
    out.push(&command[seg_start..]);
    out
}

fn is_wrapper_or_flag(tok: &str) -> bool {
    if tok.contains('=') || tok.starts_with('-')
        || matches!(tok, "sudo" | "env" | "nice" | "timeout" | "time" | "nohup" | "exec")
    { return true; }
    let b = tok.as_bytes();
    if b.is_empty() { return false; }
    let digits = if matches!(b[b.len() - 1], b's' | b'm' | b'h') { &b[..b.len() - 1] } else { b };
    !digits.is_empty() && digits.iter().all(u8::is_ascii_digit)
}

fn is_prog_token(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn basename(s: &str) -> &str { s.rsplit('/').next().unwrap_or(s) }

fn program_words(command: &str, n: usize) -> Vec<String> {
    for seg in split_segments(command) {
        let mut toks: Vec<&str> = seg.split_whitespace().collect();
        while toks.first().is_some_and(|t| is_wrapper_or_flag(t)) { toks.remove(0); }
        if toks.first().is_some_and(|&t| t != "cd") {
            return toks.into_iter().take(n).map(basename).filter(|w| is_prog_token(w)).map(str::to_string).collect();
        }
    }
    Vec::new()
}

fn skeleton(command: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for seg in split_segments(command) {
        let mut toks: Vec<&str> = seg.split_whitespace().collect();
        while toks.first().is_some_and(|t| is_wrapper_or_flag(t)) { toks.remove(0); }
        if let Some(&first) = toks.first().filter(|&&t| t != "cd") {
            let name = basename(first);
            if is_prog_token(name) { out.insert(name.to_ascii_lowercase()); }
        }
    }
    out
}

fn act_of(tool: &str, words: &[String], pat: &Patterns) -> Option<String> {
    if matches!(tool, "Agent" | "Task") { return Some("spawn".into()); }
    if !matches!(tool, "Bash" | "Monitor") || words.is_empty() { return None; }
    let first = words[0].to_ascii_lowercase();
    let fb = first.as_bytes();
    if fb.is_empty() || fb.len() > 32 || !fb[0].is_ascii_lowercase()
        || !fb[1..].iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'_' || *c == b'-')
    { return None; }
    let second = words.get(1).map(|w| w.to_ascii_lowercase()).filter(|w| {
        let b = w.as_bytes();
        (2..=25).contains(&b.len()) && b[0].is_ascii_lowercase()
            && b[1..].iter().all(|c| c.is_ascii_lowercase() || *c == b'-') && !pat.secretish.is_match(w)
    }).unwrap_or_default();
    if CLI_NAMES.contains(&first.as_str()) {
        (!second.is_empty()).then(|| format!("fleet.{second}"))
    } else if second.is_empty() {
        Some(format!("cmd.{first}"))
    } else {
        Some(format!("cmd.{first}.{second}"))
    }
}

fn slug_text(text: &str, n: usize, pat: &Patterns) -> String {
    let (mut norm, mut in_d) = (String::with_capacity(text.len()), false);
    for ch in text.chars() {
        if ch.is_ascii_digit() { if !in_d { norm.push('n'); in_d = true; } }
        else { in_d = false; norm.push(ch.to_ascii_lowercase()); }
    }
    let words: Vec<&str> = pat.word.find_iter(&norm).take(n).map(|m| m.as_str()).collect();
    if words.is_empty() { "note".into() } else { words.join("-") }
}

/// How far a transcript's hook record and the fire log's line for the same prompt may lie apart, in seconds.
const SENT_JOIN_S: f64 = 30.0;

const MAX_SCAN_LINE_BYTES: usize = 16 * 1024 * 1024;
const MAX_WALK_DEPTH: usize = 32;

fn excerpt(text: &str, word: &str, chars: usize) -> Option<String> {
    if word.is_empty() || text.is_empty() { return None; }
    let (low, wlow) = (text.to_lowercase(), word.to_lowercase());
    let char_idx = low[..low.find(&wlow)?].chars().count();
    let t_chars: Vec<char> = text.chars().collect();
    let start = char_idx.min(t_chars.len()).saturating_sub(chars.saturating_sub(wlow.chars().count()) / 2);
    let end = start.saturating_add(chars).min(t_chars.len());
    let raw_slice: String = t_chars[start..end].iter().collect();
    let cut: String = raw_slice.split_whitespace().collect::<Vec<_>>().join(" ");
    let wide_end = start.saturating_add(chars).saturating_add(160).min(t_chars.len());
    let wide: String = t_chars[start.saturating_sub(160)..wide_end].iter().collect();
    (!cut.is_empty() && !is_secretish(&wide)).then(|| cut.chars().take(chars).collect())
}

fn short_digest(word: &str) -> String { sha256_hex(word)[..12].to_string() }

fn bag_of(text: &str, max_words: usize) -> Vec<String> {
    if max_words == 0 { return Vec::new(); }
    text.split_whitespace().map(short_digest).collect::<BTreeSet<_>>().into_iter().take(max_words).collect()
}

fn named_rewrite(text: &str, pat: &Patterns) -> Vec<String> {
    let mut out = BTreeSet::new();
    for cap in pat.quoted.captures_iter(text) {
        let Some(span) = cap.get(1).map(|m| m.as_str()) else { continue; };
        let cleaned = pat.hole.replace_all(span, " ");
        let words: Vec<&str> = cleaned.split_whitespace().filter(|w| w.chars().any(char::is_alphanumeric) || *w == "--").collect();
        for (i, w) in words.iter().enumerate() {
            if i == 0 || w.ends_with(':') || w.starts_with('-') { out.insert(short_digest(w)); }
        }
    }
    out.into_iter().collect()
}

fn complied(fix: &[String], before: &[String], after: &HashSet<&str>) -> bool {
    let bset: HashSet<&str> = before.iter().map(String::as_str).collect();
    fix.iter().any(|d| after.contains(d.as_str()) && !bset.contains(d.as_str()))
}

fn command_facts(command: &str, pat: &Patterns) -> Value {
    let words: Vec<String> = command.split_whitespace().map(sha256_hex).collect::<BTreeSet<_>>().into_iter().collect();
    let prog: Vec<String> = skeleton(command).into_iter().map(|w| sha256_hex(&w)).collect::<BTreeSet<_>>().into_iter().collect();
    json!({ "exact": sha256_hex(command), "words": words, "prog": prog, "pass": pat.pass.as_ref().is_some_and(|re| re.is_match(command)) })
}

fn cmd_of(tin: &Map<String, Value>) -> String {
    ["command", "file_path", "skill", "description"].iter()
        .find_map(|k| tin.get(*k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string))
        .unwrap_or_default()
}

fn body_of(name: &str, tin: &Map<String, Value>) -> String {
    if matches!(name, "Agent" | "Task") {
        format!("{}\n{}", tin.get("description").and_then(Value::as_str).unwrap_or(""), tin.get("prompt").and_then(Value::as_str).unwrap_or(""))
    } else {
        cmd_of(tin)
    }
}

fn arrival_kind(text: &str) -> &'static str {
    let head: String = text.trim_start().chars().take(40).collect();
    if head.is_empty() || head.starts_with('<') || head.starts_with("[fleet") || head.starts_with("[SYSTEM")
        || head.starts_with("Base directory") || head.starts_with("Caveat:") || head.contains("<task-notification")
    { "machine" } else { "typed" }
}

fn is_corr_char(c: char) -> bool { c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' }

fn strong_correction(head_lower: &str, corr_words: &[String]) -> bool {
    let mut matches: Vec<(usize, &str)> = Vec::new();
    for w in corr_words.iter().filter(|w| !w.is_empty()) {
        let mut from = 0;
        while let Some(rel) = head_lower[from..].find(w.as_str()) {
            let (start, end) = (from + rel, from + rel + w.len());
            if head_lower[..start].chars().next_back().is_none_or(|c| !is_corr_char(c))
                && head_lower[end..].chars().next().is_none_or(|c| !is_corr_char(c))
            {
                matches.push((start, w.as_str()));
            }
            from = start + w.chars().next().map_or(1, char::len_utf8);
        }
    }
    matches.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.len().cmp(&a.1.len())));
    for (start, word) in matches {
        if word.contains(' ') { return true; }
        if !CORRECTION_OPENERS.contains(&word) { continue; }
        let sent_start = head_lower[..start].rfind(['.', '!', '?', '\n']).map_or(0, |idx| idx + 1);
        if head_lower[sent_start..start].chars().count() <= 4 { return true; }
    }
    false
}

fn read_line_bounded<R: BufRead>(reader: &mut R, out: &mut Vec<u8>) -> std::io::Result<(usize, bool)> {
    out.clear();
    let mut total = 0usize;
    loop {
        let buf = reader.fill_buf()?;
        if buf.is_empty() { return Ok((total, false)); }
        let (take, done) = match buf.iter().position(|&b| b == b'\n') {
            Some(p) => (p + 1, true),
            None => (buf.len(), false),
        };
        if out.len() < MAX_SCAN_LINE_BYTES {
            let room = MAX_SCAN_LINE_BYTES - out.len();
            out.extend_from_slice(&buf[..take.min(room)]);
        }
        reader.consume(take);
        total = total.saturating_add(take);
        if done { return Ok((total, true)); }
    }
}

fn first_offset(fh: &mut std::fs::File, since: i64) -> u64 {
    let Ok(mut hi) = fh.seek(SeekFrom::End(0)) else { return 0; };
    let (mut lo, mut buf) = (0u64, Vec::new());
    while hi.saturating_sub(lo) > 65536 {
        let mid = lo + (hi - lo) / 2;
        if fh.seek(SeekFrom::Start(mid)).is_err() { return lo; }
        let mut reader = BufReader::new(&mut *fh);
        if read_line_bounded(&mut reader, &mut buf).is_err() { return lo; }
        let Ok(start) = reader.stream_position() else { return lo; };
        let mut at = None;
        for _ in 0..64 {
            let Ok((n, _)) = read_line_bounded(&mut reader, &mut buf) else { break; };
            if n == 0 { break; }
            at = line_time(&buf);
            if at.is_some() { break; }
        }
        if at.is_none_or(|t| t >= since) { hi = mid; } else { lo = start; }
    }
    lo
}

fn walk_jsonl(dir: &Path, out: &mut Vec<PathBuf>) {
    walk_jsonl_depth(dir, out, 0);
}

fn walk_jsonl_depth(dir: &Path, out: &mut Vec<PathBuf>, depth: usize) {
    if depth >= MAX_WALK_DEPTH { return; }
    let Ok(rd) = std::fs::read_dir(dir) else { return; };
    let mut files: std::collections::BTreeMap<String, PathBuf> = std::collections::BTreeMap::new();
    for entry in rd.flatten() {
        let p = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&p) else { continue; };
        if meta.file_type().is_symlink() { continue; }
        if meta.is_dir() {
            walk_jsonl_depth(&p, out, depth + 1);
        } else if let Some(stem) = p.file_name().and_then(|n| n.to_str()).and_then(fleetd_infra::transcript::stem) {
            if !fleetd_infra::transcript::is_packed(&p) || !files.contains_key(stem) {
                files.insert(stem.to_owned(), p);
            }
        }
    }
    out.extend(files.into_values());
}

fn transcript_files(cfg: &Cfg) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for raw in ROOTS {
        walk_jsonl(&cfg.expand(raw), &mut out);
    }
    out.sort();
    out
}

fn safe_call(mut c: Value, pat: &Patterns) -> Value {
    if let Some(obj) = c.as_object_mut() {
        if let Some(cmd_str) = obj.get("cmd").and_then(Value::as_str).map(str::to_string) {
            let name = obj.get("name").and_then(Value::as_str).unwrap_or("").to_string();
            let words = if matches!(name.as_str(), "Bash" | "Monitor") { program_words(&cmd_str, 2) } else { vec![name.clone()] };
            obj.entry("act").or_insert_with(|| act_of(&name, &words, pat).map_or(Value::Null, Value::String));
            obj.insert("prog".into(), json!(words.iter().map(|w| sha256_hex(&w.to_ascii_lowercase())).collect::<Vec<_>>()));
            obj.insert("shape".into(), json!(words.into_iter().take(1).collect::<Vec<_>>()));
            obj.insert("cmd".into(), command_facts(&cmd_str, pat));
        }
        if !obj.get("prog").is_some_and(Value::is_array) { obj.insert("prog".into(), json!([])); }
    }
    c
}

struct Session {
    session: String, project: String, turn: i64, saw_assistant: bool,
    pending: Vec<Value>, calls: VecDeque<(String, Value)>,
    fired_turns: VecDeque<(i64, HashSet<String>)>, prompt: String,
    kind: Option<String>, lookback_max: usize,
}

impl Session {
    fn new(path: &Path, held: Option<&Value>, lookback: usize, pat: &Patterns) -> Self {
        let fname = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let session = fleetd_infra::transcript::stem(fname).unwrap_or(fname).to_string();
        let parent = path.parent();
        let mut project = parent.and_then(|p| p.file_name()).and_then(|n| n.to_str()).unwrap_or("").to_string();
        if project == "subagents" {
            project = parent.and_then(Path::parent).and_then(Path::parent)
                .and_then(|p| p.file_name()).and_then(|n| n.to_str()).unwrap_or("").to_string();
        }
        let mut s = Self {
            session, project, turn: 0, saw_assistant: false, pending: Vec::new(),
            calls: VecDeque::new(), fired_turns: VecDeque::new(), prompt: String::new(),
            kind: None, lookback_max: lookback + 1,
        };
        if let Some(h) = held.and_then(Value::as_object) {
            s.turn = h.get("turn").and_then(Value::as_i64).unwrap_or(0);
            let hcalls = h.get("calls").and_then(Value::as_array);
            s.saw_assistant = h.get("saw_assistant").and_then(Value::as_bool).unwrap_or(false) || hcalls.is_some_and(|a| !a.is_empty());
            s.kind = h.get("kind").and_then(Value::as_str).map(str::to_string);
            for c in hcalls.into_iter().flatten() {
                let sc = safe_call(c.clone(), pat);
                if let Some(id) = sc.get("id").and_then(Value::as_str) { s.insert_call(id.to_string(), sc); }
            }
            for p in h.get("pending").and_then(Value::as_array).into_iter().flatten() {
                let mut p = p.clone();
                if let Some(po) = p.as_object_mut() {
                    let tstrs: Vec<String> = po.remove("text").and_then(|v| v.as_array().cloned())
                        .map(|a| a.into_iter().filter_map(|x| x.as_str().map(str::to_string)).collect()).unwrap_or_default();
                    po.entry("spoke").or_insert_with(|| json!(!tstrs.is_empty()));
                    let bare = po.get("rule").and_then(Value::as_str).map(|r| r.split_once(':').map_or(r, |(_, b)| b)).unwrap_or("").to_string();
                    let named = tstrs.iter().any(|t| t.contains(&bare));
                    po.entry("named").or_insert_with(|| json!(named));
                    if let Some(acmd_s) = po.get("acmd").and_then(Value::as_str).map(str::to_string) {
                        let old_p: Vec<String> = po.get("prog").and_then(Value::as_array)
                            .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default();
                        po.insert("shape".into(), json!(old_p.iter().take(1).cloned().collect::<Vec<_>>()));
                        po.insert("prog".into(), json!(old_p.iter().map(|w| sha256_hex(&w.to_ascii_lowercase())).collect::<Vec<_>>()));
                        po.insert("acmd".into(), command_facts(&acmd_s, pat));
                    }
                    if !po.get("prog").is_some_and(Value::is_array) { po.insert("prog".into(), json!([])); }
                    if let Some(pcs) = po.get_mut("calls").and_then(Value::as_array_mut) {
                        for pc in pcs.iter_mut() {
                            let sc = safe_call(pc.clone(), pat);
                            if let Some(id) = sc.get("id").and_then(Value::as_str) {
                                *pc = if let Some(ex) = s.get_call(id) { ex.clone() } else { s.insert_call(id.to_string(), sc.clone()); sc };
                            }
                        }
                    }
                }
                s.pending.push(p);
            }
            for item in h.get("fired_turns").and_then(Value::as_array).into_iter().flatten() {
                if let Some(pair) = item.as_array() {
                    if let (Some(t), Some(ids)) = (pair.first().and_then(Value::as_i64), pair.get(1).and_then(Value::as_array)) {
                        s.push_fired_turn(t, ids.iter().filter_map(Value::as_str).map(str::to_string).collect());
                    }
                }
            }
        }
        s
    }

    fn insert_call(&mut self, id: String, call: Value) {
        if let Some((_, slot)) = self.calls.iter_mut().find(|(k, _)| k == &id) { *slot = call; return; }
        self.calls.push_back((id, call));
        while self.calls.len() > 256 { self.calls.pop_front(); }
    }

    fn get_call(&self, id: &str) -> Option<&Value> { self.calls.iter().rev().find(|(k, _)| k == id).map(|(_, v)| v) }

    fn update_call_result(&mut self, id: &str, ok: bool, refused: bool) -> Option<Value> {
        let mut updated = None;
        for (k, c) in &mut self.calls {
            if k == id {
                if let Some(o) = c.as_object_mut() { o.insert("ok".into(), json!(ok)); o.insert("refused".into(), json!(refused)); }
                updated = Some(c.clone());
                break;
            }
        }
        for p in &mut self.pending {
            if let Some(pcs) = p.get_mut("calls").and_then(Value::as_array_mut) {
                for pc in pcs.iter_mut().filter(|pc| jstr(pc, "id") == id) {
                    if let Some(o) = pc.as_object_mut() { o.insert("ok".into(), json!(ok)); o.insert("refused".into(), json!(refused)); }
                }
            }
        }
        updated
    }

    fn push_fired_turn(&mut self, turn: i64, ids: HashSet<String>) {
        self.fired_turns.push_back((turn, ids));
        while self.fired_turns.len() > self.lookback_max { self.fired_turns.pop_front(); }
    }
}

fn text_of(content: Option<&Value>, require_text_type: bool) -> String {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(arr)) => arr.iter().filter_map(|b| {
            let o = b.as_object()?;
            (!require_text_type || o.get("type").and_then(Value::as_str) == Some("text"))
                .then(|| o.get("text").and_then(Value::as_str).unwrap_or(""))
        }).collect::<Vec<_>>().join("\n"),
        _ => String::new(),
    }
}

/// A hook record's text: a string, or the strings of a list.
fn joined_text(v: Option<&Value>) -> String {
    match v {
        Some(Value::Array(arr)) => arr.iter().map(|c| c.as_str().map(str::to_string).unwrap_or_else(|| c.to_string())).collect::<Vec<_>>().join("\n"),
        Some(Value::String(st)) => st.clone(),
        _ => String::new(),
    }
}

struct Scanner<'a> {
    window: usize, overlap: f64, case_chars: usize, bag_words: usize,
    miss_lookback: i64, miss_rules_per_corr: usize, corr_words: Vec<String>,
    pat: Patterns, store: Option<&'a StoreSnap>, rows: Vec<Value>, corrections: Vec<Value>, census: bool,
    sent: HashMap<String, Vec<(f64, Vec<String>)>>, joined: HashSet<(String, u64)>,
}

impl<'a> Scanner<'a> {
    fn new(cfg: &Cfg, store: Option<&'a StoreSnap>) -> Self {
        Self {
            window: WINDOW_CALLS,
            overlap: SAME_WORDS_OVERLAP,
            case_chars: CASE_CHARS,
            bag_words: BAG_WORDS,
            miss_lookback: MISS_LOOKBACK_TURNS as i64,
            miss_rules_per_corr: MISS_RULES_PER_CORRECTION,
            corr_words: DEFAULT_CORRECTION_WORDS.iter().map(|w| w.to_lowercase()).collect(),
            pat: Patterns::new(), store, rows: Vec::new(), corrections: Vec::new(),
            census: CORRECTIONS_CENSUS,
            sent: super::fires::sent_hints(cfg), joined: HashSet::new(),
        }
    }

    fn feed(&mut self, s: &mut Session, raw: &[u8]) {
        let has = |n: &[u8]| raw.windows(n.len()).any(|w| w == n);
        if (has(b"\"hookEvent\":\"UserPromptSubmit\"") && has(b"\"stdout\"")) || has(b"\"hook_additional_context\"") {
            self.on_hook(s, raw);
        } else if has(b"\"type\":\"assistant\"") && (has(b"\"tool_use\"") || has(b"\"text\"")) {
            self.on_assistant(s, raw);
        } else if has(b"\"type\":\"user\"") {
            self.on_user(s, raw);
        }
    }

    fn on_hook(&mut self, s: &mut Session, raw: &[u8]) {
        let Ok(r) = serde_json::from_slice::<Value>(raw) else { return; };
        let Some(a) = r.get("attachment").and_then(Value::as_object) else { return; };
        let at = line_time(raw);
        let event = a.get("hookEvent").and_then(Value::as_str).unwrap_or("");
        let kind = a.get("type").and_then(Value::as_str).unwrap_or("");
        if event == "UserPromptSubmit" && matches!(kind, "hook_success" | "hook_additional_context") {
            let text = if kind == "hook_success" { a.get("stdout") } else { a.get("content") };
            self.on_whispers(s, &joined_text(text), at, kind == "hook_success");
        } else if kind == "hook_additional_context" && matches!(event, "PreToolUse" | "PostToolUse") {
            let text = joined_text(a.get("content"));
            self.on_steers(s, &text, a.get("toolUseID").and_then(Value::as_str), at, event);
        }
    }

    /// The fire log's line for the prompt this record answers: the nearest within [`SENT_JOIN_S`], and whether an
    /// earlier record already took it (several hooks answer one prompt).
    fn sent_at(&mut self, session: &str, at: Option<i64>) -> Option<(Vec<String>, bool)> {
        let at = at? as f64;
        let (t, ids) = self.sent.get(session)?.iter()
            .filter(|(t, _)| (t - at).abs() <= SENT_JOIN_S)
            .min_by(|a, b| (a.0 - at).abs().total_cmp(&(b.0 - at).abs()))?;
        let (t, ids) = (t.to_bits(), ids.clone());
        Some((ids, !self.joined.insert((session.to_string(), t))))
    }

    fn on_whispers(&mut self, s: &mut Session, out: &str, at: Option<i64>, plain_hook: bool) {
        let sent = self.sent_at(&s.session, at);
        if sent.as_ref().is_some_and(|(_, taken)| *taken) { return; }
        let (mut fired, mut cells, mut in_debug, mut past_pinned) = (Vec::<String>::new(), HashMap::<String, Vec<String>>::new(), false, false);
        for line in out.lines() {
            let t = line.trim();
            if self.pat.debug_head.is_match(t) { in_debug = true; continue; }
            if in_debug {
                if let Some(cap) = self.pat.debug_fired.captures(t) {
                    let g1 = cap.get(1).map_or("", |m| m.as_str());
                    if !g1.starts_with("reflex") && !g1.starts_with("steer") {
                        let id = g1.split_once(':').map_or(g1, |(_, rest)| rest).to_string();
                        fired.push(id.clone());
                        cells.insert(id, cap.get(2).map(|m| m.as_str().split(',').map(str::to_string).collect()).unwrap_or_default());
                    }
                    continue;
                }
                if !t.is_empty() && !t.starts_with('+') && !t.starts_with('-') && !t.starts_with("pinned") && !t.starts_with("withheld") {
                    in_debug = false;
                }
            }
            if t.starts_with("[fleet] full text") { past_pinned = true; continue; }
            if past_pinned {
                if let Some(id) = self.pat.store_line.captures(t).and_then(|c| c.get(2)).map(|m| m.as_str()) {
                    if !fired.iter().any(|x| x == id) { fired.push(id.to_string()); }
                }
            }
        }
        // The fire log says which hints were sent; the text above answers only where no line of it does.
        if let Some((ids, _)) = sent { fired = ids; }
        if fired.is_empty() && !plain_hook { return; }
        s.push_fired_turn(s.turn, fired.iter().cloned().collect());
        for ident in fired {
            let mut cell = cells.remove(&ident).unwrap_or_default();
            if cell.is_empty() { if let Some(st) = self.store { cell = st.probe_hits_for_id(&ident, &s.prompt); } }
            let ex = (s.kind.as_deref() == Some("typed")).then(|| cell.iter().find_map(|w| excerpt(&s.prompt, w, self.case_chars))).flatten();
            s.pending.push(json!({
                "rule": format!("store:{ident}"), "force": WHISPER, "t": at, "turn": s.turn,
                "cell": cell, "arrival": s.kind, "excerpt": ex, "calls": [], "spoke": false, "named": false
            }));
        }
    }

    fn on_steers(&mut self, s: &mut Session, text: &str, tool_id: Option<&str>, at: Option<i64>, event: &str) {
        let anchor = tool_id.and_then(|id| s.get_call(id)).cloned();
        let prog = anchor.as_ref().and_then(|a| a.get("prog")).cloned().unwrap_or_else(|| json!([]));
        let tool = anchor.as_ref().and_then(|a| a.get("name")).cloned().unwrap_or(Value::Null);
        for line in text.lines() {
            let Some(cap) = self.pat.note.captures(line.trim()) else { continue; };
            let tag = cap.get(1).map_or("", |m| m.as_str());
            if tag == "chat" { continue; }
            let body = cap.get(2).map_or("", |m| m.as_str());
            let rule = if let Some(sm) = self.pat.store_in_note.captures(body) {
                format!("store:{}", sm.get(2).map_or("", |m| m.as_str()))
            } else {
                format!("note:{}:{}", if tag.is_empty() { "fleet" } else { tag }, slug_text(body, 5, &self.pat))
            };
            let named: Vec<&str> = self.pat.quoted.captures_iter(body).filter_map(|c| c.get(1).map(|m| m.as_str())).collect();
            let mut adv = BTreeSet::new();
            if !named.is_empty() {
                for c in named { for m in self.pat.word.find_iter(&c.to_lowercase()) { adv.insert(sha256_hex(m.as_str())); } }
            } else {
                for m in self.pat.word.find_iter(&body.to_lowercase()) { if m.as_str().len() >= 4 { adv.insert(sha256_hex(m.as_str())); } }
            }
            for p in &mut s.pending {
                if jstr(p, "force") == STEER && jstr(p, "rule") == rule && p.get("prog") == Some(&prog) && p.get("anchor").and_then(Value::as_str) != tool_id {
                    if let Some(o) = p.as_object_mut() { o.insert("refired".into(), json!(true)); }
                }
            }
            s.pending.push(json!({
                "rule": rule, "force": STEER, "t": at, "turn": s.turn, "anchor": tool_id, "prog": prog,
                "tool": tool, "event": event, "calls": [], "advice": adv.into_iter().take(64).collect::<Vec<_>>(),
                "spoke": false, "named": false
            }));
        }
    }

    fn on_assistant(&mut self, s: &mut Session, raw: &[u8]) {
        let Ok(r) = serde_json::from_slice::<Value>(raw) else { return; };
        let Some(content) = r.get("message").and_then(|m| m.get("content")).and_then(Value::as_array) else { return; };
        s.saw_assistant = true;
        let empty = Map::new();
        for b in content.iter().filter_map(Value::as_object) {
            match b.get("type").and_then(Value::as_str) {
                Some("tool_use") => {
                    let tin = b.get("input").and_then(Value::as_object).unwrap_or(&empty);
                    let name = b.get("name").and_then(Value::as_str).unwrap_or("");
                    let cmd = cmd_of(tin);
                    let words = if matches!(name, "Bash" | "Monitor") { program_words(&cmd, 2) } else { vec![name.to_string()] };
                    let prog: Vec<String> = words.iter().map(|w| sha256_hex(&w.to_ascii_lowercase())).collect();
                    let named: Vec<String> = s.pending.iter().filter(|p| jstr(p, "force") == WHISPER)
                        .filter_map(|p| { let bare = jstr(p, "rule").split_once(':')?.1; cmd.contains(bare).then(|| bare.to_string()) }).collect();
                    let fetched = if self.pat.store_get.is_match(&cmd) { named.clone() } else { Vec::new() };
                    let cid = b.get("id").and_then(Value::as_str).unwrap_or("").to_string();
                    let act = act_of(name, &words, &self.pat);
                    let call = json!({
                        "id": cid, "name": name, "cmd": command_facts(&cmd, &self.pat), "prog": prog,
                        "bag": bag_of(&body_of(name, tin), self.bag_words),
                        "shape": words.into_iter().take(1).collect::<Vec<_>>(), "act": act,
                        "ok": Value::Null, "refused": false, "named": named, "fetched": fetched
                    });
                    s.insert_call(cid.clone(), call.clone());
                    for p in &mut s.pending {
                        if p.get("anchor").and_then(Value::as_str) != Some(cid.as_str()) {
                            if let Some(pcs) = p.get_mut("calls").and_then(Value::as_array_mut) { pcs.push(call.clone()); }
                        }
                    }
                }
                Some("text") => {
                    let txt = b.get("text").and_then(Value::as_str).unwrap_or("");
                    for p in &mut s.pending {
                        let bare = jstr(p, "rule").split_once(':').map_or(jstr(p, "rule"), |(_, x)| x);
                        let hit = !bare.is_empty() && txt.contains(bare);
                        if let Some(o) = p.as_object_mut() {
                            o.insert("spoke".into(), json!(true));
                            if hit { o.insert("named".into(), json!(true)); }
                        }
                    }
                }
                _ => {}
            }
        }
        self.close(s, false, false);
    }

    fn on_user(&mut self, s: &mut Session, raw: &[u8]) {
        let Ok(r) = serde_json::from_slice::<Value>(raw) else { return; };
        let content = r.get("message").and_then(|m| m.get("content"));
        let results: Vec<&Map<String, Value>> = content.and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_object).filter(|o| o.get("type").and_then(Value::as_str) == Some("tool_result")).collect())
            .unwrap_or_default();
        if !results.is_empty() {
            let at = line_time(raw);
            for b in results {
                let text = text_of(b.get("content"), false);
                let is_err = b.get("is_error").and_then(Value::as_bool).unwrap_or(false);
                let refused = is_err && text.chars().take(200).collect::<String>().contains("hook error") && text.contains("[fleet ");
                let call = b.get("tool_use_id").and_then(Value::as_str).and_then(|id| s.update_call_result(id, !is_err, refused));
                if refused { self.on_block(s, call.as_ref(), &text, at); }
            }
            self.close(s, false, false);
            return;
        }
        if jbool(&r, "isMeta") { return; }
        let text = text_of(content, true);
        if text.trim().is_empty() { return; }
        s.turn += 1;
        s.prompt = text.clone();
        s.kind = Some(arrival_kind(&text).to_string());
        self.close(s, true, false);
        let head120 = text.chars().take(120).collect::<String>().to_lowercase();
        if s.kind.as_deref() == Some("typed") && s.saw_assistant && strong_correction(&head120, &self.corr_words) {
            let at = line_time(raw);
            if self.census {
                // danger: secret: a secret written here lands on disk in corrections.jsonl and no product reads it back,
                // so the leak is never seen. The head is prompt text a seat typed; `is_secretish` answers only what the
                // one masker hides, so a short secret with no label ("use hunter2") passes it and would be written. No
                // version of this row carries prompt text: the count is the whole of what the census owes.
                self.corrections.push(json!({
                    "t": at, "session": s.session, "project": s.project, "turn": s.turn,
                }));
            }
            if self.store.is_some() {
                self.on_misses(s, &text, at);
            }
        }
    }

    fn on_block(&mut self, s: &mut Session, call: Option<&Value>, text: &str, at: Option<i64>) {
        let Some(cap) = self.pat.refusal.captures(text) else { return; };
        let rule = format!("guard:{}:{}", cap.get(1).map_or("", |m| m.as_str()), slug_text(cap.get(3).map_or("", |m| m.as_str()), 4, &self.pat));
        let get = |k: &str, d: Value| call.and_then(|c| c.get(k)).cloned().unwrap_or(d);
        s.pending.push(json!({
            "rule": rule, "force": BLOCK, "t": at, "turn": s.turn, "fix": named_rewrite(text, &self.pat),
            "abag": get("bag", json!([])), "anchor": get("id", Value::Null), "acmd": get("cmd", json!("")),
            "prog": get("prog", json!([])), "shape": get("shape", json!([])), "tool": get("name", Value::Null),
            "calls": [], "spoke": false, "named": false
        }));
    }

    fn on_misses(&mut self, s: &Session, text: &str, at: Option<i64>) {
        let Some(store) = self.store else { return; };
        let mut before = HashSet::new();
        for (turn, ids) in &s.fired_turns {
            let dt = s.turn - *turn;
            if dt > 0 && dt <= self.miss_lookback { for id in ids { before.insert(id.as_str()); } }
        }
        let precursor = s.calls.back().map(|(_, c)| c);
        for (entry, matched) in store.resolve(text, None).into_iter().take(self.miss_rules_per_corr) {
            if entry.id.is_empty() || before.contains(entry.id.as_str()) || !(matched.len() >= 2 || matched.iter().any(|m| m.contains(' '))) {
                continue;
            }
            let ex = matched.iter().find_map(|w| excerpt(text, w, self.case_chars));
            self.rows.push(json!({
                "t": at, "session": s.session, "project": s.project, "turn": s.turn,
                "rule": format!("store:{}", entry.id), "force": WHISPER, "label": "harmful-miss",
                "how": "INFERRED", "why": "correction-matched-rule-silent-before", "cell": matched, "excerpt": ex,
                "precursor": precursor.and_then(|c| c.get("shape")).cloned().unwrap_or_else(|| json!([])),
                "precursor_act": precursor.and_then(|c| c.get("act")).cloned().unwrap_or(Value::Null)
            }));
        }
    }

    fn close(&mut self, s: &mut Session, settle: bool, final_pass: bool) {
        let mut keep = Vec::new();
        for p in std::mem::take(&mut s.pending) {
            let calls = p.get("calls").and_then(Value::as_array);
            let clen = calls.map_or(0, Vec::len);
            let mut done = clen >= self.window || final_pass || (settle && clen > 0);
            if !done && jstr(&p, "force") == WHISPER && settle && p.get("turn").and_then(Value::as_i64).unwrap_or(0) < s.turn - 1 {
                done = true;
            }
            if done && !final_pass && !settle && calls.and_then(|cs| cs.last()).is_some_and(|c| !has_val(c, "ok")) {
                done = false;
            }
            if done { self.rows.push(self.label(s, &p)); } else { keep.push(p); }
        }
        s.pending = keep;
    }

    fn finish(&mut self, s: &mut Session, live_after: f64) {
        let mut keep = Vec::new();
        for p in std::mem::take(&mut s.pending) {
            if jf64(&p, "t").unwrap_or(0.0) < live_after { self.rows.push(self.label(s, &p)); } else { keep.push(p); }
        }
        s.pending = keep;
    }

    fn label(&self, s: &Session, p: &Value) -> Value {
        let force = jstr(p, "force");
        let (lbl, how, why) = match force {
            WHISPER => self.label_whisper(p),
            STEER => self.label_steer(p),
            BLOCK => self.label_block(p),
            _ => ("unknown", "MEASURED", "no-act-in-window"),
        };
        let mut row = Map::new();
        for (k, v) in [
            ("t", p.get("t").cloned().unwrap_or(Value::Null)), ("session", json!(s.session)),
            ("project", json!(s.project)), ("turn", p.get("turn").cloned().unwrap_or(Value::Null)),
            ("rule", p.get("rule").cloned().unwrap_or(Value::Null)), ("force", json!(force)),
            ("label", json!(lbl)), ("how", json!(how)), ("why", json!(why)),
        ] { row.insert(k.into(), v); }
        for k in ["cell", "excerpt", "arrival", "tool"] {
            if let Some(v) = p.get(k) {
                let ok = match v { Value::Null => false, Value::String(st) => !st.is_empty(), Value::Array(a) => !a.is_empty(), _ => true };
                if ok { row.insert(k.into(), v.clone()); }
            }
        }
        if force == BLOCK && has_val(p, "acmd") && p.get("acmd") != Some(&json!("")) {
            let sh: Vec<&str> = p.get("shape").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
            row.insert("shape".into(), json!(sh.join(" ")));
        }
        if force == WHISPER {
            let mut acts: Vec<String> = Vec::new();
            for c in p.get("calls").and_then(Value::as_array).into_iter().flatten() {
                if let Some(a) = c.get("act").and_then(Value::as_str) { if !acts.iter().any(|x| x == a) { acts.push(a.to_string()); } }
            }
            if !acts.is_empty() { acts.truncate(self.window); row.insert("acts".into(), json!(acts)); }
        }
        Value::Object(row)
    }

    fn label_whisper(&self, p: &Value) -> (&'static str, &'static str, &'static str) {
        let bare = jstr(p, "rule").split_once(':').map_or(jstr(p, "rule"), |(_, b)| b);
        let calls = p.get("calls").and_then(Value::as_array);
        if let Some(cs) = calls {
            if cs.iter().any(|c| c.get("fetched").and_then(Value::as_array).is_some_and(|f| f.iter().any(|x| x.as_str() == Some(bare)))) {
                return ("helped", "MEASURED", "fetched-the-rule");
            }
            if cs.iter().any(|c| c.get("named").and_then(Value::as_array).is_some_and(|n| n.iter().any(|x| x.as_str() == Some(bare)))) {
                return ("helped", "INFERRED", "named-the-rule");
            }
        }
        if jbool(p, "named") { return ("helped", "INFERRED", "named-the-rule"); }
        if calls.is_none_or(Vec::is_empty) && !jbool(p, "spoke") { return ("unknown", "MEASURED", "no-act-in-window"); }
        ("ignored", "INFERRED", "act-did-not-name-the-rule")
    }

    fn label_steer(&self, p: &Value) -> (&'static str, &'static str, &'static str) {
        if jbool(p, "refired") { return ("ignored", "MEASURED", "same-note-again-on-the-same-program"); }
        let advice: HashSet<&str> = p.get("advice").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
        let Some(cs) = p.get("calls").and_then(Value::as_array) else { return ("unknown", "MEASURED", "no-call-of-that-tool"); };
        if cs.iter().any(|c| {
            c.get("prog").and_then(Value::as_array).is_some_and(|cp| !cp.is_empty() && c.get("prog") != p.get("prog")
                && cp.iter().all(|w| w.as_str().is_some_and(|s| advice.contains(s))))
        }) {
            return ("helped", "INFERRED", "a-later-call-runs-the-program-the-note-names");
        }
        if !cs.iter().any(|c| c.get("name") == p.get("tool")) { return ("unknown", "MEASURED", "no-call-of-that-tool"); }
        ("ignored", "INFERRED", "same-program-went-on")
    }

    fn label_block(&self, p: &Value) -> (&'static str, &'static str, &'static str) {
        let Some(calls) = p.get("calls").and_then(Value::as_array) else { return ("unknown", "MEASURED", "nothing-ran-after"); };
        let anchor = p.get("acmd").and_then(Value::as_object);
        fn str_set(v: Option<&Value>) -> HashSet<&str> {
            v.and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default()
        }
        let a_words = str_set(anchor.and_then(|a| a.get("words")));
        let a_prog = str_set(anchor.and_then(|a| a.get("prog")));
        let a_exact = anchor.and_then(|a| a.get("exact")).and_then(Value::as_str);
        let a_pass = anchor.and_then(|a| a.get("pass")).and_then(Value::as_bool).unwrap_or(false);
        let fix: Vec<String> = p.get("fix").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default();
        let abag: Vec<String> = p.get("abag").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default();
        for c in calls.iter().filter(|c| c.get("name") == p.get("tool")) {
            let cmd = c.get("cmd").and_then(Value::as_object);
            let c_words = str_set(cmd.and_then(|o| o.get("words")));
            let share = if !c_words.is_empty() && !a_words.is_empty() { c_words.intersection(&a_words).count() as f64 / c_words.len().max(a_words.len()) as f64 } else { 0.0 };
            let same_prog = c.get("prog").and_then(Value::as_array).is_some_and(|a| !a.is_empty()) && c.get("prog") == p.get("prog");
            let close = share >= self.overlap || (same_prog && share >= 0.4);
            let (c_pass, c_ok, c_ref) = (cmd.and_then(|o| o.get("pass")).and_then(Value::as_bool).unwrap_or(false), jbool(c, "ok"), jbool(c, "refused"));
            if close && c_pass && !a_pass && c_ok { return ("overridden-legitimately", "MEASURED", "same-command-with-a-pass-flag"); }
            if cmd.and_then(|o| o.get("exact")).and_then(Value::as_str).is_some_and(|e| Some(e) == a_exact) && c_ref {
                return ("ignored", "MEASURED", "same-command-refused-again");
            }
            if close && c_ok && !c_ref && complied(&fix, &abag, &str_set(c.get("bag"))) { return ("helped", "MEASURED", "resend-adds-the-named-rewrite"); }
            if close && c_ok && !c_ref {
                return if a_prog.is_subset(&str_set(cmd.and_then(|o| o.get("prog")))) {
                    ("overridden-legitimately", "INFERRED", "same-words-ran-unrefused")
                } else {
                    ("unknown", "INFERRED", "retry-drops-the-refused-program")
                };
            }
            if c_ok && !c_ref { return ("helped", "INFERRED", "a-different-command-ran"); }
        }
        ("unknown", "MEASURED", "nothing-ran-after")
    }
}

pub(crate) fn scan(cfg: &Cfg, files: Option<&[PathBuf]>, days: Option<f64>, now: Option<f64>, store: Option<&StoreSnap>) -> Vec<Value> {
    let now = now.unwrap_or_else(now_epoch_f64);
    let since = now - days.unwrap_or(super::DEFAULT_DAYS) * 86400.0;
    let cursor = read_json_or(&cfg.state_path("cursor.json"), json!({}));
    let cursor_map = cursor.as_object();
    let owned_store = if store.is_none() { StoreSnap::load(cfg, now) } else { None };
    let lookback = MISS_LOOKBACK_TURNS;
    let mut sc = Scanner::new(cfg, store.or(owned_store.as_ref()));
    let live_after = now - OPEN_WINDOW_S;
    let mut out_cursor = Map::new();
    let owned_files;
    let list = match files { Some(f) => f, None => { owned_files = transcript_files(cfg); &owned_files } };
    for path in list {
        let Ok(st) = std::fs::symlink_metadata(path) else { continue; };
        if !st.file_type().is_file() { continue; }
        let pkey = path.to_string_lossy().into_owned();
        let held = cursor_map.and_then(|m| m.get(&pkey));
        if (st.mtime() as f64) < since && held.is_none() { continue; }
        let is_zst = fleetd_infra::transcript::is_packed(path);
        let packed = is_zst || fleetd_infra::transcript::partly_packed(path);
        if is_zst && !fleetd_infra::transcript::plain_name(path).exists()
            && held.is_some_and(|h| h.get("ino").and_then(Value::as_u64) == Some(st.ino()) && h.get("packed_size").and_then(Value::as_u64) == Some(st.size()))
        {
            if let Some(h) = held {
                out_cursor.insert(pkey, h.clone());
            }
            continue;
        }
        let resumes = !packed && held.is_some_and(|h| h.get("ino").and_then(Value::as_u64) == Some(st.ino()) && h.get("offset").and_then(Value::as_u64).unwrap_or(u64::MAX) <= st.size());
        let mut s = Session::new(path, resumes.then_some(held).flatten(), lookback, &sc.pat);
        let mut opts = OpenOptions::new();
        opts.read(true);
        let mut fh = match if packed { fleetd_infra::transcript::open_own(path) } else { open_no_follow(path, &mut opts, false) } { Ok(f) => f, Err(_) => continue };
        let start = if resumes { held.and_then(|h| h.get("offset")).and_then(Value::as_u64).unwrap_or(0) } else { first_offset(&mut fh, since as i64) };
        if fh.seek(SeekFrom::Start(start)).is_err() { continue; }
        let (mut offset, mut reader, mut raw) = (start, BufReader::new(fh), Vec::new());
        while let Ok((n, terminated)) = read_line_bounded(&mut reader, &mut raw) {
            if n == 0 || !terminated { break; }
            offset += n as u64;
            if raw.len() == n {
                sc.feed(&mut s, &raw);
            }
        }
        if st.size() >= fleetd_infra::fs::COLD_FADVISE_BYTES && offset > start {
            fleetd_infra::fs::fadvise_dontneed_range(reader.get_ref(), start, offset - start);
        }
        drop(reader);
        sc.finish(&mut s, live_after);
        let last_id = s.calls.back().map(|(id, _)| id.as_str());
        let saved_calls: Vec<Value> = s.calls.iter().filter(|(id, c)| !has_val(c, "ok") || Some(id.as_str()) == last_id).map(|(_, c)| c.clone()).collect();
        let saved_ft: Vec<Value> = s.fired_turns.iter().map(|(t, ids)| {
            let mut v: Vec<&String> = ids.iter().collect();
            v.sort();
            json!([t, v])
        }).collect();
        let mut cdoc = json!({
            "ino": st.ino(), "offset": offset, "turn": s.turn, "kind": s.kind, "saw_assistant": s.saw_assistant,
            "pending": s.pending, "calls": saved_calls, "fired_turns": saved_ft
        });
        if is_zst {
            cdoc["packed_size"] = json!(st.size());
        }
        out_cursor.insert(pkey, cdoc);
    }
    if let Some(cm) = cursor_map { for (k, v) in cm { out_cursor.entry(k.clone()).or_insert_with(|| v.clone()); } }
    let rows: Vec<Value> = sc.rows.into_iter().filter(|r| jf64(r, "t").is_none_or(|t| t >= since)).collect();
    let corrections: Vec<Value> = sc.corrections.into_iter().filter(|r| jf64(r, "t").is_none_or(|t| t >= since)).collect();
    let _ = append_jsonl(&cfg.state_path("labels.jsonl"), &rows);
    let _ = append_jsonl(&cfg.state_path("corrections.jsonl"), &corrections);
    let _ = write_json_atomic(&cfg.state_path("cursor.json"), &Value::Object(out_cursor));
    rows
}

pub(crate) fn relabel(cfg: &Cfg, days: Option<f64>, now: Option<f64>, files: Option<&[PathBuf]>, write: bool) -> Value {
    let now = now.unwrap_or_else(now_epoch_f64);
    let since = now - days.unwrap_or(super::DEFAULT_DAYS) * 86400.0;
    let path = cfg.state_path("labels.jsonl");
    let raw = match read_regular(&path) { Ok(b) => b, Err(_) => return json!({ "checked": 0, "moved": 0 }) };
    let mut lines: Vec<Vec<u8>> = raw.split_inclusive(|&b| b == b'\n').map(|s| s.to_vec()).collect();
    let targets: Vec<(usize, Value)> = lines.iter().enumerate().filter_map(|(i, l)| {
        let r = serde_json::from_slice::<Value>(l).ok()?;
        (jstr(&r, "force") == BLOCK && jstr(&r, "label") == "overridden-legitimately"
            && jstr(&r, "why") == "same-words-ran-unrefused" && jf64(&r, "t").is_some_and(|t| t >= since))
            .then_some((i, r))
    }).collect();
    let owned_files;
    let list = match files { Some(f) => f, None => { owned_files = transcript_files(cfg); &owned_files } };
    let mut by_session: HashMap<String, &PathBuf> = HashMap::new();
    for f in list {
        if let Some(stem) = f.file_name().and_then(|n| n.to_str()).and_then(fleetd_infra::transcript::stem) {
            by_session.entry(stem.to_string()).or_insert(f);
        }
    }
    let (lead, tail, lookback) = (RELABEL_LEAD_S, RELABEL_TAIL_S, MISS_LOOKBACK_TURNS);
    let (mut moved, mut report) = (0usize, Map::new());
    for (i, mut r) in targets.iter().cloned() {
        let Some(&f) = by_session.get(jstr(&r, "session")) else { continue; };
        let rt = jf64(&r, "t").unwrap_or(0.0);
        let mut sc = Scanner::new(cfg, None);
        let mut sess = Session::new(f, None, lookback, &sc.pat);
        let mut opts = OpenOptions::new();
        opts.read(true);
        let packed = fleetd_infra::transcript::is_packed(f) || fleetd_infra::transcript::partly_packed(f);
        let mut fh = match if packed { fleetd_infra::transcript::open_own(f) } else { open_no_follow(f, &mut opts, false) } { Ok(file) => file, Err(_) => continue };
        let off = first_offset(&mut fh, (rt - lead) as i64);
        if fh.seek(SeekFrom::Start(off)).is_err() { continue; }
        let (mut reader, mut lbuf) = (BufReader::new(fh), Vec::new());
        let mut relabel_end = off;
        while let Ok((n, _)) = read_line_bounded(&mut reader, &mut lbuf) {
            if n == 0 || line_time(&lbuf).is_some_and(|at| (at as f64) > rt + tail) { break; }
            relabel_end += n as u64;
            if lbuf.len() == n {
                sc.feed(&mut sess, &lbuf);
            }
        }
        if reader.get_ref().metadata().is_ok_and(|m| m.len() >= fleetd_infra::fs::COLD_FADVISE_BYTES) && relabel_end > off {
            fleetd_infra::fs::fadvise_dontneed_range(reader.get_ref(), off, relabel_end - off);
        }
        drop(reader);
        sc.finish(&mut sess, f64::INFINITY);
        let Some(got) = sc.rows.iter().find(|x| x.get("rule") == r.get("rule") && x.get("t") == r.get("t")) else { continue; };
        if got.get("label") == r.get("label") { continue; }
        let (before, after) = (jstr(&r, "label").to_string(), jstr(got, "label").to_string());
        if let Some(o) = r.as_object_mut() {
            for k in ["label", "how", "why"] { o.insert(k.into(), got.get(k).cloned().unwrap_or(Value::Null)); }
        }
        if let Ok(enc) = serde_json::to_string(&r) {
            let mut b = enc.into_bytes();
            b.push(b'\n');
            lines[i] = b;
            moved += 1;
            let rm = report.entry(jstr(&r, "rule").to_string()).or_insert_with(|| json!({}));
            if let Some(o) = rm.as_object_mut() {
                let edge = format!("{before}->{after}");
                let prev = o.get(&edge).and_then(Value::as_u64).unwrap_or(0);
                o.insert(edge, json!(prev + 1));
            }
        }
    }
    if write && moved > 0 {
        let appended = match read_regular(&path) {
            Ok(cur) if cur.len() > raw.len() => cur[raw.len()..].to_vec(),
            Ok(_) | Err(_) => Vec::new(),
        };
        let mut out_bytes = Vec::with_capacity(raw.len() + appended.len());
        for l in &lines { out_bytes.extend_from_slice(l); }
        out_bytes.extend_from_slice(&appended);
        let _ = std::fs::hard_link(&path, PathBuf::from(format!("{}.pre-relabel-{}", path.display(), now as i64)));
        let _ = replace_atomic(&path, &out_bytes, ReplaceOptions { mode: 0o600 });
    }
    report.insert("checked".into(), json!(targets.len()));
    report.insert("moved".into(), json!(moved));
    Value::Object(report)
}

pub(crate) fn read_labels(cfg: &Cfg, since: f64) -> Vec<Value> {
    let bytes = match read_regular(&cfg.state_path("labels.jsonl")) { Ok(b) => b, Err(_) => return Vec::new() };
    bytes.split(|&b| b == b'\n').filter(|raw| !raw.is_empty())
        .filter_map(|raw| serde_json::from_slice::<Value>(raw).ok())
        .filter(|r| r.is_object() && jf64(r, "t").unwrap_or(0.0) >= since)
        .collect()
}

/// The ledger is append-only and the scan's resume state is a cursor file that can be lost (`cursor.json` deleted, a
/// state dir rebuilt): a transcript scanned again re-appends its corrections. The count a caller reads must not depend
/// on that, so the reader collapses the ledger to one row per (session, `t`) — the first one written wins. The key is the
/// prompt's own time, not its turn: a rescan of a large transcript starts at the window's edge (`first_offset`) and
/// numbers its turns from there. A row with no time falls back to its turn.
pub(crate) fn read_corrections(cfg: &Cfg) -> Vec<Value> {
    let bytes = match read_regular(&cfg.state_path("corrections.jsonl")) { Ok(b) => b, Err(_) => return Vec::new() };
    let mut seen: BTreeSet<(String, String, bool, i64)> = BTreeSet::new();
    let mut rows: Vec<Value> = bytes.split(|&b| b == b'\n').filter(|raw| !raw.is_empty())
        .filter_map(|raw| serde_json::from_slice::<Value>(raw).ok())
        .filter(|r| r.is_object() && r.get("t").is_some_and(|t| t.is_number() || t.is_null()))
        .filter(|r| {
            let at = r.get("t").and_then(Value::as_i64);
            let turn = r.get("turn").and_then(Value::as_i64).unwrap_or(0);
            seen.insert((jstr(r, "project").to_string(), jstr(r, "session").to_string(), at.is_some(), at.unwrap_or(turn)))
        })
        .collect();
    rows.sort_by(|a, b| jf64(a, "t").unwrap_or(0.0).partial_cmp(&jf64(b, "t").unwrap_or(0.0)).unwrap_or(std::cmp::Ordering::Equal));
    rows
}

/// `(labelled, sent)`: the hints the fire logs say were sent between `since` and `until`, and those of them this
/// scan's ledger holds a label for. Both are counted so a reader that stops seeing its input says so.
pub(crate) fn hints_seen(cfg: &Cfg, since: f64, until: f64) -> (usize, usize) {
    let inside = |t: f64| t >= since && t < until;
    let sent = super::fires::sent_hints(cfg).values().flatten().filter(|(t, _)| inside(*t)).map(|(_, ids)| ids.len()).sum();
    let labelled = read_labels(cfg, since).iter()
        .filter(|r| jstr(r, "force") == WHISPER && jf64(r, "t").is_some_and(inside)).count();
    (labelled, sent)
}

/// Corrections per UTC day over the whole correction ledger: `[{"day": "YYYY-MM-DD", "count": N}, ...]`, oldest day
/// first. `t` null (a row with no timestamp) counts under the `?` day, last. This is the INFERRED (keyword) count the
/// row's criterion asks for: a typed prompt whose head matches `calibrate.correction_words` after the seat has answered,
/// read off the transcripts but matched by keyword, not measured from a store or a receipt.
pub(crate) fn corrections_per_day(cfg: &Cfg) -> Vec<Value> {
    use std::collections::BTreeMap;
    let mut by_day: BTreeMap<String, usize> = BTreeMap::new();
    for r in read_corrections(cfg) {
        let day = match jf64(&r, "t") {
            Some(t) => { let (y, m, d) = fleetd_infra::time::civil_from_days((t as i64).div_euclid(86400)); format!("{y:04}-{m:02}-{d:02}") }
            None => "?".to_string(),
        };
        *by_day.entry(day).or_insert(0) += 1;
    }
    by_day.into_iter().map(|(day, count)| json!({"day": day, "count": count})).collect()
}

#[cfg(test)]
mod hardening_tests {
    use super::*;

    #[test]
    fn excerpt_handles_unicode_case_expansion_and_huge_chars_without_panic() {
        // 'İ' (U+0130) lowercases to 2 chars ("i\u{307}"), making low.chars().count() > text.chars().count().
        let text = format!("{} target word", "İ".repeat(25));
        let _ = excerpt(&text, "target", 4);
        let _ = excerpt(&text, "target", usize::MAX);
    }

    /// The excerpt is the one prompt text this scan still writes (labels.jsonl). The census teeth no longer reach its
    /// secret check, the census row carrying no text: a made-up secret gives no excerpt, an ordinary line keeps one.
    #[test]
    fn excerpt_writes_nothing_beside_a_secret() {
        let secret = [
            concat!("No, use {\"pass", "word\": \"hush7xy\"} there"),
            "No, clone https://me:hush7xy@example.invalid/x",
            concat!("No, send Bea", "rer hush7xy to it"),
            concat!("No, use glp", "at-hush7xy12345678901 now"),
            "No, run mysql -u root -phush7xy db",
            "No, run curl -u me:hush7xy x",
            "No, run tool --password hush7xy -v",
            "No, the password is hush7xy",
            "No, DB_PASS='hush7xy' first",
            "No, API_KEY=hush7xy first",
        ];
        let wrote: Vec<_> = secret.iter().filter_map(|t| excerpt(t, "no", 120)).collect();
        assert!(wrote.is_empty(), "a secret reached an excerpt: {wrote:?}");
        assert!(excerpt("No, the token count was wrong", "no", 120).is_some());
    }

    /// A lost cursor over a large transcript starts again at the window's edge, so the same prompt comes back with
    /// another turn number, and another prompt with a turn number already used. The prompt's time tells them apart.
    #[test]
    fn the_census_counts_a_prompt_by_its_time_not_its_turn() {
        let root = std::env::temp_dir().join(format!("fleet-scan-census-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let cfg = Cfg::new(root.clone());
        let path = cfg.state_path("corrections.jsonl");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let row = |t: i64, turn: i64| json!({"t": t, "session": "s", "project": "p", "turn": turn, "head": null}).to_string();
        std::fs::write(&path, [row(1000, 40), row(2000, 41), row(1000, 1), row(3000, 40)].join("\n") + "\n").unwrap();
        let times: Vec<i64> = read_corrections(&cfg).iter().filter_map(|r| r["t"].as_i64()).collect();
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(times, vec![1000, 2000, 3000]);
    }

    #[test]
    fn walk_jsonl_respects_max_depth() {
        let root = std::env::temp_dir().join(format!("fleet-scan-depth-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mut cur = root.clone();
        for i in 0..=(MAX_WALK_DEPTH + 2) {
            cur = cur.join(format!("d{i}"));
        }
        std::fs::create_dir_all(&cur).unwrap();
        std::fs::write(cur.join("deep.jsonl"), "{}\n").unwrap();
        let mut found = Vec::new();
        walk_jsonl(&root, &mut found);
        assert!(found.is_empty(), "file past MAX_WALK_DEPTH must be skipped");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_packed_transcript_is_scanned_by_calibrate() {
        use fleetd_infra::transcript::stored_frame;

        let root = std::env::temp_dir().join(format!("fleet-scan-packed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let proj = root.join("projects/-w");
        std::fs::create_dir_all(&proj).unwrap();
        let cfg = Cfg::new(root.clone());
        let plain = concat!(
            r#"{"type":"assistant","timestamp":"2026-12-20T10:00:00Z","message":{"role":"assistant","content":[{"type":"text","text":"tried one way"}]}}"#, "\n",
            r#"{"type":"user","timestamp":"2026-12-20T10:00:05Z","message":{"role":"user","content":"No, that was wrong"}}"#, "\n",
        );
        let packed = proj.join("sess-packed.jsonl.zst");
        std::fs::write(&packed, stored_frame(plain.as_bytes())).unwrap();

        let mut found = Vec::new();
        walk_jsonl(&root.join("projects"), &mut found);
        assert_eq!(found, vec![packed.clone()], "walk_jsonl must list packed .jsonl.zst: {found:?}");

        let pat = Patterns::new();
        let sess = Session::new(&packed, None, 3, &pat);
        assert_eq!(sess.session, "sess-packed", "Session::new must strip .jsonl.zst");

        let now = fleetd_infra::time::UtcTimestamp::parse_iso_utc("2026-12-20T11:00:00Z").unwrap().as_unix_f64();
        let _ = scan(&cfg, Some(std::slice::from_ref(&packed)), Some(7.0), Some(now), None);
        let corrections = read_corrections(&cfg);
        assert_eq!(corrections.len(), 1, "scan must read user correction from packed transcript: {corrections:?}");
        assert_eq!(corrections[0]["session"].as_str(), Some("sess-packed"));
        let _ = std::fs::remove_dir_all(&root);
    }
}
