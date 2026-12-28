//! - `<state root>/hook-carry/<session>.txt`: the recovery pointer (SessionStart compact and resume print it);
//! - `<state root>/hook-carry/<session>.owner.txt`: for a power-compact session, the owner-words carry, the block a fold
//!   would deliver from the session's whole transcript (the owner's words newest first, any that fit no answer kept
//!   verbatim in the overflow file it names), with no working tail; blank when the words are OWED (not yet read).

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, SystemTime};

use serde_json::{json, Map, Value};

use super::owners::{self, OwnerReader};
use super::{recovery_line, render_manifest, store_dir, Knobs};

/// compaction.py FALLBACK_DIR, OWNER_SUFFIX and MARK_SUFFIX (the client's carryDir and carryOwnerSuffix).
pub const DIR: &str = "hook-carry";
pub const OWNER_SUFFIX: &str = ".owner.txt";
pub const MARK_SUFFIX: &str = ".mark.txt";
/// The fallback's generation in its WITNESS line: it is published ahead of any fold, so it names none.
pub const EPOCH: &str = "fallback";
/// Default transcript bytes one sweep (or one prompt's refresh) may read for owner words.
const SCAN_DEFAULT: u64 = 32 * 1024 * 1024;
/// `_FALLBACK_KEEP_S`: a published file of another session older than this is removed when a publish writes.
const KEEP: Duration = Duration::from_secs(7 * 86_400);
/// `_FALLBACK_FRAME_BYTES`: room the client's own frame line takes beside the pair it prints.
const FRAME_BYTES: usize = 512;
/// Compact condensed working tail budget carried inside `<session>.fallback.carry.full.txt` for `plugins/fleet-carry`.
const DEFAULT_FALLBACK_TAIL_BYTES: usize = 8192;
/// Trailing transcript bytes scanned during `fallback::publish` for condensed commands + transcript withdrawals.
const FALLBACK_TAIL_SCAN_BYTES: u64 = 1024 * 1024;

/// `_FALLBACK_SID`: a session id that is one plain file name.
pub fn valid_session(session: &str) -> bool {
    (1..=128).contains(&session.len())
        && session != "."
        && session != ".."
        && session.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// The folder the fallback files live in under a bound state root.
pub fn folder(state_root: &Path) -> PathBuf {
    state_root.join(DIR)
}

static RULES_GEN: AtomicU64 = AtomicU64::new(1);
/// Cap on per-path generation entries kept in `RULES_WRITTEN`.
const RULES_WRITTEN_MAX: usize = 4096;
/// Cap on per-session transcript marks kept in `SEEN`.
const SEEN_MAX: usize = 4096;

static RULES_WRITTEN: Mutex<Option<HashMap<PathBuf, u64>>> = Mutex::new(None);

/// First-turn staging and its compare-and-remove share the rules writer's lock. Track the
/// message by its own path: a pointer-only publish is not a newer SessionStart message.
pub(super) fn with_first_turn_lock(path: &Path, generation: Option<u64>, update: impl FnOnce() -> std::io::Result<()>) {
    let mut written = RULES_WRITTEN.lock().unwrap_or_else(|e| e.into_inner());
    let book = written.get_or_insert_with(Default::default);
    if generation.zip(book.get(path)).is_some_and(|(incoming, &newest)| incoming <= newest) {
        return;
    }
    // A successful clear also counts: an old settle cannot resurrect it. Failed writes may retry.
    if let (Ok(()), Some(generation)) = (update(), generation) {
        remember_generation(book, path.to_owned(), generation);
    }
}

fn remember_generation(book: &mut HashMap<PathBuf, u64>, path: PathBuf, generation: u64) {
    if book.len() >= RULES_WRITTEN_MAX && !book.contains_key(&path) {
        book.clear();
    }
    book.insert(path, generation);
}

/// A fresh generation for a rules restore read now.
pub fn rules_generation() -> u64 {
    RULES_GEN.fetch_add(1, Ordering::SeqCst)
}

pub fn try_publish_pointer(dir: &Path, session: &str, rules: &str, generation: u64) -> std::io::Result<bool> {
    if !valid_session(session) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "invalid rules session",
        ));
    }
    fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    let path = dir.join(format!("{session}.txt"));
    let mut written = RULES_WRITTEN.lock().unwrap_or_else(|e| e.into_inner());
    let book = written.get_or_insert_with(Default::default);
    if book.get(&path).is_some_and(|&newest| newest > generation) {
        if path.is_file() {
            if !super::is_cached_regular(&path) {
                let _ = fleetd_infra::fs::read_regular(&path)?;
            }
            return Ok(false);
        }
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "newer rules restore is unavailable",
        ));
    }
    let plain = [rules, recovery_line(session).as_str()]
        .into_iter()
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    let wrote = super::write_text_checked(&path, &format!("{plain}\n"))?;
    remember_generation(book, path, generation);
    Ok(wrote)
}

pub fn publish_pointer(dir: &Path, session: &str, rules: &str, generation: u64) -> bool {
    try_publish_pointer(dir, session, rules, generation).unwrap_or(false)
}

/// `fallback_overflow_path`: the session's whole carry, every owner word of the fallback in full.
pub fn carry_path(global_dir: &Path, session: &str) -> PathBuf {
    store_dir(global_dir).join(format!("{}.fallback.carry.full.txt", super::safe_name(session)))
}

/// What one publish did: whether it wrote, whether the owner words were read to the transcript's end (false: OWED), and
/// the transcript bytes it read.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Published {
    pub wrote: bool,
    pub whole: bool,
    pub read: u64,
}

/// One session's fold fallback (`_publish` + `publish_fallback`): the recovery pointer for every session, and for a `power` session the owner-words carry over its whole transcript.
#[allow(clippy::too_many_arguments)]
// writes: fleet's own
pub fn publish(
    state_root: &Path,
    global_dir: &Path,
    settings: &BTreeMap<String, Value>,
    session: &str,
    transcript: &str,
    seat: Option<&str>,
    power: bool,
    scan: Option<u64>,
    rules: Option<(&str, u64)>,
) -> Published {
    let mut out = Published { whole: true, ..Published::default() };
    if !valid_session(session) {
        return out;
    }
    let dir = folder(state_root);
    if fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir).is_err() {
        return out;
    }
    let pointer = dir.join(format!("{session}.txt"));
    out.wrote = match rules {
        Some((rules, generation)) => publish_pointer(&dir, session, rules, generation),
        None if rules_off(settings) || !pointer.exists() => publish_pointer(&dir, session, "", rules_generation()),
        None => false,
    };
    let owner_path = dir.join(format!("{session}{OWNER_SUFFIX}"));
    let meta = fs::metadata(transcript).ok().filter(|m| m.is_file());
    if let (true, Some(meta)) = (power && transcript.ends_with(".jsonl"), meta) {
        let unread = owners::unread(global_dir, session, transcript, &meta);
        let snap = (scan.is_none_or(|left| unread <= left))
            .then(|| owners::capture(global_dir, transcript, Some((meta.len(), meta.ino(), meta.dev())), session, &OwnerReader::new(global_dir)))
            .filter(|snap| snap.cursor.is_some());
        match snap {
            Some(snap) => {
                let knobs = Knobs::new(global_dir, settings).with_state_root(state_root);
                let room = owner_room(global_dir, settings, Some(state_root), session, seat);
                let manifest = json!({"session_id": session, "seat": seat.unwrap_or(""), "compact_epoch": EPOCH,
                                      "carry_attempt": "", "witness_sha": ""});
                let manifest = manifest.as_object().cloned().unwrap_or_default();
                let frame = knobs.selfcheck_frame_text();
                let budgets = (knobs.carry_max_bytes(seat), Some(0), Some(room));
                let window = knobs.tail_window_s(seat);
                let raw_tail = super::attach::fallback_recent_tail(
                    transcript,
                    window,
                    snap.cut,
                    Some((meta.dev(), meta.ino())),
                    FALLBACK_TAIL_SCAN_BYTES,
                    settings,
                );
                super::condense::sync_transcript_withdrawals_bounded(
                    global_dir,
                    Some(settings),
                    session,
                    transcript,
                    FALLBACK_TAIL_SCAN_BYTES,
                );
                let withdrawn = super::condense::active_withdrawals_bounded(
                    global_dir,
                    settings,
                    session,
                    Some(transcript),
                    FALLBACK_TAIL_SCAN_BYTES,
                );
                let now = fleetd_infra::time::unix_now_ns().map_or(0.0, |ns| ns as f64 / 1e9);
                let heard = super::lineage::across_sessions(global_dir, settings, seat, session, snap.words, now);
                let mut words = super::condense::substitute_withdrawn_owner_words(&heard.words, &withdrawn);
                super::replies::newest_only(&mut words, knobs.reply_marks());
                let mut tail = super::condense::substitute_withdrawn_tail(&raw_tail, &withdrawn);
                if knobs.tail_profile(seat).is_some() {
                    super::render::mark_tail(&mut tail);
                }
                let mut whole_manifest = manifest.clone();
                if !tail.is_empty() {
                    whole_manifest.insert("tail_window_s".into(), json!(window));
                    whole_manifest.insert("transcript_path".into(), json!(transcript));
                    whole_manifest.insert("recent_tail".into(), Value::Array(tail));
                }
                let whole = carry_path(global_dir, session);
                let tail_budget = DEFAULT_FALLBACK_TAIL_BYTES.min(knobs.tail_max_bytes(seat));
                let whole_carry_budget = budgets.0.max(tail_budget.saturating_add(512));
                let (all, _) = render_manifest(
                    &whole_manifest,
                    &words,
                    (whole_carry_budget, Some(tail_budget), Some(0)),
                    None,
                    frame.as_deref(),
                    None,
                );
                let all = match &heard.short {
                    Some(why) => format!("{} the owner's words below are this session's alone; what they said to this seat before it is missing here: {why}.\n{all}", super::lineage::SHORT_MARK),
                    None if heard.older.is_empty() => all,
                    None => format!("{}\n{all}", heard.older),
                };
                // The plugin shortens the long pastes of his older words (register.ts shortOldPastes), never of one still open.
                let open: Vec<String> = crate::facts::ownerwords::shown_directives(global_dir, settings, now, seat, session);
                let open: Vec<&str> = open.iter().map(|id| super::render::short_id(id)).collect();
                let all = match (open.is_empty(), all.split_once(super::render::OWNER_HEAD)) {
                    (false, Some((before, words))) => format!("{before}HIS OPEN DIRECTIVES among these words, by id: {}\n{}{words}", open.join(", "), super::render::OWNER_HEAD),
                    _ => all,
                };
                let turn = HeadTurn::take();
                let head = turn.head(global_dir, Some(state_root), settings, seat);
                let all = headed(&head, &all);
                match write_whole(&whole, &all) {
                    Ok(Some(wrote)) => {
                        out.wrote |= wrote;
                        super::lineage::note_heard(global_dir, session, seat, &heard);
                    }
                    // A staler cut than the one on disk, or one short of what it holds: nothing of it is written. A short
                    // cut that heard something newer leaves the file without it, so the shortage is noted.
                    // The head is not the cut's: what he granted or took back since is written all the same.
                    Ok(None) => {
                        turn.refresh(Some(state_root), global_dir, settings, session, seat, &head);
                        if heard.short.is_some() && super::held_of(all.as_bytes()).newest > super::cached_held(&whole).newest {
                            super::lineage::note_heard(global_dir, session, seat, &heard);
                        }
                        return out;
                    }
                    // Not on disk: the publish is not whole, so a sweep marks nothing and the next one writes it again.
                    Err(_) => out.whole = false,
                }
                let (grants_head, rules_head, settled_head) = super::attach::split_head_with_settled(&head);
                let owner_text = if rules_head.is_empty() {
                    let budgets = (budgets.0, budgets.1, Some(room.saturating_sub(head.len() + 2).max(1024)));
                    let (block, _) = super::attach::render_manifest_ref(&manifest, &words, budgets, Some(&whole), frame.as_deref(), None);
                    headed(&head, &block)
                } else {
                    let part = |s: &str| if s.is_empty() { 0 } else { s.len() + 2 };
                    let avail = if part(grants_head) < room { room - part(grants_head) } else { room };
                    let rules_need = part(rules_head) + part(settled_head);
                    let rules_reserve = rules_need.min(avail / 2);
                    let owner_cap = avail.saturating_sub(rules_reserve).max(1);
                    let (mut block, missing) = super::attach::render_manifest_ref(
                        &manifest,
                        &words,
                        (budgets.0, budgets.1, Some(owner_cap)),
                        Some(&whole),
                        frame.as_deref(),
                        None,
                    );
                    if missing == words.len() && !words.is_empty() && avail > owner_cap {
                        (block, _) = super::attach::render_manifest_ref(
                            &manifest,
                            &words,
                            (budgets.0, budgets.1, Some(avail)),
                            Some(&whole),
                            frame.as_deref(),
                            None,
                        );
                    }
                    format_owner_carry(&head, &block, room, &whole)
                };
                match super::write_text_checked(&owner_path, &format!("{owner_text}\n")) {
                    Ok(w) => out.wrote |= w,
                    Err(_) => out.whole = false,
                }
                out.read = unread;
            }
            None => {
                out.whole = false;
                // OWED: a blank owner file, never over one already published.
                // fail-open-allow: the mark is created only where no owner file is; a failed create leaves the last publish
                out.wrote |= fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&owner_path).is_ok();
            }
        }
    }
    if out.wrote {
        prune(&dir, session);
    }
    out
}

static WHOLE_WRITE: Mutex<()> = Mutex::new(());

/// Write `text` as the whole carry at `path` unless the file holds a newer owner word (this cut is staler, as a sweep
/// racing a prompt's publish), or `text` lacks the seat's earlier sessions ([`super::lineage::SHORT_MARK`]) and the file
/// does not: Ok(None) then, and nothing written. Ok(Some(wrote)) otherwise. A count of words decides nothing: words leave
/// a whole carry as they pass `compaction.carry_days`.
pub fn write_whole(path: &Path, text: &str) -> std::io::Result<Option<bool>> {
    let _one = WHOLE_WRITE.lock().unwrap_or_else(|e| e.into_inner());
    let (on_disk, new) = (super::cached_held(path), super::held_of(text.as_bytes()));
    if on_disk.newest > new.newest || (new.short && !on_disk.short && on_disk.newest > 0.0) {
        return Ok(None);
    }
    super::write_text_checked(path, text).map(Some)
}

fn owner_room(global_dir: &Path, settings: &BTreeMap<String, Value>, state_root: Option<&Path>, session: &str, seat: Option<&str>) -> usize {
    let mut knobs = Knobs::new(global_dir, settings);
    if let Some(root) = state_root {
        knobs = knobs.with_state_root(root);
    }
    let kept = crate::answer_limit::limit(settings, crate::answer_limit::CLAUDE).unwrap_or(usize::MAX);
    let cap = match knobs.inline_max_bytes(seat) {
        0 => kept,
        n => n.min(kept),
    };
    cap.saturating_sub(recovery_line(session).len() + 1 + FRAME_BYTES).max(1024)
}

fn format_owner_carry(head: &str, block: &str, room: usize, whole: &Path) -> String {
    let (grants_head, rules_head, settled_head) = super::attach::split_head_with_settled(head);
    if rules_head.is_empty() {
        return headed(head, block);
    }
    let part = |s: &str| if s.is_empty() { 0 } else { s.len() + 2 };
    let avail = if part(grants_head) < room { room - part(grants_head) } else { room };
    let rules_need = part(rules_head) + part(settled_head);
    if rules_need + block.len() <= avail {
        return headed(head, block);
    }
    let rules_avail = avail.saturating_sub(block.len() + 2);
    let fitted_rules = super::attach::fit_standing_rules(rules_head, rules_avail, whole);
    let settled_avail = rules_avail.saturating_sub(part(&fitted_rules));
    let fitted_settled = if settled_head.is_empty() {
        String::new()
    } else if settled_head.len() <= settled_avail {
        settled_head.to_string()
    } else {
        let ptr = fleetd_seats::settled::pointer(settled_head);
        if ptr.len() <= settled_avail { ptr.to_string() } else { String::new() }
    };
    [grants_head, block, fitted_rules.as_str(), fitted_settled.as_str()]
        .into_iter()
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// `carry` under `head` (super::attach::standing_head + seat's SETTLED list) in place of the head it opens with, if any.
/// The short mark stays first (super::held_of).
fn headed(head: &str, carry: &str) -> String {
    let (mark, body) = split_carry_body(carry);
    if head.is_empty() { format!("{mark}{body}") } else { format!("{mark}{head}\n\n{body}") }
}

fn split_carry_body(carry: &str) -> (String, &str) {
    let (mark, body) = match carry.split_once('\n') {
        Some((mark, body)) if mark.starts_with(super::lineage::SHORT_MARK) => (format!("{mark}\n"), body),
        _ => (String::new(), carry),
    };
    let body = fleetd_store::grants::without_head(body);
    let body = fleetd_seats::settled::without_block(body);
    (mark, without_trailing_rules(body))
}

/// Strips any tight-room trailing `HIS STANDING RULES` block placed after `WITNESS:` so a head refresh never leaves
/// withdrawn rules at the bottom of `.owner.txt`.
fn without_trailing_rules(body: &str) -> &str {
    let Some(w) = body.rfind("\nWITNESS:") else { return body };
    let Some(after) = body[w + 1..].find('\n').map(|n| w + 1 + n) else { return body };
    let tail = &body[after..];
    for marker in [fleetd_store::grants::RULES_TITLE, "HIS STANDING RULES:"] {
        if let Some(at) = tail.find(&format!("\n\n{marker}")) {
            return &body[..after + at];
        }
    }
    body
}

/// One publish at a time, from the read of his grants and rules to the last file they are written to: the start sweep and a
/// prompt publish one session on two threads, and the one that read a grant before he took it back must not write after the
/// one that knew. The head is read through this alone.
struct HeadTurn(#[allow(dead_code)] MutexGuard<'static, ()>);

impl HeadTurn {
    fn take() -> Self {
        static TURN: Mutex<()> = Mutex::new(());
        Self(TURN.lock().unwrap_or_else(|e| e.into_inner()))
    }

    fn head(&self, global_dir: &Path, state_root: Option<&Path>, settings: &BTreeMap<String, Value>, seat: Option<&str>) -> String {
        let standing = super::attach::standing_head(global_dir, state_root, settings, seat);
        let settled = seat.map_or_else(String::new, |s| super::attach::settled(global_dir, state_root, settings, s));
        [standing, settled].into_iter().filter(|p| !p.is_empty()).collect::<Vec<_>>().join("\n\n")
    }

    /// Both files on disk under `head`, their words untouched. An absent or blank (OWED) file stays as it is.
    fn refresh(&self, state_root: Option<&Path>, global_dir: &Path, settings: &BTreeMap<String, Value>, session: &str, seat: Option<&str>, head: &str) {
        if !valid_session(session) {
            return;
        }
        let whole = carry_path(global_dir, session);
        let owner = state_root.map(|root| folder(root).join(format!("{session}{OWNER_SUFFIX}")));
        let room = owner_room(global_dir, settings, state_root, session, seat);
        let _one = WHOLE_WRITE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(path) = owner {
            if let Ok(carry) = fleetd_infra::fs::read_regular(&path).map(|b| String::from_utf8_lossy(&b).into_owned()) {
                if !carry.trim().is_empty() {
                    let (mark, body) = split_carry_body(carry.trim_end_matches('\n'));
                    let now = format!("{mark}{}\n", format_owner_carry(head, body, room, &whole));
                    if now != carry {
                        let _ = super::write_text_checked(&path, &now);
                    }
                }
            }
        }
        if let Ok(carry) = fleetd_infra::fs::read_regular(&whole).map(|b| String::from_utf8_lossy(&b).into_owned()) {
            let now = headed(head, &carry);
            if !carry.trim().is_empty() && now != carry {
                let _ = super::write_text_checked(&whole, &now);
            }
        }
    }
}

/// Both published files under his grants and rules as they stand now.
pub(super) fn refresh_head(state_root: Option<&Path>, global_dir: &Path, settings: &BTreeMap<String, Value>, session: &str, seat: Option<&str>) {
    let turn = HeadTurn::take();
    turn.refresh(state_root, global_dir, settings, session, seat, &turn.head(global_dir, state_root, settings, seat));
}

/// Refresh every published carry file of `seat`'s active session(s) in place after a `fleet seat settled` write, so
/// even a precomputed compaction that skips `PreCompact` reads the updated list on disk.
pub fn refresh_head_for_seat(
    state_root: Option<&Path>,
    global_dir: &Path,
    settings: &BTreeMap<String, Value>,
    seat: &str,
    session_hint: Option<&str>,
) {
    let seat = seat.trim();
    if seat.is_empty() {
        return;
    }
    let mut sessions: Vec<String> = Vec::new();
    let mut push = |s: &str| {
        if valid_session(s) && !sessions.iter().any(|x| x == s) {
            sessions.push(s.to_owned());
        }
    };
    if let Some(s) = session_hint {
        push(s);
    }
    if let Ok(Some(rec)) = fleetd_seats::best::record(global_dir, state_root.unwrap_or(global_dir), seat) {
        if let Some(s) = rec.get("session").and_then(Value::as_str) {
            push(s);
        }
    }
    if let Some(doc) = super::attach::cached_resumeturn(global_dir) {
        if let Some(s) = doc.get(seat).and_then(|v| v.get("precompact")).and_then(|v| v.get("session")).and_then(Value::as_str) {
            push(s);
        }
    }
    if sessions.is_empty() {
        return;
    }
    let turn = HeadTurn::take();
    let head = turn.head(global_dir, state_root, settings, Some(seat));
    for sid in &sessions {
        turn.refresh(state_root, global_dir, settings, sid, Some(seat), &head);
    }
}

/// Another session's published file older than [`KEEP`] goes when a publish writes.
// writes: fleet's own
fn prune(dir: &Path, session: &str) {
    let keep = [
        format!("{session}.txt"),
        format!("{session}{OWNER_SUFFIX}"),
        format!("{session}{MARK_SUFFIX}"),
    ];
    let Some(cutoff) = SystemTime::now().checked_sub(KEEP) else { return };
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if keep.contains(&name) || !name.ends_with(".txt") {
            continue;
        }
        if entry.metadata().and_then(|m| m.modified()).is_ok_and(|t| t < cutoff) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// The scan bound from `carry.seed_scan_bytes` (a positive int), else its named default.
pub fn scan_bytes(_settings: &BTreeMap<String, Value>) -> u64 {
    SCAN_DEFAULT
}

fn inject_enabled(settings: &BTreeMap<String, Value>) -> bool {
    settings.get("inject.enabled").and_then(Value::as_bool).unwrap_or(false)
}

fn rules_off(settings: &BTreeMap<String, Value>) -> bool {
    settings
        .get("compaction.rules_chars")
        .or_else(|| crate::facts::catalog_default("compaction.rules_chars"))
        .and_then(Value::as_i64)
        .is_some_and(|n| n <= 0)
}

pub fn after_precompact(state_root: &Path, global_dir: &Path, settings: &BTreeMap<String, Value>, effect: &crate::effects::ValidatedEffect) -> Published {
    let Some(cap) = effect.args.get("capture").and_then(Value::as_object) else { return Published::default() };
    let text = |k: &str| cap.get(k).and_then(Value::as_str).unwrap_or("");
    if cap.get("power") != Some(&Value::Bool(true)) {
        return Published::default();
    }
    let rules = cap.get("rules").and_then(Value::as_str).map(|rules| {
        (rules, cap.get("rules_gen").and_then(Value::as_u64).unwrap_or_else(rules_generation))
    });
    publish(state_root, global_dir, settings, text("session"), text("transcript"), cap.get("seat").and_then(Value::as_str), true, None, rules)
}

/// `publish_carry` after an answered prompt that went on to the seat: an opted-in seat's session, under the scan bound
/// (its words are read incrementally, so a prompt pays for the bytes appended since the last read).
pub fn after_prompt(state_root: &Path, global_dir: &Path, settings: &BTreeMap<String, Value>, payload: &Map<String, Value>, seat: Option<&str>) -> Published {
    let text = |k: &str| payload.get(k).and_then(Value::as_str).unwrap_or("");
    if !inject_enabled(settings) || !text("transcript_path").ends_with(".jsonl") || payload.get("agent_id").and_then(Value::as_str).is_some_and(|a| !a.is_empty()) {
        return Published::default();
    }
    let power = Knobs::new(global_dir, settings).with_state_root(state_root).enabled(&BTreeMap::new(), seat);
    publish(state_root, global_dir, settings, text("session_id"), text("transcript_path"), seat, power, Some(scan_bytes(settings)), None)
}

pub fn after_stop(state_root: &Path, global_dir: &Path, settings: &BTreeMap<String, Value>, payload: &Map<String, Value>, seat: Option<&str>) -> Published {
    let text = |k: &str| payload.get(k).and_then(Value::as_str).unwrap_or("");
    let session = text("session_id");
    if !inject_enabled(settings) || !text("transcript_path").ends_with(".jsonl") || payload.get("agent_id").and_then(Value::as_str).is_some_and(|a| !a.is_empty()) {
        return Published::default();
    }
    let marks = Knobs::new(global_dir, settings).with_state_root(state_root).reply_marks();
    let has_open = marks > 0
        && owners::cached_opt(global_dir, session).is_some_and(|rows| {
            rows.iter()
                .take(marks)
                .any(|w| matches!(w.reply, super::replies::Reply::Awaiting { .. } | super::replies::Reply::Short { open: true, .. }))
        });
    if !has_open {
        return Published::default();
    }
    after_prompt(state_root, global_dir, settings, payload, seat)
}

/// The person's own words for a compaction whose answer injects nothing else (`inject.enabled` off, the public
/// default): newest first inside `cap` bytes, with the file that holds all of them named for the rest. The carry
/// plugin cannot be counted on to say them: it needs a Claude Code that loads it and a copy that passes its check,
/// and a public install had neither message nor file name when it did not run. "" for a seat that carries nothing.
#[allow(clippy::too_many_arguments)]
pub(crate) fn words_alone(state_root: &Path, global_dir: &Path, settings: &BTreeMap<String, Value>, environ: &BTreeMap<String, String>, session: &str, transcript: &str, seat: Option<&str>, cap: usize) -> String {
    if !Knobs::new(global_dir, settings).with_state_root(state_root).enabled(environ, seat) {
        return String::new();
    }
    let published = publish(state_root, global_dir, settings, session, transcript, seat, true, Some(scan_bytes(settings)), None);
    let read = published.whole.then(|| fs::metadata(transcript).ok()).flatten().map(|meta| {
        owners::capture(global_dir, transcript, Some((meta.len(), meta.ino(), meta.dev())), session, &OwnerReader::new(global_dir)).words
    });
    let words = read.unwrap_or_else(|| owners::cached(global_dir, session));
    let withdrawn = super::condense::active_withdrawals_bounded(global_dir, settings, session, Some(transcript), FALLBACK_TAIL_SCAN_BYTES);
    let words = super::condense::substitute_withdrawn_owner_words(&words, &withdrawn);
    // A transcript too long to read here leaves the file behind it: the transcript itself still has every word.
    let whole = carry_path(global_dir, session);
    let file = if published.whole && whole.is_file() { whole } else { PathBuf::from(transcript) };
    let now = fleetd_infra::time::unix_now_ns().map_or(0.0, |ns| ns as f64 / 1e9);
    super::render::words_alone(&words, cap, &file, super::attach::inline_carry(global_dir, session, now).as_ref())
}

/// One file's identity and size (`dev, ino, len, mtime_ns`).
type FileMark = (u64, u64, u64, i64);

/// A transcript's identity and size plus its withdrawal sidecars, as the last whole publish saw them (`_transcript_mark`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Mark {
    transcript: FileMark,
    global_withdrawn: Option<FileMark>,
    session_withdrawn: Option<FileMark>,
}

impl fleetd_infra::heap::HeapSize for Mark {
    fn heap_bytes(&self) -> usize {
        0
    }
}

fn mark(transcript: &Path) -> Option<FileMark> {
    let m = fs::metadata(transcript).ok()?;
    let mtime_ns = m.mtime().saturating_mul(1_000_000_000_i64).saturating_add(m.mtime_nsec());
    Some((m.dev(), m.ino(), m.len(), mtime_ns))
}

fn seed_mark(transcript: &Path, global_withdrawn: &Path, session_withdrawn: &Path) -> Option<Mark> {
    Some(Mark {
        transcript: mark(transcript)?,
        global_withdrawn: mark(global_withdrawn),
        session_withdrawn: mark(session_withdrawn),
    })
}

fn published() -> &'static Mutex<HashMap<String, Mark>> {
    static SEEN: OnceLock<Mutex<HashMap<String, Mark>>> = OnceLock::new();
    SEEN.get_or_init(Default::default)
}

fn record_published_in(map: &mut HashMap<String, Mark>, session: String, now: Mark) {
    if map.len() >= SEEN_MAX && !map.contains_key(&session) {
        map.clear();
    }
    map.insert(session, now);
}

fn record_published(session: String, now: Mark) {
    let mut map = published().lock().unwrap_or_else(|e| e.into_inner());
    record_published_in(&mut map, session, now);
}

/// `<state root>/hook-carry/.seed-seen.json`: the last sweep's marks on disk.
fn seen_file(state_root: &Path) -> PathBuf {
    folder(state_root).join(".seed-seen.json")
}

/// Read bound on `.seed-seen.json`: SEEN_MAX marks of a session id and three file marks fit well under it.
const SEEN_FILE_MAX: u64 = 1 << 20;

fn file_mark_json(m: &FileMark) -> Value {
    json!([m.0, m.1, m.2, m.3])
}

fn file_mark_of(v: Option<&Value>) -> Option<FileMark> {
    let a = v?.as_array()?;
    Some((a.first()?.as_u64()?, a.get(1)?.as_u64()?, a.get(2)?.as_u64()?, a.get(3)?.as_i64()?))
}

fn mark_json(m: &Mark) -> Value {
    json!({
        "t": file_mark_json(&m.transcript),
        "g": m.global_withdrawn.as_ref().map(file_mark_json),
        "s": m.session_withdrawn.as_ref().map(file_mark_json),
    })
}

fn mark_of(v: &Value) -> Option<Mark> {
    Some(Mark {
        transcript: file_mark_of(v.get("t"))?,
        global_withdrawn: file_mark_of(v.get("g")),
        session_withdrawn: file_mark_of(v.get("s")),
    })
}

/// The marks the last sweep left on disk. An unreadable or shapeless file answers empty — the sweep
/// then republishes, the cost this file exists to avoid; a wrong skip is never written.
fn load_seen(state_root: &Path) -> HashMap<String, Mark> {
    let Ok(bytes) = fleetd_infra::filecache::read_bounded(&seen_file(state_root), SEEN_FILE_MAX) else {
        return HashMap::new();
    };
    let Ok(doc) = fleetd_infra::json::decode::<Value>(&bytes) else { return HashMap::new() };
    doc.get("marks")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter(|(s, _)| valid_session(s))
        .filter_map(|(s, v)| mark_of(v).map(|m| (s.clone(), m)))
        .take(SEEN_MAX)
        .collect()
}

/// Write the sweep's marks beside the carries; identical bytes are not rewritten.
fn save_seen(state_root: &Path, marks: &HashMap<String, Mark>) {
    // Nothing to remember: writing nothing. An empty doc buys no warm start, and `hook-carry/` is
    // the folder a fold with no session must leave alone (hotfix_7f8a0dd6fa2a).
    if marks.is_empty() {
        return;
    }
    let doc = json!({
        "v": 1,
        "marks": marks.iter().map(|(s, m)| (s.clone(), mark_json(m))).collect::<Map<String, Value>>(),
    });
    let text = fleetd_infra::pyjson::dumps_value(&doc, None, true) + "\n";
    let _ = super::write_text_checked(&seen_file(state_root), &text);
}

/// What `hook.stats` says of the rules files written and of the marks held.
pub(crate) fn stats_census() -> [fleetd_infra::heap::Reading; 2] {
    use fleetd_infra::heap::Reading;
    [
        Reading::new("hooks.fallback.rules_written", "powercompact/fallback.rs:RULES_WRITTEN", "RULES_WRITTEN_MAX")
            .bound(RULES_WRITTEN_MAX)
            .read(&RULES_WRITTEN, |r, held| r.of(held.as_ref().map_or(0, HashMap::len), held)),
        Reading::new("hooks.fallback.seen", "powercompact/fallback.rs:SEEN", "SEEN_MAX").bound(SEEN_MAX).read(published(), |r, held| r.of(held.len(), held)),
    ]
}

/// The opted-in seats' registered sessions the last sweep found, for the census bound (0 until a sweep).
static SWEPT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Keep only the marks of sessions an opted-in seat still registers. A session no seat registers is never swept
/// again; its own prompt publishes without a mark.
fn keep_sessions(marks: &mut HashMap<String, Mark>, live: &std::collections::HashSet<String>) {
    SWEPT.store(live.len(), std::sync::atomic::Ordering::Relaxed);
    marks.retain(|session, _| live.contains(session));
}

/// What one sweep did (`seed_carries`' counts).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Seeded {
    pub seen: usize,
    pub published: usize,
    pub unchanged: usize,
    pub owed: usize,
}

/// `seed_carries`: publish the fold fallback of every carrying seat's registered session (a Claude-harness seat by default, the opt-in file's entry overriding), newest transcript first, so the owner-words file is on disk before the session's first answered prompt.
pub fn seed(state_root: &Path, global_dir: &Path, settings: &BTreeMap<String, Value>) -> Seeded {
    let mut out = Seeded::default();
    if !inject_enabled(settings) {
        return out;
    }
    let knobs = Knobs::new(global_dir, settings).with_state_root(state_root);
    let register = fleetd_seats::record::Register::new(state_root.join("seats"), global_dir.join("seats")).with_global_dir(global_dir);
    let mut found: Vec<(SystemTime, String, String, PathBuf)> = Vec::new();
    let Ok(names) = register.names() else { return out };
    for seat in &names {
        let Ok(Some(record)) = register.get_map(seat) else { continue };
        let harness = fleetd_seats::carryoptin::harness_of(&record);
        if !knobs.enabled_for_harness(&BTreeMap::new(), Some(seat), harness.as_deref()) { continue; }
        let text = |k: &str| record.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        let (session, home, cli) = (text("session"), text("config_home"), text("cli").trim().to_ascii_lowercase());
        if !valid_session(&session) || home.is_empty() || matches!(cli.as_str(), "codex" | "pi" | "devin") {
            continue;
        }
        // A packed one has not moved since its last publish: that carry stands until its session writes again.
        let Some(transcript) = fleetd_seats::facts::newest_transcript(&home, &session).filter(|p| !fleetd_infra::transcript::is_packed(p)) else { continue };
        let Ok(at) = fs::metadata(&transcript).and_then(|m| m.modified()) else { continue };
        found.push((at, seat.clone(), session, transcript));
    }
    found.sort_by_key(|row| std::cmp::Reverse(row.0));
    let live: std::collections::HashSet<String> = found.iter().map(|row| row.2.clone()).collect();
    keep_sessions(&mut published().lock().unwrap_or_else(|e| e.into_inner()), &live);
    // The last process's marks stand on disk too: without them a front's restart re-reads every
    // opted-in transcript once to republish what did not move. This process's own marks win.
    {
        let mut map = published().lock().unwrap_or_else(|e| e.into_inner());
        for (session, mark) in load_seen(state_root) {
            if live.contains(&session) {
                map.entry(session).or_insert(mark);
            }
        }
    }
    let mut left = scan_bytes(settings);
    let global_withdrawn = super::condense::global_withdrawn_path(global_dir, settings);
    for (_, seat, session, transcript) in found {
        out.seen += 1;
        let session_withdrawn = super::condense::session_withdrawn_path(global_dir, &session);
        let now = seed_mark(&transcript, &global_withdrawn, &session_withdrawn);
        let owner = folder(state_root).join(format!("{session}{OWNER_SUFFIX}"));
        let last = published().lock().unwrap_or_else(|e| e.into_inner()).get(&session).copied();
        if last.is_some() && last == now && fs::metadata(&owner).is_ok_and(|m| m.len() > 0) {
            out.unchanged += 1;
            continue;
        }
        let path = transcript.to_string_lossy().into_owned();
        let p = publish(state_root, global_dir, settings, &session, &path, Some(&seat), true, Some(left), None);
        left = left.saturating_sub(p.read);
        if p.whole {
            out.published += 1;
            if let Some(after) = seed_mark(&transcript, &global_withdrawn, &session_withdrawn).or(now) {
                record_published(session, after);
            }
        } else {
            out.owed += 1;
        }
    }
    {
        let map = published().lock().unwrap_or_else(|e| e.into_inner());
        save_seen(state_root, &map);
    }
    out
}

/// The fold fallback's last publish per session: one mark per opted-in seat's registered session, the rest dropped at
/// each sweep, so the opt-in file's seats bound it.
pub(crate) fn census() -> Vec<fleetd_infra::heap::Reading> {
    let reading = fleetd_infra::heap::Reading::new("hooks.powercompact.published", "powercompact/fallback.rs:SEEN", "powercompact opt-in seats")
        .bound(SWEPT.load(std::sync::atomic::Ordering::Relaxed));
    vec![reading.read(published(), |r, held| r.of(held.len(), held))]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fallback_seen_cache_is_bounded() {
        let mut map = HashMap::new();
        for i in 0..(SEEN_MAX + 64) {
            record_published_in(
                &mut map,
                format!("sess-cap-{i}"),
                Mark { transcript: (1, i as u64, 128, 1_000), global_withdrawn: None, session_withdrawn: None },
            );
        }
        assert!(!map.is_empty() && map.len() <= SEEN_MAX, "{}", map.len());
    }

    /// A sweep keeps only the sessions the opted-in seats register, and the census names that bound.
    #[test]
    fn a_sweep_keeps_only_the_marks_of_sessions_a_seat_registers() {
        let mut marks: HashMap<String, Mark> = HashMap::new();
        for s in ["live", "gone-1", "gone-2"] {
            marks.insert(
                s.into(),
                Mark { transcript: (1, 2, 3, 4), global_withdrawn: None, session_withdrawn: None },
            );
        }
        keep_sessions(&mut marks, &std::collections::HashSet::from(["live".to_string()]));
        assert_eq!(marks.keys().collect::<Vec<_>>(), vec!["live"]);
        let r = census().into_iter().next().unwrap();
        assert_eq!(r.bound_kind, "powercompact opt-in seats");
        assert!(r.bound.is_some(), "{r:?}");
    }

    #[test]
    fn seen_marks_round_trip_and_a_shapeless_file_reads_empty() {
        let dir = std::env::temp_dir().join(format!("g5-seen-{}-{}", std::process::id(), SEEN_MAX));
        let _ = fs::remove_dir_all(&dir);
        let root = dir.join("front");
        let mut marks: HashMap<String, Mark> = HashMap::new();
        marks.insert(
            "sess-a".into(),
            Mark { transcript: (1, 2, 3, 4), global_withdrawn: Some((5, 6, 7, 8)), session_withdrawn: None },
        );
        marks.insert(
            "sess-b".into(),
            Mark { transcript: (9, 10, 11, 12), global_withdrawn: None, session_withdrawn: Some((13, 14, 15, 16)) },
        );
        save_seen(&root, &marks);
        assert_eq!(load_seen(&root), marks);

        fs::write(seen_file(&root), b"not json\n").unwrap();
        assert!(load_seen(&root).is_empty());
        fs::write(seen_file(&root), br#"{"v":1,"marks":{"bad name!":{"t":[1,2,3,4],"g":null,"s":null}},"sess-c":{"t":[1,2],"g":null,"s":null}}"#).unwrap();
        assert!(load_seen(&root).is_empty(), "invalid session ids and short marks are dropped");
        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod hardening_w4_tests {
    use super::*;

    #[test]
    fn mark_does_not_panic_on_far_future_mtime() {
        let dir = std::env::temp_dir().join(format!("g5-fallback-w4-mtime-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("transcript.jsonl");
        fs::write(&file, b"x\n").unwrap();
        let status = std::process::Command::new("touch")
            .args(["-d", "2300-01-01T00:00:00Z"])
            .arg(&file)
            .status()
            .unwrap();
        assert!(status.success(), "touch -d 2300-01-01T00:00:00Z failed");
        let got = mark(&file);
        let _ = fs::remove_dir_all(&dir);
        assert!(got.is_some(), "mark must not panic on far-future mtime");
    }

    #[test]
    fn g2_write_whole_zero_reread_at_rest_and_detects_staler_cut() {
        let dir = std::env::temp_dir().join(format!("g5-g2-pc-whole-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sess-g2.fallback.carry.full.txt");
        let mut body = String::from("HEADER\n");
        let pad = "w".repeat(360);
        for i in 0..1800 {
            body.push_str(&format!("  - [id{i:04} 2026-12-14T00:00:00Z] {pad}\n"));
        }
        assert!(body.len() > 700_000, "carry fixture should be >700 KiB, got {}", body.len());

        assert_eq!(write_whole(&path, &body).unwrap(), Some(true));

        // 5 repeat write_whole calls with identical text must read 0 bytes and write 0 bytes.
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for _ in 0..5 {
            assert_eq!(write_whole(&path, &body).unwrap(), Some(false));
        }
        let rest_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert!(rest_rchar < 1024, "unchanged write_whole must read 0 file bytes, got {rest_rchar}");

        // Staler cut (no owner word against the 1800 held) must return Ok(None) with 0 bytes read.
        let r1 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        assert_eq!(write_whole(&path, "stale\n").unwrap(), None);
        let stale_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r1);
        assert!(stale_rchar < 1024, "staler write_whole check must read 0 file bytes when cached, got {stale_rchar}");

        // External overwrite with 1805 owner lines must be detected immediately.
        let mut bigger = body.clone();
        for i in 1800..1805 {
            bigger.push_str(&format!("  - [id{i:04} 2026-12-14T00:01:00Z] extra\n"));
        }
        let tmp = dir.join("bigger.tmp");
        fs::write(&tmp, &bigger).unwrap();
        fs::rename(&tmp, &path).unwrap();
        assert_eq!(write_whole(&path, &body).unwrap(), None);

        let _ = fs::remove_dir_all(&dir);
    }
}
