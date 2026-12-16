//! The fold fallback on disk (gen3 fleetd/hooks/compaction.py `publish_fallback`, `_publish`, `publish_carry`,
//! `seed_carries`, and powercompact.py `fallback_carry`, at gen3 6acbdc96).
//!
//! THE CLASS IT CURES. A fold whose PreCompact or SessionStart(compact) the front never answered (a restart, a stalled
//! front, a lost answer) reached the fresh context with nothing of fleet's and none of the owner's words. The kept client
//! cannot ask the front then, so the front leaves the answer under its state root ahead of time, beside the always-hold
//! denials (crate::holds), and the client prints it on a miss (gen3 client/cmd/fleet/carry.go `carryOnMiss`):
//!
//! - `<state root>/hook-carry/<session>.txt`: the recovery pointer (SessionStart compact and resume print it);
//! - `<state root>/hook-carry/<session>.owner.txt`: for a power-compact session, the owner-words carry, the block a fold
//!   would deliver from the session's whole transcript (the owner's words newest first, any that fit no answer kept
//!   verbatim in the overflow file it names), with no working tail; blank when the words are OWED (not yet read).
//!
//! WHEN. At the front's start for every opted-in seat's registered session ([`seed`], gen3 policy.py:900: 12-01 a lead
//! seat folded 3 min 48 s after a restart and found none), after each answered PreCompact (its capture has just read the
//! words), and after each answered prompt of an opted-in seat ([`publish`] under `carry.seed_scan_bytes`).
//!
//! FLOORS (gen3 behaviour not carried): relayed directives, the STANDING GRANTS card in the file (the answered carry
//! renders it fresh), and the codex, pi and devin owner readers (a seat whose record names one of those harnesses is
//! not seeded: the claude reader would misread it). The pinned-rules restore IS carried (gen3 `rules_restore`): the
//! PreCompact arm and each power-compact SessionStart(compact) rebuild it from the project's pinned lane
//! (crate::pinnedlane::PinnedSource::rules_restore) and `publish_pointer` writes it generation-ordered.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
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
/// `carry.seed_scan_bytes`: the transcript bytes one sweep (or one prompt's refresh) may read for owner words.
pub const SCAN_SETTING: &str = "carry.seed_scan_bytes";
const SCAN_DEFAULT: u64 = 32 * 1024 * 1024;
/// `_FALLBACK_KEEP_S`: a published file of another session older than this is removed when a publish writes.
const KEEP: Duration = Duration::from_secs(7 * 86_400);
/// `_FALLBACK_FRAME_BYTES`: room the client's own frame line takes beside the pair it prints.
const FRAME_BYTES: usize = 512;
/// `CLAUDE_HOOK_PERSIST_THRESHOLD_CHARS`: what the harness keeps of a hook's stdout; the client prints both files.
const PERSIST_CHARS: usize = 10_000;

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

/// The order rules restores were computed in, process-wide (gen3 7f8a0dd6fa2a `RULES_GEN`): a restore takes its
/// number when its rules are read, so a write queued behind the answer carries the age of what it holds, not the
/// time the worker reached it.
static RULES_GEN: AtomicU64 = AtomicU64::new(1);
/// Cap on per-path generation entries kept in `RULES_WRITTEN`.
const RULES_WRITTEN_MAX: usize = 4096;
/// Cap on per-session transcript marks kept in `SEEN`.
const SEEN_MAX: usize = 4096;

/// The newest generation written to each rules file this process; a write older than it is dropped (gen3
/// `RULES_WRITTEN`).
static RULES_WRITTEN: Mutex<Option<HashMap<PathBuf, u64>>> = Mutex::new(None);

/// A fresh generation for a rules restore read now.
pub fn rules_generation() -> u64 {
    RULES_GEN.fetch_add(1, Ordering::SeqCst)
}

/// Publish `<session>.txt` — the rules restore and the recovery pointer a missed start prints (gen3 06af749903c2
/// `publish_rules`). `Ok(true)` wrote it; `Ok(false)` kept identical bytes or a readable newer restore; `Err` rejects
/// an unpublished path (such as a directory blocking rename or a vanished newer restore) without advancing
/// `RULES_WRITTEN`. The lock spans publication to order concurrent writers.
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
    if book.len() >= RULES_WRITTEN_MAX && !book.contains_key(&path) {
        book.clear();
    }
    book.insert(path, generation);
    Ok(wrote)
}

/// Write `<session>.txt` — the rules restore and the recovery pointer a missed start prints — unless a newer
/// restore already landed there; true when it wrote (gen3 7f8a0dd6fa2a + 06af749903c2 `publish_rules`).
pub fn publish_pointer(dir: &Path, session: &str, rules: &str, generation: u64) -> bool {
    try_publish_pointer(dir, session, rules, generation).unwrap_or(false)
}

/// `fallback_overflow_path`: the session's whole carry, every owner word of the fallback in full. The fleet-carry plugin
/// reads this file in every compaction it rides (register.ts `carried`: `<store>/<session>.fallback.carry.full.txt`) and
/// says "not read inline" when it is absent, so [`publish`] writes it at every whole publish, not only when the owner
/// file overflows (12-12: eight opted-in sessions whose carry fit the owner file had none, and every compaction of
/// fleet-seats-expert and fleet-rebuild-qwen-2 reached the agent by the hook answer alone).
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

/// One session's fold fallback (`_publish` + `publish_fallback`): the recovery pointer for every session, and for a
/// `power` session the owner-words carry over its whole transcript. `scan` bounds the owner-words read: a session with
/// more unread than that is left OWED (a blank owner file, unless one is already there) for a later publish. Never
/// raises; an invalid session id writes nothing. `rules` is the precompact's own rules restore and the generation it
/// was read at (gen3 f07eab246ed8): a publish carrying it writes that file; one without (`None`, a prompt's refresh or
/// a sweep) keeps a rules file a precompact already wrote, writing the pointer alone only when none stands or the
/// restore is off — gen3 `publish_fallback`'s `rules_off || !rules_path.exists()` arm.
#[allow(clippy::too_many_arguments)]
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
    // The pointer goes through the generation book (gen3 7f8a0dd6fa2a): a publish queued behind a newer answer-path
    // write is dropped rather than landing over it.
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
                let knobs = Knobs::new(global_dir, settings);
                let cap = match knobs.inline_max_bytes(seat) {
                    0 => PERSIST_CHARS,
                    n => n.min(PERSIST_CHARS),
                };
                let room = cap.saturating_sub(recovery_line(session).len() + 1 + FRAME_BYTES).max(1024);
                let manifest = json!({"session_id": session, "seat": seat.unwrap_or(""), "compact_epoch": EPOCH,
                                      "carry_attempt": "", "witness_sha": ""});
                let manifest = manifest.as_object().cloned().unwrap_or_default();
                let frame = knobs.selfcheck_frame_text();
                let budgets = (knobs.carry_max_bytes(seat), Some(0), Some(room));
                // The whole carry first, uncapped: the file the plugin reads, whether or not the owner file below spills
                // into it (gen3 `render_verbatim_carry` wrote it only on a spill, so a carry that fit left the plugin
                // nothing to read; ledger/divergences.jsonl `fallback-carry-file-written-at-every-publish`).
                let whole = carry_path(global_dir, session);
                let (all, _) = render_manifest(&manifest, &snap.words, (budgets.0, budgets.1, Some(0)), None, frame.as_deref(), None);
                match write_whole(&whole, &all, snap.words.len()) {
                    Ok(Some(wrote)) => out.wrote |= wrote,
                    // A staler cut than the one on disk: nothing of it is written.
                    Ok(None) => return out,
                    // Not on disk: the publish is not whole, so a sweep marks nothing and the next one writes it again.
                    Err(_) => out.whole = false,
                }
                let (block, _) = render_manifest(&manifest, &snap.words, budgets, Some(&whole), frame.as_deref(), None);
                match super::write_text_checked(&owner_path, &format!("{block}\n")) {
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

/// Every whole-carry check-and-write of this process, one at a time: the prompt publishes (settle) and the start sweep
/// run in the front's one process, so the word count read and the replace that follows it are one step for them
/// (fleet-codex read-after 0f25e317: the count and the atomic replace were separate, so two writers were not fenced).
static WHOLE_WRITE: Mutex<()> = Mutex::new(());

/// Write `text`, a cut holding `words` owner words, as the whole carry at `path` unless the file already holds more
/// (a staler cut, as a sweep racing a prompt's publish): Ok(None) then, and nothing written. Ok(Some(wrote)) otherwise.
pub fn write_whole(path: &Path, text: &str, words: usize) -> std::io::Result<Option<bool>> {
    let _one = WHOLE_WRITE.lock().unwrap_or_else(|e| e.into_inner());
    if owner_lines(path) > words {
        return Ok(None);
    }
    super::write_text_checked(path, text).map(Some)
}

/// The owner words a published whole carry holds: its `  - [<id> <stamp>]` lines (render.rs `verbatim_with_frame`).
fn owner_lines(path: &Path) -> usize {
    super::cached_owner_lines(path)
}

/// Another session's published file older than [`KEEP`] goes when a publish writes.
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
pub fn scan_bytes(settings: &BTreeMap<String, Value>) -> u64 {
    settings.get(SCAN_SETTING).filter(|v| !v.is_boolean()).and_then(Value::as_i64).filter(|v| *v > 0).map_or(SCAN_DEFAULT, |v| v as u64)
}

fn inject_enabled(settings: &BTreeMap<String, Value>) -> bool {
    settings.get("inject.enabled").and_then(Value::as_bool).unwrap_or(false)
}

/// gen3 `rules_restore_off`: `compaction.rules_chars` <= 0 turns the restore off, so the file holds the pointer alone.
fn rules_off(settings: &BTreeMap<String, Value>) -> bool {
    settings
        .get("compaction.rules_chars")
        .or_else(|| crate::facts::catalog_default("compaction.rules_chars"))
        .and_then(Value::as_i64)
        .is_some_and(|n| n <= 0)
}

/// After an answered PreCompact of a power-compact main thread: its capture has just read the owner words through the
/// cut, so this publish reads only what was appended since (gen3 runs `seed_carries` there; this front publishes the
/// session that compacted). The rules restore and generation the answer path read ride the capture (gen3 f07eab246ed8):
/// the queued publish writes the same file, generation-ordered behind the answer's own write.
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
    let power = Knobs::new(global_dir, settings).enabled(&BTreeMap::new(), seat);
    publish(state_root, global_dir, settings, text("session_id"), text("transcript_path"), seat, power, Some(scan_bytes(settings)), None)
}

/// A transcript's identity and size, as the last whole publish saw it (`_transcript_mark`).
type Mark = (u64, u64, u64, i64);

fn mark(transcript: &Path) -> Option<Mark> {
    let m = fs::metadata(transcript).ok()?;
    let mtime_ns = m.mtime().saturating_mul(1_000_000_000_i64).saturating_add(m.mtime_nsec());
    Some((m.dev(), m.ino(), m.len(), mtime_ns))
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

fn rules_written_census_of(lock: &Mutex<Option<HashMap<PathBuf, u64>>>) -> Value {
    match lock.try_lock() {
        Ok(guard) => match guard.as_ref() {
            Some(map) => {
                let bytes: usize = map.capacity() * std::mem::size_of::<(PathBuf, u64)>()
                    + map.keys().map(|p| p.as_os_str().len()).sum::<usize>();
                json!({"entries": map.len(), "bytes": bytes as u64, "bound": RULES_WRITTEN_MAX, "skipped": false})
            }
            None => json!({"entries": 0, "bytes": 0, "bound": RULES_WRITTEN_MAX, "skipped": false}),
        },
        Err(std::sync::TryLockError::Poisoned(p)) => match p.into_inner().as_ref() {
            Some(map) => {
                let bytes: usize = map.capacity() * std::mem::size_of::<(PathBuf, u64)>()
                    + map.keys().map(|p| p.as_os_str().len()).sum::<usize>();
                json!({"entries": map.len(), "bytes": bytes as u64, "bound": RULES_WRITTEN_MAX, "skipped": false})
            }
            None => json!({"entries": 0, "bytes": 0, "bound": RULES_WRITTEN_MAX, "skipped": false}),
        },
        Err(std::sync::TryLockError::WouldBlock) => {
            json!({"entries": 0, "bytes": 0, "bound": RULES_WRITTEN_MAX, "skipped": true})
        }
    }
}

fn seen_census_locked(map: &HashMap<String, Mark>) -> Value {
    let bytes: usize = map.capacity() * std::mem::size_of::<(String, Mark)>()
        + map.keys().map(String::capacity).sum::<usize>();
    json!({"entries": map.len(), "bytes": bytes as u64, "bound": SEEN_MAX, "skipped": false})
}

fn seen_census_of(lock: &Mutex<HashMap<String, Mark>>) -> Value {
    match lock.try_lock() {
        Ok(map) => seen_census_locked(&map),
        Err(std::sync::TryLockError::Poisoned(p)) => seen_census_locked(&p.into_inner()),
        Err(std::sync::TryLockError::WouldBlock) => {
            json!({"entries": 0, "bytes": 0, "bound": SEEN_MAX, "skipped": true})
        }
    }
}

/// Non-blocking heap census of `hooks.fallback.rules_written` and `hooks.fallback.seen`.
pub(crate) fn cache_census() -> (Value, Value) {
    (rules_written_census_of(&RULES_WRITTEN), seen_census_of(published()))
}

/// The opted-in seats' registered sessions the last sweep found, for the census bound (0 until a sweep).
static SWEPT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Keep only the marks of sessions an opted-in seat still registers (12-07 heap census: one mark per session ever
/// published, never dropped). A session no seat registers is never swept again; its own prompt publishes without a mark.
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

/// `seed_carries`: publish the fold fallback of every opted-in seat's registered session, newest transcript first, so
/// the owner-words file is on disk before the session's first answered prompt. A session whose transcript has not moved
/// since its last whole publish costs one stat; the sweep's reads together take at most `carry.seed_scan_bytes`, and a
/// session past what is left is marked OWED for a later sweep or its own prompt. Under `inject.enabled`, as gen3.
pub fn seed(state_root: &Path, global_dir: &Path, settings: &BTreeMap<String, Value>) -> Seeded {
    let mut out = Seeded::default();
    if !inject_enabled(settings) {
        return out;
    }
    let knobs = Knobs::new(global_dir, settings);
    let register = fleetd_seats::record::Register::new(state_root.join("seats"), global_dir.join("seats")).with_global_dir(global_dir);
    let mut found: Vec<(SystemTime, String, String, PathBuf)> = Vec::new();
    for seat in knobs.optin_seats() {
        let Ok(Some(record)) = register.get_map(seat) else { continue };
        let text = |k: &str| record.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        let (session, home, cli) = (text("session"), text("config_home"), text("cli").trim().to_ascii_lowercase());
        if !valid_session(&session) || home.is_empty() || matches!(cli.as_str(), "codex" | "pi" | "devin") {
            continue;
        }
        let Some(transcript) = fleetd_seats::facts::newest_transcript(&home, &session) else { continue };
        let Ok(at) = fs::metadata(&transcript).and_then(|m| m.modified()) else { continue };
        found.push((at, seat.clone(), session, transcript));
    }
    found.sort_by_key(|row| std::cmp::Reverse(row.0));
    let live: std::collections::HashSet<String> = found.iter().map(|row| row.2.clone()).collect();
    keep_sessions(&mut published().lock().unwrap_or_else(|e| e.into_inner()), &live);
    let mut left = scan_bytes(settings);
    for (_, seat, session, transcript) in found {
        out.seen += 1;
        let now = mark(&transcript);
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
            if let Some(now) = now {
                record_published(session, now);
            }
        } else {
            out.owed += 1;
        }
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
    fn fallback_seen_cache_is_bounded_and_reports_exact_bytes() {
        let local = Mutex::new(HashMap::new());
        {
            let mut map = local.lock().unwrap();
            for i in 0..(SEEN_MAX + 64) {
                record_published_in(&mut map, format!("sess-cap-{i}"), (1, i as u64, 128, 1_000));
            }
        }
        let seen = seen_census_of(&local);
        assert_eq!(seen["skipped"], json!(false), "{seen}");
        let entries = seen["entries"].as_u64().unwrap() as usize;
        assert!(entries > 0 && entries <= SEEN_MAX, "{seen}");
        assert!(seen["bytes"].as_u64().unwrap() > 0, "{seen}");
        assert_eq!(seen["bound"].as_u64(), Some(SEEN_MAX as u64));

        // Contended lock must stay non-blocking and report skipped: true.
        let _guard = local.lock().unwrap();
        let skipped = seen_census_of(&local);
        assert_eq!(skipped["skipped"], json!(true), "{skipped}");
        assert_eq!(skipped["entries"], json!(0), "{skipped}");
        assert_eq!(skipped["bytes"], json!(0), "{skipped}");
        assert_eq!(skipped["bound"].as_u64(), Some(SEEN_MAX as u64));
    }

    /// 12-07 heap census: the fallback kept one mark per session ever published. A sweep keeps only the sessions the
    /// opted-in seats register, and the census names that bound.
    #[test]
    fn a_sweep_keeps_only_the_marks_of_sessions_a_seat_registers() {
        let mut marks: HashMap<String, Mark> = HashMap::new();
        for s in ["live", "gone-1", "gone-2"] {
            marks.insert(s.into(), (1, 2, 3, 4));
        }
        keep_sessions(&mut marks, &std::collections::HashSet::from(["live".to_string()]));
        assert_eq!(marks.keys().collect::<Vec<_>>(), vec!["live"]);
        let r = census().into_iter().next().unwrap();
        assert_eq!(r.bound_kind, "powercompact opt-in seats");
        assert!(r.bound.is_some(), "{r:?}");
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

        assert_eq!(write_whole(&path, &body, 1800).unwrap(), Some(true));

        // 5 repeat write_whole calls with identical text must read 0 bytes and write 0 bytes.
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for _ in 0..5 {
            assert_eq!(write_whole(&path, &body, 1800).unwrap(), Some(false));
        }
        let rest_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert!(rest_rchar < 1024, "unchanged write_whole must read 0 file bytes, got {rest_rchar}");

        // Staler cut (fewer words than cached 1800) must return Ok(None) with 0 bytes read.
        let r1 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        assert_eq!(write_whole(&path, "stale\n", 1799).unwrap(), None);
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
        assert_eq!(write_whole(&path, &body, 1800).unwrap(), None);

        let _ = fs::remove_dir_all(&dir);
    }
}
