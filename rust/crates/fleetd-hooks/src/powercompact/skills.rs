//! Claude Code restores recently invoked `Skill` tool bodies in `invoked_skills` up to its budget, silently
//! dropping earlier skills, omitting skills read via `Read .../SKILL.md`, and omitting standing skills never
//! invoked in the session. Antigravity (`agy`) drops `read_file` skill bodies at `CHECKPOINT`; OpenCode and
//! Devin drop invoked/read skill bodies at compaction.
//!
//! This module renders one bounded line for the compaction carry naming every skill in use before the compaction
//! and every standing skill from `skills.front` that is not already restored in `invoked_skills`, together with
//! how to reload it.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use fleetd_infra::crypto::sha256;
use fleetd_infra::filecache::FileStamp;
use fleetd_infra::heap::Reading;
use serde_json::Value;

const SKILLS_FRONT_KEY: &str = "skills.front";
const SKILLS_HUB_DIR: &str = "skills-hub";
/// Non-overlapping backward chunk size (1 MiB) up to `MAX_SCAN_BYTES` (16 MiB), stopping once two
/// compaction boundaries fit and reusing any warm `transcript_tail` suffix without inserting 16 MiB into TailCache.
const INITIAL_SCAN_BYTES: u64 = 1024 * 1024;
pub(super) const MAX_SCAN_BYTES: u64 = 16 * 1024 * 1024;
/// Hard byte cap on the emitted one-line skills pointer so it never crowds owner words.
const MAX_LINE_BYTES: usize = 600;
const MAX_SKILLS_PER_LIST: usize = 24;

/// Maximum single-line carry preserved across chunk boundaries during backward scanning.
const MAX_LINE_CARRY_BYTES: usize = 4 * 1024 * 1024;
/// Maximum cached transcripts per family in [`SKILL_SCAN_CACHE`].
const SKILL_SCAN_CACHE_CAP: usize = 64;
/// Bytes hashed before `complete_end` (plus head 64 B) to prove append-only growth without rewriting.
const SKILL_PROBE_BYTES: usize = 4096;
const SKILL_HEAD_PROBE_BYTES: usize = 64;

fn valid_skill_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 80
        && !name.starts_with('.')
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b':'))
}

fn push_unique(list: &mut Vec<String>, name: &str) {
    if valid_skill_name(name) && !list.iter().any(|existing| existing == name) {
        list.push(name.to_string());
    }
}

fn skill_exists_in_hub(global_dir: &Path, name: &str) -> bool {
    if !valid_skill_name(name) || name.contains(':') {
        return false;
    }
    fs::metadata(global_dir.join(SKILLS_HUB_DIR).join(name).join("SKILL.md"))
        .is_ok_and(|m| m.is_file())
}

/// Standing skills configured via `skills.front` (live `settings.json`, else loaded `settings`, else catalog default)
/// whose `SKILL.md` exists under `<global_dir>/skills-hub/<name>/SKILL.md`.
pub(crate) fn standing_skills(global_dir: &Path, settings: &BTreeMap<String, Value>) -> Vec<String> {
    let set = super::live_settings_doc(global_dir)
        .and_then(|doc| doc.get(SKILLS_FRONT_KEY).cloned())
        .or_else(|| settings.get(SKILLS_FRONT_KEY).cloned());
    let over = set.map(|v| (SKILLS_FRONT_KEY.to_owned(), v)).into_iter().collect();
    let mut out = Vec::new();
    for name in fleetd_infra::settings_read::ShippedSettings::with(over).words(SKILLS_FRONT_KEY) {
        let name = name.trim();
        if skill_exists_in_hub(global_dir, name) {
            push_unique(&mut out, name);
        }
    }
    out
}

fn drop_leading_partial_line_offset(raw: &[u8]) -> (usize, &[u8]) {
    match raw.iter().position(|&b| b == b'\n') {
        Some(pos) => (pos + 1, &raw[pos + 1..]),
        None => (raw.len(), &[]),
    }
}

/// Stream `[file_len - scan_bytes .. file_len)` backwards in non-overlapping `INITIAL_SCAN_BYTES` chunks
/// (reusing any already-warm `transcript_tail` suffix with 0 B extra read and never inserting multi-MiB
/// buffers into `TailCache`). `on_chunk` receives `(chunk_file_start, slice)` for each chunk's complete lines
/// in forward order and returns `true` once enough boundaries have been seen to stop early.
/// Returns `Some((lowest_scanned_offset, file_size, complete_end, trailing_partial))` on success.
fn scan_tail_chunks_backward(
    path: &Path,
    settings: &BTreeMap<String, Value>,
    scan_bytes: u64,
    preopened: Option<(fs::File, u64)>,
    mut on_chunk: impl FnMut(u64, &[u8]) -> bool,
) -> Option<(u64, u64, u64, Vec<u8>)> {
    if scan_bytes == 0 {
        return None;
    }
    let (mut file, pre_size) = match preopened {
        Some((fh, sz)) => (Some(fh), Some(sz)),
        None => (None, None),
    };
    let mut carry: Vec<u8> = Vec::new();
    let mut complete_end: Option<u64> = None;
    let mut trailing_partial: Vec<u8> = Vec::new();
    let mut record_eof = |chunk_start: u64, slice: &[u8]| {
        if complete_end.is_some() {
            return;
        }
        match slice.iter().rposition(|&b| b == b'\n') {
            Some(pos) => {
                complete_end = Some(chunk_start + pos as u64 + 1);
                let tail = &slice[pos + 1..];
                if tail.len() <= MAX_LINE_CARRY_BYTES {
                    trailing_partial = tail.to_vec();
                }
            }
            None => {
                complete_end = Some(chunk_start);
                if slice.len() <= MAX_LINE_CARRY_BYTES {
                    trailing_partial = slice.to_vec();
                }
            }
        }
    };

    let (mut cursor, win_start, file_size) = if let Some(tail) = crate::transcript_tail::read_warm_suffix(path, settings) {
        let size = tail.size;
        let win_start = size.saturating_sub(scan_bytes);
        let raw = tail.as_slice();
        if tail.file_start <= win_start {
            let offset = (win_start - tail.file_start) as usize;
            let (drop_off, slice) = if win_start > 0 {
                drop_leading_partial_line_offset(&raw[offset..])
            } else {
                (0, &raw[offset..])
            };
            let chunk_start = win_start + drop_off as u64;
            record_eof(chunk_start, slice);
            let _ = on_chunk(chunk_start, slice);
            return Some((win_start, size, complete_end.unwrap_or(win_start), trailing_partial));
        }
        if let Some(nl) = raw.iter().position(|&b| b == b'\n') {
            let chunk_start = tail.file_start + nl as u64 + 1;
            let slice = &raw[nl + 1..];
            record_eof(chunk_start, slice);
            if on_chunk(chunk_start, slice) {
                return Some((chunk_start, size, complete_end.unwrap_or(chunk_start), trailing_partial));
            }
            if nl <= MAX_LINE_CARRY_BYTES {
                carry.extend_from_slice(&raw[..nl]);
            }
        } else if raw.len() <= MAX_LINE_CARRY_BYTES {
            carry.extend_from_slice(raw);
        }
        (tail.file_start, win_start, size)
    } else {
        let size = if let Some(sz) = pre_size {
            sz
        } else {
            let mut opts = OpenOptions::new();
            opts.read(true);
            // fail-open-allow: unreadable or symlinked transcript yields empty skills pointer, matching prior read_tail fail-open.
            let fh = fleetd_infra::fs::open_no_follow(path, &mut opts, true).ok()?;
            let meta = fh.metadata().ok()?;
            if !meta.file_type().is_file() {
                return None;
            }
            let sz = meta.len();
            file = Some(fh);
            sz
        };
        (size, size.saturating_sub(scan_bytes), size)
    };

    let mut lowest_start = cursor;
    while cursor > win_start {
        if file.is_none() {
            let mut opts = OpenOptions::new();
            opts.read(true);
            // fail-open-allow: unreadable or symlinked transcript yields empty skills pointer, matching prior read_tail fail-open.
            let fh = fleetd_infra::fs::open_no_follow(path, &mut opts, true).ok()?;
            let meta = fh.metadata().ok()?;
            if !meta.file_type().is_file() {
                return None;
            }
            file = Some(fh);
        }
        let fh = file.as_mut().expect("opened above");
        let next = cursor.saturating_sub(INITIAL_SCAN_BYTES).max(win_start);
        let want = (cursor - next) as usize;
        if fh.seek(SeekFrom::Start(next)).is_err() {
            return None;
        }
        let mut buf = Vec::with_capacity(want.saturating_add(carry.len()));
        if fh.take(want as u64).read_to_end(&mut buf).is_err() {
            return None;
        }
        if !carry.is_empty() {
            buf.extend_from_slice(&carry);
            carry.clear();
        }
        let done = if next > win_start {
            match buf.iter().position(|&b| b == b'\n') {
                Some(nl) => {
                    if nl <= MAX_LINE_CARRY_BYTES {
                        carry.extend_from_slice(&buf[..nl]);
                    }
                    let chunk_start = next + nl as u64 + 1;
                    let slice = &buf[nl + 1..];
                    record_eof(chunk_start, slice);
                    lowest_start = chunk_start;
                    on_chunk(chunk_start, slice)
                }
                None => {
                    if buf.len() <= MAX_LINE_CARRY_BYTES {
                        carry = buf;
                    }
                    false
                }
            }
        } else {
            let (drop_off, slice) = if win_start > 0 {
                drop_leading_partial_line_offset(&buf)
            } else {
                (0, buf.as_slice())
            };
            let chunk_start = win_start + drop_off as u64;
            record_eof(chunk_start, slice);
            lowest_start = win_start;
            on_chunk(chunk_start, slice)
        };
        cursor = next;
        if done {
            break;
        }
    }
    Some((lowest_start, file_size, complete_end.unwrap_or(file_size), trailing_partial))
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

fn skill_name_from_path(path: &str) -> Option<&str> {
    let trimmed = path.trim();
    let prefix = trimmed.strip_suffix("/SKILL.md")?;
    let name = prefix.rsplit('/').next()?;
    valid_skill_name(name).then_some(name)
}

fn skill_name_from_hub_path(path: &str) -> Option<&str> {
    let trimmed = path.trim().trim_matches('"').trim();
    let prefix = trimmed.strip_suffix("/SKILL.md")?;
    let slash = prefix.rfind('/')?;
    let name = &prefix[slash + 1..];
    let parent = &prefix[..slash];
    ((parent.ends_with("/skills-hub")
        || parent.ends_with("/skills")
        || parent == "skills-hub"
        || parent == "skills")
        && valid_skill_name(name))
    .then_some(name)
}

fn extract_agy_tool_call_skills(rec: &Value, out: &mut Vec<String>) {
    let Some(calls) = rec.get("tool_calls").and_then(Value::as_array) else {
        return;
    };
    for tc in calls {
        let Some(tname) = tc.get("name").and_then(Value::as_str) else {
            continue;
        };
        let Some(args) = tc.get("args").and_then(Value::as_object) else {
            continue;
        };
        if matches!(tname, "read_file" | "Read") {
            let fp = args
                .get("Path")
                .or_else(|| args.get("path"))
                .or_else(|| args.get("file_path"))
                .or_else(|| args.get("filePath"))
                .and_then(Value::as_str);
            if let Some(sk) = fp.and_then(skill_name_from_hub_path) {
                push_unique(out, sk);
            }
        } else if matches!(tname, "Skill" | "skill") {
            let sk = args
                .get("skill")
                .or_else(|| args.get("name"))
                .or_else(|| args.get("id"))
                .and_then(Value::as_str)
                .map(|s| s.trim().trim_matches('"').trim());
            if let Some(sk) = sk {
                push_unique(out, sk);
            }
        }
    }
}

fn extract_command_names(text: &str, global_dir: &Path, out: &mut Vec<String>) {
    let mut rest = text;
    while let Some(open) = rest.find("<command-name>") {
        let after_open = &rest[open + "<command-name>".len()..];
        let Some(close) = after_open.find("</command-name>") else {
            break;
        };
        let raw = after_open[..close].trim().trim_start_matches('/');
        if skill_exists_in_hub(global_dir, raw) {
            push_unique(out, raw);
        }
        rest = &after_open[close + "</command-name>".len()..];
    }
}

/// Scan the tail of a Claude Code `.jsonl` transcript (reusing `crate::transcript_tail`) for:
/// - `used_before`: skills active in the span before the latest `compact_boundary` (prior `invoked_skills`,
///   `Skill` tool calls, `Read`/`read_file` of `.../SKILL.md`, and hub `<command-name>` invocations);
/// - `restored_after`: skills present in `invoked_skills` attachment(s) after the latest `compact_boundary`.
fn is_skill_lead_boundary(b: u8) -> bool {
    b.is_ascii_whitespace() || b"([\"'`,;".contains(&b)
}

fn is_skill_tail_boundary(b: u8) -> bool {
    b.is_ascii_whitespace() || b".,!?;:)]'\"`".contains(&b)
}

fn extract_owner_named_in_text(text: &str, global_dir: &Path, out: &mut Vec<String>) {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let sym = bytes[i];
        if (sym == b'/' || sym == b'$') && (i == 0 || is_skill_lead_boundary(bytes[i - 1])) {
            let start = i + 1;
            if start < bytes.len() && bytes[start].is_ascii_alphabetic() {
                let mut end = start + 1;
                while end < bytes.len()
                    && end - start < 80
                    && (bytes[end].is_ascii_alphanumeric() || matches!(bytes[end], b'-' | b'_'))
                {
                    end += 1;
                }
                if end == bytes.len() || is_skill_tail_boundary(bytes[end]) {
                    let cand = text[start..end].to_ascii_lowercase();
                    if skill_exists_in_hub(global_dir, &cand) {
                        push_unique(out, &cand);
                    }
                }
                i = end;
                continue;
            }
        }
        i += 1;
    }
}

/// Extract hub skill names explicitly invoked by the owner in their saved session words (e.g. `/reframe`, `/sop`,
/// `$orca-cli`), verified against `<global_dir>/skills-hub/<name>/SKILL.md`. Requires non-path boundaries so file
/// paths (`/build/foo`, `/home/op/...`), URLs (`http://host/fix`), and prose slashes (`and/or`) never false-positive.
pub(crate) fn extract_owner_named_skills(global_dir: &Path, words: &[super::owners::OwnerWord]) -> Vec<String> {
    let mut out = Vec::new();
    let newest_first = words.len() >= 2 && words[0].ts > words[words.len() - 1].ts;
    if newest_first {
        for w in words {
            extract_owner_named_in_text(&w.text, global_dir, &mut out);
        }
    } else {
        for w in words.iter().rev() {
            extract_owner_named_in_text(&w.text, global_dir, &mut out);
        }
    }
    out
}

/// Cached owner-named hub skills for `session` (uses `OWNERS_FILE_CACHE`, zero extra transcript reads, and respects
/// active withdrawals).
pub(crate) fn owner_named_skills_for_session(
    global_dir: &Path,
    settings: &BTreeMap<String, Value>,
    session: &str,
) -> Vec<String> {
    if session.is_empty() {
        return Vec::new();
    }
    let words = super::owners::cached(global_dir, session);
    if words.is_empty() {
        return Vec::new();
    }
    let withdrawn = super::condense::active_withdrawals(global_dir, settings, session, None);
    let words = super::condense::substitute_withdrawn_owner_words(&words, &withdrawn);
    extract_owner_named_skills(global_dir, &words)
}

/// Owner-named hub skills from a manifest's already-loaded, lineage-merged `owner_words` array.
pub(crate) fn extract_owner_named_from_manifest(
    global_dir: &Path,
    manifest: &serde_json::Map<String, Value>,
) -> Vec<String> {
    let words: Vec<super::owners::OwnerWord> = manifest
        .get("owner_words")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(super::owners::OwnerWord::of_row)
        .collect();
    extract_owner_named_skills(global_dir, &words)
}

#[derive(Clone)]
pub(super) enum ClaudeSkillEvent {
    Boundary,
    Restored(String),
    Used(String),
}

#[derive(Clone)]
enum AgySkillEvent {
    Checkpoint(Option<i64>),
    Used(String),
}

#[derive(Clone)]
struct CachedScan<E> {
    tick: u64,
    stamp: FileStamp,
    window_start: u64,
    complete_end: u64,
    probe: [u8; 32],
    events: VecDeque<(u64, E)>,
    trailing_partial: Vec<u8>,
}

impl<E> CachedScan<E> {
    fn approx_bytes(&self, ev_bytes: impl Fn(&E) -> usize) -> usize {
        let evs: usize = self.events.iter().map(|(_, e)| std::mem::size_of::<(u64, E)>() + ev_bytes(e)).sum();
        std::mem::size_of::<Self>() + evs + self.trailing_partial.capacity()
    }
}

#[derive(Default)]
struct SkillScanCache {
    tick: u64,
    claude: HashMap<(PathBuf, PathBuf), CachedScan<ClaudeSkillEvent>>,
    agy: HashMap<PathBuf, CachedScan<AgySkillEvent>>,
}

impl SkillScanCache {
    fn next_tick(&mut self) -> u64 {
        self.tick = self.tick.wrapping_add(1);
        self.tick
    }

    fn insert_claude(&mut self, key: (PathBuf, PathBuf), mut entry: CachedScan<ClaudeSkillEvent>) {
        if !self.claude.contains_key(&key) && self.claude.len() >= SKILL_SCAN_CACHE_CAP {
            if let Some(oldest) = self.claude.iter().min_by_key(|(_, e)| e.tick).map(|(k, _)| k.clone()) {
                self.claude.remove(&oldest);
            }
        }
        entry.tick = self.next_tick();
        self.claude.insert(key, entry);
    }

    fn insert_agy(&mut self, key: PathBuf, mut entry: CachedScan<AgySkillEvent>) {
        if !self.agy.contains_key(&key) && self.agy.len() >= SKILL_SCAN_CACHE_CAP {
            if let Some(oldest) = self.agy.iter().min_by_key(|(_, e)| e.tick).map(|(k, _)| k.clone()) {
                self.agy.remove(&oldest);
            }
        }
        entry.tick = self.next_tick();
        self.agy.insert(key, entry);
    }
}

static SKILL_SCAN_CACHE: OnceLock<Mutex<SkillScanCache>> = OnceLock::new();

fn skill_scan_cache() -> &'static Mutex<SkillScanCache> {
    SKILL_SCAN_CACHE.get_or_init(Default::default)
}

pub(super) fn census() -> Reading {
    let base = Reading::new(
        "hooks.powercompact.skills_scan",
        "powercompact/skills.rs:SKILL_SCAN_CACHE",
        "SKILL_SCAN_CACHE_CAP (64 per family) incremental transcript skill-event cursors",
    )
    .bound(SKILL_SCAN_CACHE_CAP * 2);
    match SKILL_SCAN_CACHE.get() {
        None => base.entries(0).bytes(0),
        Some(cache) => base.read(cache, |r, c| {
            let claude_b: usize = c
                .claude
                .iter()
                .map(|((p, g), e)| {
                    p.as_os_str().len()
                        + g.as_os_str().len()
                        + e.approx_bytes(|ev| match ev {
                            ClaudeSkillEvent::Boundary => 0,
                            ClaudeSkillEvent::Restored(s) | ClaudeSkillEvent::Used(s) => s.capacity(),
                        })
                })
                .sum();
            let agy_b: usize = c
                .agy
                .iter()
                .map(|(p, e)| {
                    p.as_os_str().len()
                        + e.approx_bytes(|ev| match ev {
                            AgySkillEvent::Checkpoint(_) => 0,
                            AgySkillEvent::Used(s) => s.capacity(),
                        })
                })
                .sum();
            r.entries(c.claude.len() + c.agy.len()).bytes((claude_b + agy_b) as u64)
        }),
    }
}

fn read_skill_probe(fh: &mut fs::File, complete_end: u64) -> Option<[u8; 32]> {
    let mut head = [0u8; SKILL_HEAD_PROBE_BYTES];
    let hlen = (complete_end as usize).min(SKILL_HEAD_PROBE_BYTES);
    if hlen > 0 {
        fh.seek(SeekFrom::Start(0)).ok()?;
        fh.read_exact(&mut head[..hlen]).ok()?;
    }
    let tail_start = complete_end.saturating_sub(SKILL_PROBE_BYTES as u64);
    let tlen = (complete_end - tail_start) as usize;
    let mut tail = vec![0u8; tlen];
    if tlen > 0 {
        fh.seek(SeekFrom::Start(tail_start)).ok()?;
        fh.read_exact(&mut tail).ok()?;
    }
    Some(sha256(&[&complete_end.to_le_bytes(), &head[..hlen], &tail]))
}

fn parse_claude_line(line: &[u8], global_dir: &Path, out: &mut Vec<ClaudeSkillEvent>) {
    if line.is_empty() {
        return;
    }
    let interesting = contains_bytes(line, b"compact_boundary")
        || contains_bytes(line, b"invoked_skills")
        || contains_bytes(line, b"\"Skill\"")
        || contains_bytes(line, b"SKILL.md")
        || contains_bytes(line, b"<command-name>");
    if !interesting {
        return;
    }
    let Ok(rec) = serde_json::from_slice::<Value>(line) else {
        return;
    };
    let rtype = rec.get("type").and_then(Value::as_str).unwrap_or("");
    if rtype == "system" && rec.get("subtype").and_then(Value::as_str) == Some("compact_boundary") {
        out.push(ClaudeSkillEvent::Boundary);
        return;
    }
    if rtype == "attachment" {
        let Some(att) = rec.get("attachment").and_then(Value::as_object) else {
            return;
        };
        if att.get("type").and_then(Value::as_str) == Some("invoked_skills") {
            if let Some(skills) = att.get("skills").and_then(Value::as_array) {
                for s in skills {
                    let name = s
                        .as_object()
                        .and_then(|o| o.get("name"))
                        .and_then(Value::as_str)
                        .or_else(|| s.as_str())
                        .map(str::trim);
                    if let Some(name) = name.filter(|n| valid_skill_name(n)) {
                        out.push(ClaudeSkillEvent::Restored(name.to_string()));
                        out.push(ClaudeSkillEvent::Used(name.to_string()));
                    }
                }
            }
            if let Some(reloaded) = att.get("reloadTexts").and_then(Value::as_array) {
                for s in reloaded {
                    let Some(obj) = s.as_object() else { continue };
                    let name = obj.get("name").and_then(Value::as_str).map(str::trim);
                    let has_body = obj.get("content").and_then(Value::as_str).is_some_and(|c| !c.trim().is_empty());
                    if let Some(name) = name.filter(|n| valid_skill_name(n)) {
                        if has_body {
                            out.push(ClaudeSkillEvent::Restored(name.to_string()));
                        }
                        out.push(ClaudeSkillEvent::Used(name.to_string()));
                    }
                }
            }
            if let Some(to_reload) = att.get("skillsToReload").and_then(Value::as_array) {
                for s in to_reload {
                    if let Some(name) = s.as_str().map(str::trim).filter(|n| valid_skill_name(n)) {
                        out.push(ClaudeSkillEvent::Used(name.to_string()));
                    }
                }
            }
        }
        return;
    }
    let Some(content) = rec.get("message").and_then(|m| m.get("content")) else {
        return;
    };
    if let Some(blocks) = content.as_array() {
        for blk in blocks {
            if blk.get("type").and_then(Value::as_str) != Some("tool_use") {
                continue;
            }
            let tname = blk.get("name").and_then(Value::as_str).unwrap_or("");
            let Some(input) = blk.get("input").and_then(Value::as_object) else {
                continue;
            };
            if tname == "Skill" {
                let sk = input
                    .get("skill")
                    .or_else(|| input.get("name"))
                    .and_then(Value::as_str)
                    .map(str::trim);
                if let Some(sk) = sk.filter(|n| valid_skill_name(n)) {
                    out.push(ClaudeSkillEvent::Used(sk.to_string()));
                }
            } else if matches!(tname, "Read" | "read_file") {
                let fp = input
                    .get("file_path")
                    .or_else(|| input.get("Path"))
                    .and_then(Value::as_str);
                if let Some(sk) = fp.and_then(skill_name_from_path) {
                    out.push(ClaudeSkillEvent::Used(sk.to_string()));
                }
            }
        }
    } else if let Some(text) = content.as_str() {
        if text.contains("<command-name>") {
            let mut cmds = Vec::new();
            extract_command_names(text, global_dir, &mut cmds);
            for name in cmds {
                out.push(ClaudeSkillEvent::Used(name));
            }
        }
    }
}

fn parse_agy_line(line: &[u8], out: &mut Vec<AgySkillEvent>) {
    if line.is_empty()
        || (!contains_bytes(line, b"CHECKPOINT")
            && !contains_bytes(line, b"SKILL.md")
            && !contains_bytes(line, b"\"Skill\"")
            && !contains_bytes(line, b"\"skill\""))
    {
        return;
    }
    let Ok(rec) = serde_json::from_slice::<Value>(line) else {
        return;
    };
    let rtype = rec.get("type").and_then(Value::as_str).unwrap_or("");
    if rtype == "CHECKPOINT" {
        let step = rec.get("step_index").and_then(Value::as_i64);
        out.push(AgySkillEvent::Checkpoint(step));
        return;
    }
    if rtype == "PLANNER_RESPONSE" {
        let mut found = Vec::new();
        extract_agy_tool_call_skills(&rec, &mut found);
        for sk in found {
            out.push(AgySkillEvent::Used(sk));
        }
    }
}

fn parse_complete_lines_at<E>(
    buf: &[u8],
    base_offset: u64,
    mut parse_line: impl FnMut(&[u8], &mut Vec<E>),
    out: &mut VecDeque<(u64, E)>,
) -> (u64, Vec<u8>) {
    let mut pos = 0usize;
    let mut tmp = Vec::new();
    while let Some(rel_nl) = buf[pos..].iter().position(|&b| b == b'\n') {
        let line_end = pos + rel_nl;
        tmp.clear();
        parse_line(&buf[pos..line_end], &mut tmp);
        let line_off = base_offset + pos as u64;
        for ev in tmp.drain(..) {
            out.push_back((line_off, ev));
        }
        pos = line_end + 1;
    }
    let complete_end = base_offset + pos as u64;
    let trailing = if buf.len() - pos <= MAX_LINE_CARRY_BYTES {
        buf[pos..].to_vec()
    } else {
        Vec::new()
    };
    (complete_end, trailing)
}

fn read_append_delta(
    path: &Path,
    settings: &BTreeMap<String, Value>,
    fh: &mut fs::File,
    fstamp: FileStamp,
    from: u64,
) -> Option<Vec<u8>> {
    if let Some(tail) = crate::transcript_tail::read_warm_suffix(path, settings) {
        if (tail.dev, tail.ino) == (fstamp.dev, fstamp.ino) && tail.size == fstamp.len && tail.file_start <= from {
            let off = (from - tail.file_start) as usize;
            return Some(tail.as_slice()[off..].to_vec());
        }
    }
    fh.seek(SeekFrom::Start(from)).ok()?;
    let want = (fstamp.len - from) as usize;
    let mut delta = Vec::with_capacity(want);
    fh.take(fstamp.len - from).read_to_end(&mut delta).ok()?;
    Some(delta)
}

fn materialize_claude(
    events: &VecDeque<(u64, ClaudeSkillEvent)>,
    trailing_partial: &[u8],
    complete_end: u64,
    win_start: u64,
    global_dir: &Path,
) -> (Vec<String>, HashSet<String>) {
    let mut prev_span: Vec<String> = Vec::new();
    let mut cur_span: Vec<String> = Vec::new();
    let mut cur_restored: HashSet<String> = HashSet::new();
    let mut boundary_count = 0usize;
    let mut apply = |ev: &ClaudeSkillEvent| match ev {
        ClaudeSkillEvent::Boundary => {
            prev_span = std::mem::take(&mut cur_span);
            cur_restored.clear();
            boundary_count += 1;
        }
        ClaudeSkillEvent::Restored(name) => {
            cur_restored.insert(name.clone());
        }
        ClaudeSkillEvent::Used(name) => {
            push_unique(&mut cur_span, name);
        }
    };
    for (off, ev) in events {
        if win_start == 0 || *off > win_start {
            apply(ev);
        }
    }
    if !trailing_partial.is_empty() && (win_start == 0 || complete_end > win_start) {
        let mut eof_evs = Vec::new();
        parse_claude_line(trailing_partial, global_dir, &mut eof_evs);
        for ev in &eof_evs {
            apply(ev);
        }
    }
    if boundary_count > 0 {
        (prev_span, cur_restored)
    } else {
        (cur_span, HashSet::new())
    }
}

fn claude_covers(entry: &CachedScan<ClaudeSkillEvent>, win_start: u64) -> bool {
    if entry.window_start <= win_start {
        return true;
    }
    entry
        .events
        .iter()
        .filter(|(off, ev)| (win_start == 0 || *off > win_start) && matches!(ev, ClaudeSkillEvent::Boundary))
        .count()
        >= 2
}

pub(super) fn has_claude_cache_entry(path: &Path, global_dir: &Path, stamp: FileStamp, win_start: u64) -> bool {
    let key = (path.to_path_buf(), global_dir.to_path_buf());
    skill_scan_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .claude
        .get(&key)
        .is_some_and(|e| e.stamp == stamp && claude_covers(e, win_start))
}

pub(super) fn push_claude_skill_line(
    line: &[u8],
    line_start: u64,
    has_nl: bool,
    global_dir: &Path,
    events: &mut VecDeque<(u64, ClaudeSkillEvent)>,
    trailing: &mut Vec<u8>,
) {
    if has_nl {
        let stripped = line.strip_suffix(b"\n").unwrap_or(line);
        let mut tmp = Vec::new();
        parse_claude_line(stripped, global_dir, &mut tmp);
        for ev in tmp {
            events.push_back((line_start, ev));
        }
    } else if line.len() <= MAX_LINE_CARRY_BYTES {
        *trailing = line.to_vec();
    }
}

/// Seed `SKILL_SCAN_CACHE` from another full-window transcript scan (e.g. PreCompact `sync_transcript_withdrawals`)
/// so the subsequent `SessionStart(compact)` `compaction-block` hits incremental append-delta instead of re-reading 16 MiB.
#[allow(clippy::too_many_arguments)]
pub(super) fn seed_claude_cache(
    path: &Path,
    global_dir: &Path,
    fh: &mut fs::File,
    stamp: FileStamp,
    window_start: u64,
    complete_end: u64,
    events: VecDeque<(u64, ClaudeSkillEvent)>,
    trailing_partial: Vec<u8>,
) {
    let Some(probe) = read_skill_probe(fh, complete_end) else {
        return;
    };
    let key = (path.to_path_buf(), global_dir.to_path_buf());
    skill_scan_cache().lock().unwrap_or_else(|e| e.into_inner()).insert_claude(
        key,
        CachedScan {
            tick: 0,
            stamp,
            window_start,
            complete_end,
            probe,
            events,
            trailing_partial,
        },
    );
}

pub(crate) fn scan_claude_transcript(
    global_dir: &Path,
    settings: &BTreeMap<String, Value>,
    transcript: &str,
    scan_bytes: u64,
) -> (Vec<String>, HashSet<String>) {
    if transcript.is_empty() || scan_bytes == 0 {
        return (Vec::new(), HashSet::new());
    }
    let path = Path::new(transcript);
    let key = (path.to_path_buf(), global_dir.to_path_buf());

    // Fast path 1: settled unchanged regular transcript -> 0 bytes read, 0 opens.
    let smeta = match fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_file() => m,
        _ => {
            skill_scan_cache().lock().unwrap_or_else(|e| e.into_inner()).claude.remove(&key);
            return (Vec::new(), HashSet::new());
        }
    };
    let sstamp = FileStamp::from_meta(&smeta);
    let swin_start = sstamp.len.saturating_sub(scan_bytes);
    let cached = {
        let mut guard = skill_scan_cache().lock().unwrap_or_else(|e| e.into_inner());
        let tick = guard.next_tick();
        guard.claude.get_mut(&key).map(|e| {
            e.tick = tick;
            e.clone()
        })
    };
    if let Some(entry) = cached.as_ref().filter(|e| sstamp.settled() && e.stamp == sstamp && claude_covers(e, swin_start)) {
        return materialize_claude(&entry.events, &entry.trailing_partial, entry.complete_end, swin_start, global_dir);
    }

    let mut opts = OpenOptions::new();
    opts.read(true);
    // fail-open-allow: unreadable or symlinked transcript yields empty skills pointer, matching prior read_tail fail-open.
    let Ok(mut fh) = fleetd_infra::fs::open_no_follow(path, &mut opts, true) else {
        skill_scan_cache().lock().unwrap_or_else(|e| e.into_inner()).claude.remove(&key);
        return (Vec::new(), HashSet::new());
    };
    let Ok(meta) = fh.metadata() else { return (Vec::new(), HashSet::new()) };
    if !meta.file_type().is_file() {
        skill_scan_cache().lock().unwrap_or_else(|e| e.into_inner()).claude.remove(&key);
        return (Vec::new(), HashSet::new());
    }
    let fstamp = FileStamp::from_meta(&meta);
    let fsize = fstamp.len;
    let win_start = fsize.saturating_sub(scan_bytes);

    if let Some(mut entry) = cached {
        if entry.stamp == fstamp && claude_covers(&entry, win_start) {
            if read_skill_probe(&mut fh, entry.complete_end) == Some(entry.probe) {
                return materialize_claude(&entry.events, &entry.trailing_partial, entry.complete_end, win_start, global_dir);
            }
        } else if entry.stamp.dev == fstamp.dev
            && entry.stamp.ino == fstamp.ino
            && fsize > entry.stamp.len
            && entry.complete_end <= fsize
            && fsize - entry.complete_end < scan_bytes
            && read_skill_probe(&mut fh, entry.complete_end) == Some(entry.probe)
        {
            if let Some(delta) = read_append_delta(path, settings, &mut fh, fstamp, entry.complete_end) {
                let (new_complete, new_trailing) =
                    parse_complete_lines_at(&delta, entry.complete_end, |l, evs| parse_claude_line(l, global_dir, evs), &mut entry.events);
                let keep_start = entry.window_start.max(fsize.saturating_sub(MAX_SCAN_BYTES));
                if keep_start > 0 {
                    while entry.events.front().is_some_and(|(off, _)| *off <= keep_start) {
                        entry.events.pop_front();
                    }
                }
                entry.window_start = keep_start;
                entry.complete_end = new_complete;
                entry.trailing_partial = new_trailing;
                entry.stamp = fstamp;
                if claude_covers(&entry, win_start) {
                    if let Some(next_probe) = read_skill_probe(&mut fh, entry.complete_end) {
                        entry.probe = next_probe;
                        let out = materialize_claude(&entry.events, &entry.trailing_partial, entry.complete_end, win_start, global_dir);
                        skill_scan_cache().lock().unwrap_or_else(|e| e.into_inner()).insert_claude(key, entry);
                        return out;
                    }
                }
            }
        }
    }

    // Cold miss / rewrite / widened window: progressive 1 MiB backward scan, then populate cache
    // (and seed `condense::TRANSCRIPT_WITHDRAWAL_CACHE` when the full 16 MiB window was covered).
    let mut chunks: Vec<Vec<(u64, ClaudeSkillEvent)>> = Vec::new();
    let mut wd_chunks: Vec<Vec<super::condense::IndexedWithdrawalEvent>> = Vec::new();
    let mut seen_boundaries = 0usize;
    let scanned = scan_tail_chunks_backward(path, settings, scan_bytes, Some((fh, fsize)), |chunk_start, slice| {
        let mut events = Vec::new();
        let mut wd_events = Vec::new();
        let mut pos = 0usize;
        let mut tmp = Vec::new();
        while pos < slice.len() {
            let line_end = slice[pos..].iter().position(|&b| b == b'\n').map_or(slice.len(), |r| pos + r);
            if line_end < slice.len() {
                let raw_line = &slice[pos..line_end];
                let line_off = chunk_start + pos as u64;
                tmp.clear();
                parse_claude_line(raw_line, global_dir, &mut tmp);
                for ev in tmp.drain(..) {
                    if matches!(ev, ClaudeSkillEvent::Boundary) {
                        seen_boundaries += 1;
                    }
                    events.push((line_off, ev));
                }
                if let Some(wd) = super::condense::parse_withdrawal_line_indexed(raw_line, line_off) {
                    wd_events.push(wd);
                }
            }
            pos = if line_end < slice.len() { line_end + 1 } else { slice.len() };
        }
        chunks.push(events);
        wd_chunks.push(wd_events);
        seen_boundaries >= 2
    });
    let Some((lowest_start, scanned_size, complete_end, trailing_partial)) = scanned else {
        return (Vec::new(), HashSet::new());
    };
    let mut events = VecDeque::new();
    for ev in chunks.into_iter().rev().flatten() {
        events.push_back(ev);
    }
    let out = materialize_claude(&events, &trailing_partial, complete_end, scanned_size.saturating_sub(scan_bytes), global_dir);
    let mut opts2 = OpenOptions::new();
    opts2.read(true);
    // fail-open-allow: cache population only; scan already computed accurate output without failing open
    if let Ok(mut pfh) = fleetd_infra::fs::open_no_follow(path, &mut opts2, true) {
        if let Ok(pmeta) = pfh.metadata() {
            let pstamp = FileStamp::from_meta(&pmeta);
            if pmeta.file_type().is_file() && pstamp.len == scanned_size {
                if lowest_start <= scanned_size.saturating_sub(super::condense::TRANSCRIPT_WITHDRAW_SCAN_BYTES) {
                    let wd_all: Vec<super::condense::IndexedWithdrawalEvent> =
                        wd_chunks.into_iter().rev().flatten().collect();
                    let wd_eof = super::condense::parse_withdrawal_line_indexed(&trailing_partial, complete_end);
                    super::condense::seed_transcript_withdrawal_cache(
                        path,
                        &mut pfh,
                        pstamp,
                        lowest_start,
                        complete_end,
                        wd_all,
                        wd_eof,
                    );
                }
                if let Some(probe) = read_skill_probe(&mut pfh, complete_end) {
                    skill_scan_cache().lock().unwrap_or_else(|e| e.into_inner()).insert_claude(
                        key,
                        CachedScan {
                            tick: 0,
                            stamp: pstamp,
                            window_start: lowest_start,
                            complete_end,
                            probe,
                            events,
                            trailing_partial,
                        },
                    );
                }
            }
        }
    }
    out
}

fn materialize_agy(
    events: &VecDeque<(u64, AgySkillEvent)>,
    trailing_partial: &[u8],
    complete_end: u64,
    win_start: u64,
    checkpoint_step: i64,
) -> Vec<String> {
    let mut prev_span: Vec<String> = Vec::new();
    let mut cur_span: Vec<String> = Vec::new();
    let mut checkpoint_count = 0usize;
    let mut hit_target = false;
    let mut apply = |ev: &AgySkillEvent| -> bool {
        match ev {
            AgySkillEvent::Checkpoint(step) => {
                prev_span = std::mem::take(&mut cur_span);
                checkpoint_count += 1;
                *step == Some(checkpoint_step)
            }
            AgySkillEvent::Used(name) => {
                push_unique(&mut cur_span, name);
                false
            }
        }
    };
    for (off, ev) in events {
        if (win_start == 0 || *off > win_start) && apply(ev) {
            hit_target = true;
            break;
        }
    }
    if !hit_target && !trailing_partial.is_empty() && (win_start == 0 || complete_end > win_start) {
        let mut eof_evs = Vec::new();
        parse_agy_line(trailing_partial, &mut eof_evs);
        for ev in &eof_evs {
            if apply(ev) {
                hit_target = true;
                break;
            }
        }
    }
    if hit_target || checkpoint_count > 0 {
        prev_span
    } else {
        cur_span
    }
}

fn agy_covers(entry: &CachedScan<AgySkillEvent>, win_start: u64, checkpoint_step: i64) -> bool {
    if entry.window_start <= win_start {
        return true;
    }
    entry
        .events
        .iter()
        .filter(|(off, ev)| {
            (win_start == 0 || *off > win_start)
                && matches!(ev, AgySkillEvent::Checkpoint(s) if s.is_none_or(|v| v <= checkpoint_step))
        })
        .count()
        >= 2
}

/// Scan the tail of an Antigravity (`agy`) `transcript.jsonl` incrementally (backed by `SKILL_SCAN_CACHE`,
/// falling back to non-overlapping 1 MiB backward chunks reusing any warm `transcript_tail` suffix) for
/// skills read via `PLANNER_RESPONSE` `read_file` tool calls (`.../SKILL.md`) before `checkpoint_step`.
pub(crate) fn scan_agy_transcript(
    settings: &BTreeMap<String, Value>,
    transcript: &str,
    checkpoint_step: i64,
    scan_bytes: u64,
) -> Vec<String> {
    if transcript.is_empty() || scan_bytes == 0 {
        return Vec::new();
    }
    let path = Path::new(transcript);
    let key = path.to_path_buf();

    let smeta = match fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_file() => m,
        _ => {
            skill_scan_cache().lock().unwrap_or_else(|e| e.into_inner()).agy.remove(&key);
            return Vec::new();
        }
    };
    let sstamp = FileStamp::from_meta(&smeta);
    let swin_start = sstamp.len.saturating_sub(scan_bytes);
    let cached = {
        let mut guard = skill_scan_cache().lock().unwrap_or_else(|e| e.into_inner());
        let tick = guard.next_tick();
        guard.agy.get_mut(&key).map(|e| {
            e.tick = tick;
            e.clone()
        })
    };
    if let Some(entry) = cached.as_ref().filter(|e| sstamp.settled() && e.stamp == sstamp && agy_covers(e, swin_start, checkpoint_step)) {
        return materialize_agy(&entry.events, &entry.trailing_partial, entry.complete_end, swin_start, checkpoint_step);
    }

    let mut opts = OpenOptions::new();
    opts.read(true);
    // fail-open-allow: unreadable or symlinked transcript yields empty skills pointer, matching prior read_tail fail-open.
    let Ok(mut fh) = fleetd_infra::fs::open_no_follow(path, &mut opts, true) else {
        skill_scan_cache().lock().unwrap_or_else(|e| e.into_inner()).agy.remove(&key);
        return Vec::new();
    };
    let Ok(meta) = fh.metadata() else { return Vec::new() };
    if !meta.file_type().is_file() {
        skill_scan_cache().lock().unwrap_or_else(|e| e.into_inner()).agy.remove(&key);
        return Vec::new();
    }
    let fstamp = FileStamp::from_meta(&meta);
    let fsize = fstamp.len;
    let win_start = fsize.saturating_sub(scan_bytes);

    if let Some(mut entry) = cached {
        if entry.stamp == fstamp && agy_covers(&entry, win_start, checkpoint_step) {
            if read_skill_probe(&mut fh, entry.complete_end) == Some(entry.probe) {
                return materialize_agy(&entry.events, &entry.trailing_partial, entry.complete_end, win_start, checkpoint_step);
            }
        } else if entry.stamp.dev == fstamp.dev
            && entry.stamp.ino == fstamp.ino
            && fsize > entry.stamp.len
            && entry.complete_end <= fsize
            && fsize - entry.complete_end < scan_bytes
            && read_skill_probe(&mut fh, entry.complete_end) == Some(entry.probe)
        {
            if let Some(delta) = read_append_delta(path, settings, &mut fh, fstamp, entry.complete_end) {
                let (new_complete, new_trailing) =
                    parse_complete_lines_at(&delta, entry.complete_end, parse_agy_line, &mut entry.events);
                let keep_start = entry.window_start.max(fsize.saturating_sub(MAX_SCAN_BYTES));
                if keep_start > 0 {
                    while entry.events.front().is_some_and(|(off, _)| *off <= keep_start) {
                        entry.events.pop_front();
                    }
                }
                entry.window_start = keep_start;
                entry.complete_end = new_complete;
                entry.trailing_partial = new_trailing;
                entry.stamp = fstamp;
                if agy_covers(&entry, win_start, checkpoint_step) {
                    if let Some(next_probe) = read_skill_probe(&mut fh, entry.complete_end) {
                        entry.probe = next_probe;
                        let out = materialize_agy(&entry.events, &entry.trailing_partial, entry.complete_end, win_start, checkpoint_step);
                        skill_scan_cache().lock().unwrap_or_else(|e| e.into_inner()).insert_agy(key, entry);
                        return out;
                    }
                }
            }
        }
    }

    let mut chunks: Vec<Vec<(u64, AgySkillEvent)>> = Vec::new();
    let mut checkpoints_up_to_target = 0usize;
    let scanned = scan_tail_chunks_backward(path, settings, scan_bytes, Some((fh, fsize)), |chunk_start, slice| {
        let mut events = Vec::new();
        let mut pos = 0usize;
        let mut tmp = Vec::new();
        while pos < slice.len() {
            let line_end = slice[pos..].iter().position(|&b| b == b'\n').map_or(slice.len(), |r| pos + r);
            if line_end < slice.len() {
                tmp.clear();
                parse_agy_line(&slice[pos..line_end], &mut tmp);
                let line_off = chunk_start + pos as u64;
                for ev in tmp.drain(..) {
                    if let AgySkillEvent::Checkpoint(step) = ev {
                        if step.is_none_or(|s| s <= checkpoint_step) {
                            checkpoints_up_to_target += 1;
                        }
                    }
                    events.push((line_off, ev));
                }
            }
            pos = if line_end < slice.len() { line_end + 1 } else { slice.len() };
        }
        chunks.push(events);
        checkpoints_up_to_target >= 2
    });
    let Some((lowest_start, scanned_size, complete_end, trailing_partial)) = scanned else {
        return Vec::new();
    };
    let mut events = VecDeque::new();
    for ev in chunks.into_iter().rev().flatten() {
        events.push_back(ev);
    }
    let out = materialize_agy(&events, &trailing_partial, complete_end, scanned_size.saturating_sub(scan_bytes), checkpoint_step);
    let mut opts2 = OpenOptions::new();
    opts2.read(true);
    // fail-open-allow: cache population only; scan already computed accurate output without failing open
    if let Ok(mut pfh) = fleetd_infra::fs::open_no_follow(path, &mut opts2, true) {
        if let Ok(pmeta) = pfh.metadata() {
            let pstamp = FileStamp::from_meta(&pmeta);
            if pmeta.file_type().is_file() && pstamp.len == scanned_size {
                if let Some(probe) = read_skill_probe(&mut pfh, complete_end) {
                    skill_scan_cache().lock().unwrap_or_else(|e| e.into_inner()).insert_agy(
                        key,
                        CachedScan {
                            tick: 0,
                            stamp: pstamp,
                            window_start: lowest_start,
                            complete_end,
                            probe,
                            events,
                            trailing_partial,
                        },
                    );
                }
            }
        }
    }
    out
}

fn join_capped(names: &[String], max_bytes: usize) -> String {
    let total = names.len().min(MAX_SKILLS_PER_LIST);
    let mut out = String::new();
    let mut shown = 0usize;
    for (idx, name) in names.iter().take(total).enumerate() {
        let sep = if idx == 0 { "" } else { ", " };
        let remaining = names.len().saturating_sub(idx + 1);
        let suffix_reserve = if remaining > 0 { format!(", +{remaining} more").len() } else { 0 };
        if out.len() + sep.len() + name.len() + suffix_reserve > max_bytes {
            break;
        }
        out.push_str(sep);
        out.push_str(name);
        shown += 1;
    }
    let omitted = names.len().saturating_sub(shown);
    if omitted > 0 {
        if !out.is_empty() {
            out.push_str(", ");
        }
        out.push_str(&format!("+{omitted} more"));
    }
    out
}

fn format_line(
    global_dir: &Path,
    missing_used: &[String],
    missing_owner: &[String],
    missing_standing: &[String],
    agy: bool,
) -> String {
    let mut sections: Vec<(&str, &[String])> = Vec::with_capacity(3);
    if !missing_used.is_empty() {
        sections.push(("used before compaction: ", missing_used));
    }
    if !missing_owner.is_empty() {
        sections.push(("named by owner: ", missing_owner));
    }
    if !missing_standing.is_empty() {
        sections.push(("standing: ", missing_standing));
    }
    if sections.is_empty() {
        return String::new();
    }
    let hub = global_dir.join(SKILLS_HUB_DIR);
    let how = if agy {
        format!("read {}/<name>/SKILL.md", hub.display())
    } else {
        format!("Skill tool or read {}/<name>/SKILL.md", hub.display())
    };
    let head = "SKILLS (reload if needed): ";
    let tail = format!(" ({how}).");
    let body_budget = MAX_LINE_BYTES.saturating_sub(head.len() + tail.len());
    if body_budget < 24 {
        return String::new();
    }
    let prefix_bytes: usize =
        sections.iter().map(|(lbl, _)| lbl.len()).sum::<usize>() + sections.len().saturating_sub(1) * 2;
    let mut avail = body_budget.saturating_sub(prefix_bytes);
    let mut rendered: Vec<String> = Vec::with_capacity(sections.len());
    for (idx, (label, names)) in sections.iter().enumerate() {
        let remaining = sections.len() - idx;
        let share = if remaining == 1 {
            avail
        } else {
            (avail / remaining).max(40)
        };
        let list = join_capped(names, share.max(if sections.len() > 1 { 40 } else { 0 }));
        avail = avail.saturating_sub(list.len());
        rendered.push(format!("{label}{list}"));
    }
    let body = rendered.join("; ");
    format!("{head}{body}{tail}")
}

/// One-line post-compaction skills pointer for Claude Code, OpenCode, Devin, and other `SessionStart(compact)`
/// harnesses. Empty when every skill in use before, every skill the owner named, and every standing skill is already
/// restored in `invoked_skills`.
#[cfg(test)]
pub(crate) fn carry_line(
    global_dir: &Path,
    settings: &BTreeMap<String, Value>,
    transcript: &str,
    owner_named: &[String],
) -> String {
    carry_line_with_used(global_dir, settings, transcript, &[], owner_named)
}

/// Pre-scanned Claude Code transcript skills state so `fold_carry` can scan the transcript once and
/// re-render the SKILLS line in memory if the manifest contributes additional owner-named skills.
pub(crate) struct ClaudeCarryScan {
    standing: Vec<String>,
    used_before: Vec<String>,
    restored_after: HashSet<String>,
}

pub(crate) fn scan_claude_for_carry(
    global_dir: &Path,
    settings: &BTreeMap<String, Value>,
    transcript: &str,
    extra_used: &[String],
) -> ClaudeCarryScan {
    let standing = standing_skills(global_dir, settings);
    let (mut used_before, restored_after) = scan_claude_transcript(global_dir, settings, transcript, MAX_SCAN_BYTES);
    for sk in extra_used {
        push_unique(&mut used_before, sk.trim());
    }
    ClaudeCarryScan { standing, used_before, restored_after }
}

impl ClaudeCarryScan {
    pub(crate) fn format_for_owner_named(&self, global_dir: &Path, owner_named: &[String]) -> String {
        let missing_used: Vec<String> = self
            .used_before
            .iter()
            .filter(|s| !self.restored_after.contains(s.as_str()))
            .cloned()
            .collect();
        let missing_used_set: HashSet<&str> = missing_used.iter().map(String::as_str).collect();
        let mut missing_owner: Vec<String> = Vec::new();
        for sk in owner_named {
            let s = sk.trim();
            if !self.restored_after.contains(s) && !missing_used_set.contains(s) {
                push_unique(&mut missing_owner, s);
            }
        }
        let missing_owner_set: HashSet<&str> = missing_owner.iter().map(String::as_str).collect();
        let missing_standing: Vec<String> = self
            .standing
            .iter()
            .filter(|s| {
                !self.restored_after.contains(s.as_str())
                    && !missing_used_set.contains(s.as_str())
                    && !missing_owner_set.contains(s.as_str())
            })
            .cloned()
            .collect();
        format_line(global_dir, &missing_used, &missing_owner, &missing_standing, false)
    }
}

/// Same as [`carry_line`], additionally merging harness-reported pre-compaction skill names (e.g., OpenCode's
/// `payload.used_skills` where the harness has no JSONL `transcript_path`).
pub(crate) fn carry_line_with_used(
    global_dir: &Path,
    settings: &BTreeMap<String, Value>,
    transcript: &str,
    extra_used: &[String],
    owner_named: &[String],
) -> String {
    scan_claude_for_carry(global_dir, settings, transcript, extra_used).format_for_owner_named(global_dir, owner_named)
}

/// One-line post-`CHECKPOINT` skills pointer for Antigravity (`agy`). Since `agy` drops `read_file` skill bodies
/// at `CHECKPOINT`, names every skill read before the checkpoint, every skill the owner named, and every standing skill
/// from `skills.front`.
pub(crate) fn carry_line_agy(
    global_dir: &Path,
    settings: &BTreeMap<String, Value>,
    transcript: &str,
    checkpoint_step: i64,
    owner_named: &[String],
) -> String {
    let standing = standing_skills(global_dir, settings);
    let used_before = scan_agy_transcript(settings, transcript, checkpoint_step, MAX_SCAN_BYTES);
    let used_set: HashSet<&str> = used_before.iter().map(String::as_str).collect();
    let mut missing_owner: Vec<String> = Vec::new();
    for sk in owner_named {
        let s = sk.trim();
        if !used_set.contains(s) {
            push_unique(&mut missing_owner, s);
        }
    }
    let missing_owner_set: HashSet<&str> = missing_owner.iter().map(String::as_str).collect();
    let missing_standing: Vec<String> = standing
        .into_iter()
        .filter(|s| !used_set.contains(s.as_str()) && !missing_owner_set.contains(s.as_str()))
        .collect();
    format_line(global_dir, &used_before, &missing_owner, &missing_standing, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn scratch(tag: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("fleetd-hooks-skills-{tag}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn seed_hub(global: &Path, names: &[&str]) {
        for name in names {
            let dir = global.join("skills-hub").join(name);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("SKILL.md"), format!("# {name}\n")).unwrap();
        }
    }

    // danger: lost-data: post-compaction carry silently loses skills dropped by Claude's invoked_skills cap, Read SKILL.md skills, and standing skills
    #[test]
    fn claude_carry_names_dropped_read_and_standing_skills_and_omits_already_restored() {
        let dir = scratch("claude-dropped");
        seed_hub(&dir, &["away", "commonsense", "generalize", "learn", "meld", "read-only-skill", "fix"]);
        let tr = dir.join("sess.jsonl");
        let lines = [
            json!({"type":"assistant","message":{"content":[{"type":"tool_use","name":"Skill","input":{"skill":"away"}}]}}),
            json!({"type":"assistant","message":{"content":[{"type":"tool_use","name":"Skill","input":{"skill":"learn"}}]}}),
            json!({"type":"assistant","message":{"content":[{"type":"tool_use","name":"Skill","input":{"skill":"fix"}}]}}),
            json!({"type":"assistant","message":{"content":[{"type":"tool_use","name":"Read","input":{"file_path": dir.join("skills-hub/read-only-skill/SKILL.md").to_string_lossy()}}]}}),
            json!({"type":"user","message":{"content":"<command-name>/compact</command-name>"}}),
            json!({"type":"system","subtype":"compact_boundary"}),
            json!({"type":"attachment","attachment":{"type":"invoked_skills","skills":[{"name":"fix","content":"..."}]}}),
        ];
        fs::write(&tr, lines.iter().map(|v| v.to_string()).collect::<Vec<_>>().join("\n") + "\n").unwrap();

        let settings = BTreeMap::from([("skills.front".into(), json!(["away", "commonsense", "generalize", "learn", "meld", "fix", "retired-absent"]))]);
        let line = carry_line(&dir, &settings, tr.to_str().unwrap(), &[]);
        assert!(line.starts_with("SKILLS (reload if needed): ") && !line.contains('\n'), "got: {line}");
        assert!(line.contains("used before compaction: away, learn, read-only-skill"), "got: {line}");
        assert!(line.contains("standing: commonsense, generalize, meld"), "got: {line}");
        assert!(!line.contains("fix") && !line.contains("compact,") && !line.contains("retired-absent"), "got: {line}");
        assert!(line.contains("Skill tool or read "), "got: {line}");

        let plain = carry_line(&dir, &settings, "", &[]);
        assert!(plain.contains("standing: away, commonsense, generalize, learn, meld, fix") && !plain.contains("retired-absent"), "got: {plain}");
        let delta = BTreeMap::from([("skills.front".into(), json!({"add": ["read-only-skill"], "drop": ["away"]}))]);
        let got = standing_skills(&dir, &delta);
        assert!(got.iter().any(|s| s == "read-only-skill") && got.iter().any(|s| s == "commonsense") && !got.iter().any(|s| s == "away"), "got: {got:?}");

        let tr_full = dir.join("full.jsonl");
        let full = [
            json!({"type":"assistant","message":{"content":[{"type":"tool_use","name":"Skill","input":{"skill":"away"}}]}}),
            json!({"type":"system","subtype":"compact_boundary"}),
            json!({"type":"attachment","attachment":{"type":"invoked_skills","skills":[{"name":"away"},{"name":"commonsense"},{"name":"generalize"},{"name":"learn"},{"name":"meld"},{"name":"fix"}]}}),
        ];
        fs::write(&tr_full, full.iter().map(|v| v.to_string()).collect::<Vec<_>>().join("\n") + "\n").unwrap();
        assert_eq!(carry_line(&dir, &settings, tr_full.to_str().unwrap(), &[]), "");

        let link = dir.join("link.jsonl");
        symlink(&tr, &link).unwrap();
        let (used, restored) = scan_claude_transcript(&dir, &settings, link.to_str().unwrap(), MAX_SCAN_BYTES);
        assert!(used.is_empty() && restored.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    // danger: lost-data: agy post-checkpoint carry loses read_file skills and standing skills across CHECKPOINT,
    // and false-positives on GENERIC tool output or run_command paths crowd out real skills within MAX_LINE_BYTES
    #[test]
    fn agy_carry_names_read_skills_before_checkpoint_and_ignores_system_listing() {
        let dir = scratch("agy-checkpoint");
        seed_hub(&dir, &["away", "commonsense", "generalize", "learn", "meld", "fold", "rust"]);
        let tr = dir.join("transcript.jsonl");
        let lines = [
            json!({"type":"SYSTEM_MESSAGE","step_index":1,"content": format!("Available: {}/rust/SKILL.md", dir.join("skills-hub").display())}),
            json!({"type":"PLANNER_RESPONSE","step_index":2,"tool_calls":[
                {"name":"read_file","args":{"Path": format!("\"{}/fold/SKILL.md\"", dir.join("skills-hub").display())}},
                {"name":"run_command","args":{"CommandLine": "git add contrib/cultures/arc/skills/build/SKILL.md"}}
            ]}),
            json!({"type":"GENERIC","step_index":3,"content": format!("ls output: {}/courtroom/SKILL.md {}/dnd-party/SKILL.md", dir.join("skills-hub").display(), dir.join("skills-hub").display())}),
            json!({"type":"CHECKPOINT","step_index":4,"content":"summary without fold"}),
        ];
        fs::write(&tr, lines.iter().map(|v| v.to_string()).collect::<Vec<_>>().join("\n") + "\n").unwrap();
        let settings = BTreeMap::from([("skills.front".into(), json!(["away", "commonsense", "generalize", "learn", "meld"]))]);

        let line = carry_line_agy(&dir, &settings, tr.to_str().unwrap(), 4, &[]);
        assert!(line.contains("used before compaction: fold") && !line.contains("rust"), "got: {line}");
        assert!(
            !line.contains("courtroom") && !line.contains("dnd-party") && !line.contains("build"),
            "GENERIC outputs and run_command args must not pollute agy used skills: {line}"
        );
        assert!(line.contains("standing: away, commonsense, generalize, learn, meld"), "got: {line}");
        assert!(line.contains(&format!("read {}/<name>/SKILL.md", dir.join("skills-hub").display())), "got: {line}");

        let owner_words = vec![
            super::super::owners::OwnerWord::of_row(&json!({
                "id": "w1",
                "ts": "2026-12-22T11:38:35Z",
                "text": "im /away to /reframe and $orca-cli (not /build/foo or http://x/fix or and/or)",
            }))
            .unwrap(),
            super::super::owners::OwnerWord::of_row(&json!({
                "id": "w2",
                "ts": "2026-12-22T11:55:57Z",
                "text": "use /SOP please",
            }))
            .unwrap(),
        ];
        seed_hub(&dir, &["reframe", "sop", "orca-cli", "build", "fix"]);
        let named = extract_owner_named_skills(&dir, &owner_words);
        assert_eq!(named, vec!["sop".to_string(), "away".to_string(), "reframe".to_string(), "orca-cli".to_string()]);
        let agy_named = carry_line_agy(&dir, &settings, tr.to_str().unwrap(), 4, &named);
        assert!(agy_named.contains("used before compaction: fold; named by owner: sop, away, reframe, orca-cli; standing: commonsense, generalize, learn, meld"), "got: {agy_named}");
        let _ = fs::remove_dir_all(&dir);
    }

    /// danger: stuck: compaction-block reads 16 MiB unconditionally in skills::scan_claude_transcript on every
    /// compaction even when the last two compact_boundary markers fit inside 1 MiB.
    #[cfg(target_os = "linux")]
    #[test]
    fn scan_claude_transcript_stops_at_small_tail_when_two_boundaries_fit() {
        let dir = scratch("claude-expanding-tail");
        seed_hub(&dir, &["away", "build", "fix", "old-before-prev"]);
        let tr = dir.join("big-sess.jsonl");
        let pad = "x".repeat(4000);
        let mut body = String::with_capacity(11 * 1024 * 1024);
        body.push_str(&format!(
            "{}\n",
            json!({"type":"assistant","message":{"content":[{"type":"tool_use","name":"Skill","input":{"skill":"old-before-prev"}}]}})
        ));
        let user_line = format!("{}\n", json!({"type": "user", "message": {"content": pad}}));
        for _ in 0..2400 {
            body.push_str(&user_line);
        }
        // Two boundaries inside the final ~200 KiB: progressive scan must stop at 1 MiB and find only `build` + restored `fix`.
        body.push_str(&format!("{}\n", json!({"type":"system","subtype":"compact_boundary"})));
        body.push_str(&format!(
            "{}\n",
            json!({"type":"assistant","message":{"content":[{"type":"tool_use","name":"Skill","input":{"skill":"build"}}]}}),
        ));
        for _ in 0..20 {
            body.push_str(&user_line);
        }
        body.push_str(&format!("{}\n", json!({"type":"system","subtype":"compact_boundary"})));
        body.push_str(&format!(
            "{}\n",
            json!({"type":"attachment","attachment":{"type":"invoked_skills","skills":[{"name":"fix"}]}}),
        ));
        fs::write(&tr, &body).unwrap();
        let settings = BTreeMap::new();

        let b = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let (used, restored) = scan_claude_transcript(&dir, &settings, tr.to_str().unwrap(), MAX_SCAN_BYTES);
        let d = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(b);
        assert_eq!(used, vec!["build".to_string()]);
        assert!(restored.contains("fix"));
        assert!(
            d < 2 * 1024 * 1024,
            "progressive tail scan must stop at 1 MiB when two compact_boundary markers fit (< 2 MiB, got {d} B)"
        );

        // Expansion parity: when only one boundary fits inside 1 MiB and the skill lies ~2.5 MiB back,
        // progressive scan must expand to 4 MiB and still recover `away`.
        let tr2 = dir.join("expand-sess.jsonl");
        let mut body2 = String::with_capacity(4 * 1024 * 1024);
        body2.push_str(&format!(
            "{}\n",
            json!({"type":"assistant","message":{"content":[{"type":"tool_use","name":"Skill","input":{"skill":"away"}}]}})
        ));
        for _ in 0..650 {
            body2.push_str(&format!("{}\n", json!({"type":"user","message":{"content": pad}})));
        }
        body2.push_str(&format!("{}\n", json!({"type":"system","subtype":"compact_boundary"})));
        fs::write(&tr2, &body2).unwrap();
        let (used2, _) = scan_claude_transcript(&dir, &settings, tr2.to_str().unwrap(), MAX_SCAN_BYTES);
        assert_eq!(used2, vec!["away".to_string()]);
        let _ = fs::remove_dir_all(&dir);
    }

    // danger: stuck: expanding progressive read_tail windows re-read the same trailing bytes (1+4+5 MiB) and evict TailCache.
    #[cfg(target_os = "linux")]
    #[test]
    fn scan_claude_transcript_streams_without_rereading_or_evicting_tail_cache() {
        let dir = scratch("claude-stream-no-reread");
        seed_hub(&dir, &["away", "build"]);
        let tr = dir.join("one-boundary.jsonl");
        let pad = "x".repeat(4000);
        let mut body = String::with_capacity(5 * 1024 * 1024);
        let user_line = format!("{}\n", json!({"type": "user", "message": {"content": pad}}));
        for _ in 0..500 {
            body.push_str(&user_line);
        }
        body.push_str(&format!(
            "{}\n",
            json!({"type":"assistant","message":{"content":[{"type":"tool_use","name":"Skill","input":{"skill":"away"}}]}})
        ));
        for _ in 0..750 {
            body.push_str(&user_line);
        }
        body.push_str(&format!("{}\n", json!({"type":"system","subtype":"compact_boundary"})));
        body.push_str(&format!(
            "{}\n",
            json!({"type":"attachment","attachment":{"type":"invoked_skills","skills":[{"name":"build"}]}})
        ));
        fs::write(&tr, &body).unwrap();
        let file_len = fs::metadata(&tr).unwrap().len();
        assert!(file_len > 4_500_000, "fixture must exceed 4 MiB, got {file_len}");

        let mut settings = BTreeMap::new();
        settings.insert("punt.tail_hold_bytes".into(), json!(4 * 1024 * 1024));
        let b = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let (used, restored) = scan_claude_transcript(&dir, &settings, tr.to_str().unwrap(), MAX_SCAN_BYTES);
        let d = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(b);
        assert_eq!(used, vec!["away".to_string()]);
        assert!(restored.contains("build"));
        assert!(
            d <= file_len + 256 * 1024,
            "single-boundary scan must not re-read overlapping windows (file {file_len} B, read {d} B)"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// danger: stuck: compaction-block re-reads up to 16 MiB in skills::scan_claude_transcript and scan_agy_transcript
    /// on repeated or append-only compactions of the same growing transcript (156 MiB / 10 calls on live hub).
    #[cfg(target_os = "linux")]
    #[test]
    fn scan_skills_incremental_cache_reuses_unchanged_and_reads_only_appended_delta() {
        let dir = scratch("skills-incremental");
        seed_hub(&dir, &["away", "build", "fix", "fold", "rust"]);
        let tr = dir.join("growing-claude.jsonl");
        let pad = "x".repeat(4000);
        let user_line = format!("{}\n", json!({"type": "user", "message": {"content": pad}}));
        let mut body = String::with_capacity(5 * 1024 * 1024);
        body.push_str(&format!(
            "{}\n",
            json!({"type":"assistant","message":{"content":[{"type":"tool_use","name":"Skill","input":{"skill":"away"}}]}})
        ));
        for _ in 0..1250 {
            body.push_str(&user_line);
        }
        body.push_str(&format!("{}\n", json!({"type":"system","subtype":"compact_boundary"})));
        fs::write(&tr, &body).unwrap();
        let settings = BTreeMap::new();

        // 1. Cold scan warms the incremental cache.
        let (u1, r1) = scan_claude_transcript(&dir, &settings, tr.to_str().unwrap(), MAX_SCAN_BYTES);
        assert_eq!(u1, vec!["away".to_string()]);
        assert!(r1.is_empty());

        // 2. Unchanged repeat must verify probe only (< 64 KiB, not ~5 MiB).
        let b2 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let (u2, r2) = scan_claude_transcript(&dir, &settings, tr.to_str().unwrap(), MAX_SCAN_BYTES);
        let d2 = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(b2);
        assert_eq!((u2, r2), (u1, r1));
        assert!(d2 < 64 * 1024, "unchanged Claude skill scan must not re-read transcript (got {d2} B)");

        // 3. Append a new skill + compact_boundary + restored skill -> must read only appended delta (< 128 KiB).
        use std::io::Write as _;
        let mut f = OpenOptions::new().append(true).open(&tr).unwrap();
        let append_claude = [
            json!({"type":"assistant","message":{"content":[{"type":"tool_use","name":"Skill","input":{"skill":"build"}}]}}),
            json!({"type":"system","subtype":"compact_boundary"}),
            json!({"type":"attachment","attachment":{"type":"invoked_skills","skills":[{"name":"fix"}]}}),
        ];
        for row in &append_claude {
            writeln!(f, "{row}").unwrap();
        }
        drop(f);

        let b3 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let (u3, r3) = scan_claude_transcript(&dir, &settings, tr.to_str().unwrap(), MAX_SCAN_BYTES);
        let d3 = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(b3);
        assert_eq!(u3, vec!["build".to_string()]);
        assert!(r3.contains("fix"));
        assert!(d3 < 128 * 1024, "append-only Claude skill scan must read only delta (got {d3} B)");

        // 4. Same-inode rewrite must invalidate probe and return the rewritten skill.
        let rewritten = format!(
            "{}\n{}\n",
            json!({"type":"assistant","message":{"content":[{"type":"tool_use","name":"Skill","input":{"skill":"rust"}}]}}),
            json!({"type":"system","subtype":"compact_boundary"})
        );
        fs::write(&tr, &rewritten).unwrap();
        let (u4, _) = scan_claude_transcript(&dir, &settings, tr.to_str().unwrap(), MAX_SCAN_BYTES);
        assert_eq!(u4, vec!["rust".to_string()]);

        // 5. AGY transcript append-only growth must also read only delta (< 128 KiB).
        let agy = dir.join("growing-agy.jsonl");
        let mut abody = String::with_capacity(5 * 1024 * 1024);
        abody.push_str(&format!(
            "{}\n",
            json!({"type":"PLANNER_RESPONSE","step_index":1,"tool_calls":[{"name":"read_file","args":{"Path": format!("{}/fold/SKILL.md", dir.join("skills-hub").display())}}]})
        ));
        let agy_pad = format!("{}\n", json!({"type":"GENERIC","step_index":2,"content": pad}));
        for _ in 0..1250 {
            abody.push_str(&agy_pad);
        }
        abody.push_str(&format!("{}\n", json!({"type":"CHECKPOINT","step_index":10,"content":"cp1"})));
        fs::write(&agy, &abody).unwrap();
        assert_eq!(scan_agy_transcript(&settings, agy.to_str().unwrap(), 10, MAX_SCAN_BYTES), vec!["fold".to_string()]);

        let mut af = OpenOptions::new().append(true).open(&agy).unwrap();
        writeln!(af, "{}", json!({"type":"PLANNER_RESPONSE","step_index":11,"tool_calls":[{"name":"read_file","args":{"Path": format!("{}/rust/SKILL.md", dir.join("skills-hub").display())}}]})).unwrap();
        writeln!(af, "{}", json!({"type":"CHECKPOINT","step_index":12,"content":"cp2"})).unwrap();
        drop(af);

        let ba = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let ua = scan_agy_transcript(&settings, agy.to_str().unwrap(), 12, MAX_SCAN_BYTES);
        let da = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(ba);
        assert_eq!(ua, vec!["rust".to_string()]);
        assert!(da < 128 * 1024, "append-only AGY skill scan must read only delta (got {da} B)");
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    // danger: stuck: compaction-block scans the same 16 MiB transcript twice (skills::scan_claude_transcript then condense::active_withdrawals, 33.45 MB/call live) and PreCompact sync_transcript_withdrawals fails to seed SKILL_SCAN_CACHE.
    #[test]
    fn compaction_block_fuses_skills_and_withdrawals_transcript_scans() {
        use std::io::Write as _;
        let dir = std::env::temp_dir().join(format!(
            "fleet-pc-fused-skills-withdrawals-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let pad = "p".repeat(4000);
        let pad_line = format!("{}\n", json!({"type":"user","message":{"role":"user","content":pad}}));
        let settings = BTreeMap::new();
        let write_tr = |name: &str, skill: &str, wid: &str, with_boundary: bool| {
            let p = dir.join(name);
            let mut body = String::with_capacity(5 * 1024 * 1024);
            body.push_str(&format!(
                "{}\n{}\n",
                json!({"type":"assistant","message":{"content":[{"type":"tool_use","name":"Skill","input":{"skill":skill}}]}}),
                json!({"type":"withdrawal","act":"withdraw","id":wid,"because":"retracted"})
            ));
            for _ in 0..1250 {
                body.push_str(&pad_line);
            }
            if with_boundary {
                body.push_str(&format!("{}\n", json!({"type":"system","subtype":"compact_boundary"})));
            }
            fs::write(&p, &body).unwrap();
            p
        };

        // A: Cold SessionStart(compact): skills scan seeds withdrawal cache so active_withdrawals reads < 64 KiB.
        let tr_a = write_tr("cold-sessionstart.jsonl", "away", "w-a", true);
        let tr_a_s = tr_a.to_str().unwrap();

        let scan_a = scan_claude_for_carry(&dir, &settings, tr_a_s, &[]);
        assert_eq!(scan_a.used_before, vec!["away".to_string()]);
        let ba = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let wd_a = crate::powercompact::condense::active_withdrawals(&dir, &settings, "sess-a", Some(tr_a_s));
        let da = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(ba);
        assert!(wd_a.contains_key("w-a"), "withdrawal w-a must be found");
        assert!(da < 64 * 1024, "active_withdrawals after cold skills scan must reuse cached scan (< 64 KiB), read {da} B");

        // B: PreCompact sync_transcript_withdrawals seeds skills cache so SessionStart(compact) reads only delta.
        let tr_b = write_tr("precompact-then-start.jsonl", "build", "w-b", false);
        let tr_b_s = tr_b.to_str().unwrap();

        crate::powercompact::condense::sync_transcript_withdrawals(&dir, &settings, "sess-b", tr_b_s);
        let mut f = OpenOptions::new().append(true).open(&tr_b).unwrap();
        writeln!(f, "{}", json!({"type":"system","subtype":"compact_boundary"})).unwrap();
        writeln!(f, "{}", json!({"type":"attachment","attachment":{"type":"invoked_skills","skills":[{"name":"fix"}]}})).unwrap();
        drop(f);

        let bb = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let scan_b = scan_claude_for_carry(&dir, &settings, tr_b_s, &[]);
        let wd_b = crate::powercompact::condense::active_withdrawals(&dir, &settings, "sess-b", Some(tr_b_s));
        let db = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(bb);
        assert_eq!(scan_b.used_before, vec!["build".to_string()]);
        assert!(scan_b.restored_after.contains("fix"));
        assert!(wd_b.contains_key("w-b"), "withdrawal w-b must be found");
        assert!(db < 128 * 1024, "SessionStart(compact) after PreCompact sync must read only delta (< 128 KiB), read {db} B");
        let _ = fs::remove_dir_all(&dir);
    }
}
