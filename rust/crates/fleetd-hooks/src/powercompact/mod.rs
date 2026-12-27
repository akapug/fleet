//! THE DUTY. Every owner word carries through every compaction. A power-compact seat (`FLEET_POWER_COMPACT=1` in the
//! caller's environment, or named in `<global>/.state/powercompact/optin-seats.json`) carries its owner's
//! provenance-qualified words verbatim across each fold, with the open obligations, live workers and working tail
//! PreCompact captured.
//!
//! A CLAUDE CODE COMPACTION IS PRECOMPUTED. PreCompact fires once when the background summary starts and the summary is
//! applied 15-27 minutes later, so the carry is re-read against the transcript at SessionStart(compact) ([`attach`]),
//! never trusted from PreCompact alone: the owner words typed since are merged in, and a manifest past
//! `compaction.powercompact_stale_manifest_s` (the shipped Fleet catalog's default, 2400 s) rides under its age banner.
//!
//! ONE CARRIER PER GENERATION. The generation a start carries is reserved for that one response (never its logical call:
//! two answers to one client attempt are two holders) under the session's carry lock: an overlapping start is answered
//! without it, and the carrier settles it by its own response token (crate::settle::answered), delivered consuming it,
//! undelivered releasing it to the next start, even where its call's once-only after-work already ran for the other
//! answer. An answer that never settles holds it [`RESERVE_S`]. This is exactly-once delivery as far as the
//! front's settlement knows; a send the front counts delivered that the seat never shows is beyond it.

mod attach;
pub mod check;
pub mod condense;
pub(crate) mod delegated;
pub mod fallback;
mod incident;
pub mod lineage;
pub(crate) mod owners;
pub(crate) mod practices;
pub(crate) use practices::{first_turn_delivered, in_turns, pending_first_turn, stage_first_turn};
mod render;
mod replies;
mod score;
pub(crate) mod skills;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use fleetd_infra::fs::{replace_atomic, ReplaceOptions};
use fleetd_infra::heap::Reading;
use serde_json::Value;

pub use attach::{fold_carry, hook_compact, inline_carry, precompact, precompact_in, release, render_manifest, settle_consume, settle_precompact, standing_head, FoldCarry, AGY_CARRY_TAG, CONSUME, PLUGIN_ROW_FRESH_S, PRECOMPACT, RESERVE_S, RULES_FILE};
pub use fallback::refresh_head_for_seat;
pub(crate) use attach::{agy_checkpoint_carry, agy_helper_carry, delegated_within, seat_pages, devin_compact_carry, mark_devin_compact};
pub use condense::{active_withdrawals, extract_tool_outcome_hint_with_meta, record_restore, record_withdrawal, Withdrawal, WITHDRAWN_TOMBSTONE_PREFIX};
pub use incident::{settle_incident, INCIDENT};
pub use owners::{capture, distinct, OwnerReader, OwnerWord};
pub use replies::{answers, step, Reply, Step, TurnWatch};
pub use score::{settle_score, FOLD_WAIT, SCORE};
pub use render::{incomplete_banner, not_inline_line, not_inline_variants, older_owner_note, stale_banner, steering_hint, Carry, InlineCarry, CARRY_TAG, KEEP_IN_REPLY};

pub const ENV_ENABLE: &str = "FLEET_POWER_COMPACT";
pub const ENABLED_SETTING: &str = "powercompact.enabled";
pub const SUMMARY_INSTRUCTIONS_SETTING: &str = fleetd_infra::scoped_words::SUMMARY;
const OPTIN_FILE: &str = "optin-seats.json";
const INLINE_MAX_BYTES_SETTING: &str = "compaction.powercompact_inline_max_bytes";
const TAIL_WINDOW_SETTING: &str = "compaction.powercompact_tail_s";
const TAIL_BUDGET_SETTING: &str = "compaction.powercompact_tail_tokens";
const TAIL_SCAN_SETTING: &str = "compaction.powercompact_tail_scan_bytes";
const STALE_SCAN_SETTING: &str = "compaction.powercompact_stale_scan_bytes";
pub const STALE_MANIFEST_SETTING: &str = "compaction.powercompact_stale_manifest_s";
/// Dedicated byte budget for the `DELEGATED RESULTS` projection in compaction carry (0 = off).
pub const DELEGATED_RESULTS_BYTES_SETTING: &str = "compaction.delegated_results_bytes";
pub const DEFAULT_DELEGATED_RESULTS_BYTES: usize = 4096;
const DEFAULT_INLINE_MAX_BYTES: usize = 9000;
const DEFAULT_STEERING_MAX_BYTES: usize = 4096;
const DEFAULT_CARRY_MAX_BYTES: usize = 8192;
const DEFAULT_TAIL_WINDOW_S: i64 = 1800;
const BYTES_PER_TOKEN: i64 = 4;
const DEFAULT_TAIL_MAX_BYTES: usize = 24_000 * BYTES_PER_TOKEN as usize;
const DEFAULT_TAIL_SCAN_BYTES: u64 = 8 * 1024 * 1024;
const DEFAULT_STALE_SCAN_BYTES: u64 = 16 * 1024 * 1024;

/// The seat one compaction stage is accounted to, from ONE binding for PreCompact and SessionStart(compact) alike.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CallerSeat {
    Seat(Option<String>),
    /// A signed caller whose key is enrolled under another session than the payload's: neither stage carries for it.
    Mismatch { seat: String },
}

pub fn caller_seat(bound: Option<&crate::Bound>, session: &str, unsigned: impl FnOnce() -> Option<String>) -> CallerSeat {
    match bound {
        Some(b) if b.session.as_deref().is_some_and(|s| s != session) => CallerSeat::Mismatch { seat: b.seat.clone() },
        Some(b) => CallerSeat::Seat(Some(b.seat.clone())),
        None => CallerSeat::Seat(unsigned()),
    }
}

/// The knobs one call reads: the effective settings and the opt-in file under the fleet global.
pub struct Knobs<'a> {
    global_dir: &'a Path,
    state_root: Option<&'a Path>,
    settings: &'a BTreeMap<String, Value>,
    optin: BTreeMap<String, Value>,
}

impl<'a> Knobs<'a> {
    pub fn new(global_dir: &'a Path, settings: &'a BTreeMap<String, Value>) -> Self {
        Knobs { global_dir, state_root: None, settings, optin: load_optin(global_dir) }
    }

    pub fn with_state_root(mut self, state_root: &'a Path) -> Self {
        self.state_root = Some(state_root);
        self
    }

    /// `powercompact.enabled(seat)` with an already-read `harness` (avoids re-reading the seat record when in hand).
    pub fn enabled_for_harness(&self, environ: &BTreeMap<String, String>, seat: Option<&str>, harness: Option<&str>) -> bool {
        let off = live_settings_doc(self.global_dir)
            .and_then(|v| v.get(ENABLED_SETTING).and_then(Value::as_bool))
            .or_else(|| self.settings.get(ENABLED_SETTING).and_then(Value::as_bool));
        if off == Some(false) { return false; }
        if environ.get(ENV_ENABLE).map(String::as_str) == Some("1") { return true; }
        let Some(seat) = seat.map(str::trim).filter(|s| !s.is_empty()) else { return false; };
        let entry = fleetd_seats::carryoptin::entry_for(&self.optin, seat);
        fleetd_seats::carryoptin::power_compact(entry, harness)
    }

    pub fn enabled(&self, environ: &BTreeMap<String, String>, seat: Option<&str>) -> bool {
        let harness = seat
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(|s| fleetd_seats::carryoptin::record_harness(self.state_root, self.global_dir, s));
        self.enabled_for_harness(environ, seat, harness.as_deref())
    }

    pub fn enabled_for_devin(&self, environ: &BTreeMap<String, String>, seat: Option<&str>) -> bool {
        let off = live_settings_doc(self.global_dir)
            .and_then(|v| v.get(ENABLED_SETTING).and_then(Value::as_bool))
            .or_else(|| self.settings.get(ENABLED_SETTING).and_then(Value::as_bool));
        if off == Some(false) {
            return false;
        }
        if environ.get(ENV_ENABLE).map(String::as_str) == Some("1") {
            return true;
        }
        let entry = seat
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(|s| fleetd_seats::carryoptin::entry_for(&self.optin, s));
        fleetd_seats::carryoptin::entry_override(entry).unwrap_or(true)
    }

    /// A per-seat integer option (never a bool) from the entry's object, when the entry is one.
    fn seat_int(&self, seat: Option<&str>, key: &str) -> Option<i64> {
        let seat = seat.map(str::trim).filter(|s| !s.is_empty())?;
        fleetd_seats::carryoptin::entry_for(&self.optin, seat)?.get(key).filter(|v| !v.is_boolean()).and_then(Value::as_i64)
    }

    fn setting_int(&self, key: &str) -> Option<i64> {
        self.settings.get(key).filter(|v| !v.is_boolean()).and_then(Value::as_i64)
    }

    pub(crate) fn inline_max_bytes(&self, seat: Option<&str>) -> usize {
        self.seat_int(seat, "inline_max_bytes")
            .filter(|v| *v >= 0)
            .or_else(|| fleetd_seats::profiles::int(self.settings, self.state_root, self.global_dir, seat, INLINE_MAX_BYTES_SETTING))
            .or_else(|| self.setting_int(INLINE_MAX_BYTES_SETTING).filter(|v| *v >= 0))
            .map_or(DEFAULT_INLINE_MAX_BYTES, |v| v as usize)
    }

    /// `compaction.powercompact_reply_marks`: how many of the newest owner words carry their reply mark.
    fn reply_marks(&self) -> usize {
        self.setting_int(replies::MARKS_SETTING)
            .filter(|v| *v >= 0)
            .or_else(|| crate::facts::catalog_default(replies::MARKS_SETTING).and_then(Value::as_i64))
            .map_or(64, |v| v as usize)
    }

    /// The carry bound: the entry (a bare number or the object's `max_carry_bytes`), else the seat family's word in
    /// `powercompact.optin_default_bytes` (native seats with no family inherit `seats.native_family`), else the `*`
    /// word, else the default.
    fn carry_max_bytes(&self, seat: Option<&str>) -> usize {
        let seat = seat.map(str::trim).filter(|s| !s.is_empty());
        if let Some(seat) = seat {
            if let Some(b) = fleetd_seats::carryoptin::entry_bound(fleetd_seats::carryoptin::entry_for(&self.optin, seat)) {
                return b as usize;
            }
        }
        let (harness, rec_family) = seat
            .map(|s| fleetd_seats::carryoptin::record_words(self.state_root, self.global_dir, s))
            .unwrap_or((None, None));
        let family = rec_family.or_else(|| {
            (harness.as_deref() == Some("claude-native")).then(|| {
                self.settings
                    .get("seats.native_family")
                    .or_else(|| crate::facts::catalog_default("seats.native_family"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|f| !f.is_empty())
                    .map(str::to_owned)
            }).flatten()
        });
        let words = self.settings.get(fleetd_seats::carryoptin::OPTIN_BYTES_KEY)
            .or_else(|| crate::facts::catalog_default(fleetd_seats::carryoptin::OPTIN_BYTES_KEY));
        fleetd_seats::carryoptin::bound_from_words(words, family.as_deref())
            .map_or(DEFAULT_CARRY_MAX_BYTES, |v| v as usize)
    }

    fn tail_window_s(&self, seat: Option<&str>) -> i64 {
        self.seat_int(seat, "tail_window_s")
            .filter(|v| *v >= 0)
            .or_else(|| self.setting_int(TAIL_WINDOW_SETTING).filter(|v| *v >= 0))
            .unwrap_or(DEFAULT_TAIL_WINDOW_S)
    }

    fn tail_max_bytes(&self, seat: Option<&str>) -> usize {
        if let Some(b) = self.seat_int(seat, "tail_max_bytes").filter(|v| *v >= 0) {
            return b as usize;
        }
        if let Some(t) = self.seat_int(seat, "tail_budget_tokens").filter(|v| *v >= 0) {
            return usize::try_from(t.saturating_mul(BYTES_PER_TOKEN)).unwrap_or(usize::MAX);
        }
        self.tail_profile(seat)
            .or_else(|| self.setting_int(TAIL_BUDGET_SETTING))
            .filter(|v| *v >= 0)
            .map_or(DEFAULT_TAIL_MAX_BYTES, |t| {
                usize::try_from(t.saturating_mul(BYTES_PER_TOKEN)).unwrap_or(usize::MAX)
            })
    }

    /// The working tail's tokens the seat's profile sets, None when no profile names them.
    fn tail_profile(&self, seat: Option<&str>) -> Option<i64> {
        fleetd_seats::profiles::int(self.settings, self.state_root, self.global_dir, seat, TAIL_BUDGET_SETTING)
    }

    /// `_scan_bytes`: a read bound from its setting (a positive int), else its named default.
    fn scan_bytes(&self, key: &str, default: u64) -> u64 {
        self.setting_int(key).filter(|v| *v > 0).map_or(default, |v| v as u64)
    }

    /// The seconds after its capture past which a manifest with bytes appended since is out of date: the setting when it
    /// holds a positive whole number, else the catalog's default (one copy of the bound, never a literal beside it).
    pub fn stale_manifest_s(&self) -> f64 {
        self.setting_int(STALE_MANIFEST_SETTING)
            .filter(|v| *v > 0)
            .or_else(|| crate::facts::catalog_default(STALE_MANIFEST_SETTING).and_then(Value::as_i64))
            .expect("the shipped Fleet catalog declares compaction.powercompact_stale_manifest_s") as f64
    }

    fn handoff_tail_bytes(&self) -> u64 {
        self.setting_int("handoff.tail_bytes").filter(|v| *v >= 0).map_or(262_144, |v| v as u64)
    }

    /// `compaction.delegated_results_bytes` read live per answer: 0 disables `DELEGATED RESULTS` immediately.
    pub fn delegated_results_bytes(&self) -> usize {
        let live = live_settings_doc(self.global_dir)
            .and_then(|v| v.get(DELEGATED_RESULTS_BYTES_SETTING).filter(|v| !v.is_boolean()).and_then(Value::as_i64));
        live.or_else(|| self.setting_int(DELEGATED_RESULTS_BYTES_SETTING))
            .filter(|v| *v >= 0)
            .map_or(DEFAULT_DELEGATED_RESULTS_BYTES, |v| v as usize)
    }

    fn selfcheck_frame_text(&self) -> Option<String> {
        let live = live_settings_doc(self.global_dir)
            .and_then(|v| v.get("compaction.selfcheck_frame_text").and_then(Value::as_str).map(str::to_string));
        live.or_else(|| self.settings.get("compaction.selfcheck_frame_text").and_then(Value::as_str).map(str::to_string))
    }

    pub fn summary_instructions(&self, seat: Option<&str>, session: &str) -> String {
        let non_empty = |v: &Value| v.as_str().filter(|s| !s.trim().is_empty()).map(str::to_string);
        let shared = live_settings_doc(self.global_dir)
            .and_then(|v| v.get(SUMMARY_INSTRUCTIONS_SETTING).and_then(non_empty))
            .or_else(|| self.settings.get(SUMMARY_INSTRUCTIONS_SETTING).and_then(non_empty));
        fleetd_seats::profiles::summary_instructions(self.settings, self.state_root, self.global_dir, seat, shared.as_deref(), session)
    }
}

fn live_settings_doc(global_dir: &Path) -> Option<Arc<Value>> {
    crate::facts::seat::live_settings_doc(global_dir)
}

/// `_load_optin`: `{seat: options}` from a list of names or an object of per-seat options; {} on any fault.
fn load_optin(global_dir: &Path) -> BTreeMap<String, Value> {
    let Ok(bytes) = fleetd_infra::fs::read_regular(&store_dir(global_dir).join(OPTIN_FILE)) else { return BTreeMap::new() };
    // Entries are kept as written, false/null included (the rule reads them: false opts out); a former name resolves to
    // the seat it became (crate::carryoptin::optin_entries over by_current_name: the current name's own entry wins).
    fleetd_seats::carryoptin::optin_entries(global_dir, &bytes).unwrap_or_default()
}

fn store_dir(global_dir: &Path) -> PathBuf {
    global_dir.join(".state").join("powercompact")
}

fn safe_name(text: &str) -> String {
    text.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '_' | '-') { c } else { '_' }).collect()
}

fn owners_path(global_dir: &Path, session: &str) -> PathBuf {
    store_dir(global_dir).join(format!("{}.owners.json", safe_name(session)))
}

fn manifest_path(global_dir: &Path, session: &str) -> PathBuf {
    store_dir(global_dir).join(format!("{}.manifest.json", safe_name(session)))
}

fn consumed_path(global_dir: &Path, session: &str) -> PathBuf {
    store_dir(global_dir).join(format!("{}.consumed.json", safe_name(session)))
}

/// One fold generation held by the answer carrying it, until that answer settles ([`attach`]'s reservation).
fn reserved_path(global_dir: &Path, session: &str) -> PathBuf {
    store_dir(global_dir).join(format!("{}.reserved.json", safe_name(session)))
}

/// The seat fleet's own carry files bind `session` to (its last publish, else its compaction manifest), for a reader of
/// a prompt list that names no seat.
pub(crate) fn bound_seat(global_dir: &Path, session: &str) -> Option<String> {
    ["heard", "manifest"].iter().find_map(|kind| {
        let bytes = fleetd_infra::fs::read_regular(&store_dir(global_dir).join(format!("{}.{kind}.json", safe_name(session)))).ok()?;
        let doc: Value = serde_json::from_slice(&bytes).ok()?;
        doc.get("seat").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned)
    })
}

/// `_overflow_path`: one fold generation's full verbatim carry.
fn overflow_path(global_dir: &Path, session: &str, epoch: &str, attempt: &str) -> PathBuf {
    let gen = fleetd_infra::crypto::sha256_hex(format!("{epoch}|{attempt}").as_bytes());
    store_dir(global_dir).join(format!("{}.{}.carry.full.txt", safe_name(session), &gen[..12]))
}

const TEXT_FILE_CACHE_CAP: usize = 256;

pub(super) use fleetd_infra::filecache::FileStamp;

struct TextFileMeta {
    stamp: FileStamp,
    sha256: String,
    held: Held,
}

static TEXT_FILE_CACHE: OnceLock<Mutex<Vec<(PathBuf, TextFileMeta)>>> = OnceLock::new();

fn text_file_cache() -> &'static Mutex<Vec<(PathBuf, TextFileMeta)>> {
    TEXT_FILE_CACHE.get_or_init(Default::default)
}

/// What a whole-carry write weighs the file on disk by ([`fallback::write_whole`]).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Held {
    /// The newest owner word's time, 0 when it holds none.
    newest: f64,
    /// It says itself that the seat's earlier sessions are missing from it.
    short: bool,
}

/// A line of a word that only looks like an owner line (a pasted list's "  - [see foo]") carries no time, so it counts for
/// nothing.
fn held_of(bytes: &[u8]) -> Held {
    let text = String::from_utf8_lossy(bytes);
    let stamp = |l: &str| l.strip_prefix("  - [")?.split(']').next()?.split_once(' ').and_then(|(_, ts)| lineage::stamp_epoch(ts));
    let newest = text.lines().take_while(|l| !l.starts_with("Sources: ")).filter(|l| !l.starts_with("  - [reminder=")).filter_map(stamp).fold(0.0, f64::max);
    Held { newest, short: text.starts_with(lineage::SHORT_MARK) }
}

fn text_cache_put(path: PathBuf, meta: TextFileMeta) {
    let mut held = text_file_cache().lock().unwrap_or_else(|e| e.into_inner());
    held.retain(|(p, _)| p != &path);
    while held.len() >= TEXT_FILE_CACHE_CAP {
        held.remove(0);
    }
    held.push((path, meta));
}

fn text_cache_evict(path: &Path) {
    if let Some(c) = TEXT_FILE_CACHE.get() {
        c.lock().unwrap_or_else(|e| e.into_inner()).retain(|(p, _)| p != path);
    }
}

fn cached_held(path: &Path) -> Held {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_file() => m,
        _ => {
            text_cache_evict(path);
            return Default::default();
        }
    };
    let stamp = FileStamp::from_meta(&meta);
    {
        let mut held = text_file_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = held.iter().position(|(p, e)| p == path && e.stamp == stamp) {
            let found = held[pos].1.held;
            if pos + 1 < held.len() {
                let hit = held.remove(pos);
                held.push(hit);
            }
            return found;
        }
    }
    let Ok(bytes) = fleetd_infra::fs::read_regular(path) else {
        text_cache_evict(path);
        return Default::default();
    };
    let found = held_of(&bytes);
    if fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_file() && FileStamp::from_meta(&m) == stamp) {
        let sha256 = fleetd_infra::crypto::sha256_hex(&bytes);
        text_cache_put(path.to_path_buf(), TextFileMeta { stamp, sha256, held: found });
    }
    found
}

pub(super) fn is_cached_regular(path: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        text_cache_evict(path);
        return false;
    };
    if !meta.file_type().is_file() {
        text_cache_evict(path);
        return false;
    }
    let stamp = FileStamp::from_meta(&meta);
    let mut held = text_file_cache().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(pos) = held.iter().position(|(p, e)| p == path && e.stamp == stamp) {
        if pos + 1 < held.len() {
            let hit = held.remove(pos);
            held.push(hit);
        }
        return true;
    }
    false
}

/// Non-blocking heap census readings for powercompact's bounded stat-keyed caches.
pub(crate) fn census() -> Vec<Reading> {
    let text_base = Reading::new(
        "hooks.powercompact.text_meta",
        "powercompact/mod.rs:TEXT_FILE_CACHE",
        "TEXT_FILE_CACHE_CAP (256) stat-keyed text file digests and newest owner-word times",
    )
    .bound(TEXT_FILE_CACHE_CAP);
    let text = match TEXT_FILE_CACHE.get() {
        Some(m) => text_base.read(m, |r, held| {
            let bytes: u64 = held
                .iter()
                .map(|(p, e)| (p.as_os_str().len() + e.sha256.capacity() + 128) as u64)
                .fold(0u64, u64::saturating_add);
            r.entries(held.len()).bytes(bytes)
        }),
        None => text_base.entries(0).bytes(0),
    };
    let mut out = vec![text];
    out.extend(attach::census());
    out.extend(owners::census());
    out.extend(lineage::census());
    out.extend(fallback::census());
    out.extend(delegated::census());
    out.push(skills::census());
    out
}

/// `_write_changed` + `pk.atomic_write`: write unless the file already holds `text`, its folder made first. Lost, never
/// raised: a carry file that cannot be written leaves the answer standing.
fn write_text_checked(path: &Path, text: &str) -> std::io::Result<bool> {
    let digest = fleetd_infra::crypto::sha256_hex(text.as_bytes());
    let mut known_different = false;
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_file() => {
            let stamp = FileStamp::from_meta(&meta);
            let cached_same = {
                let mut held = text_file_cache().lock().unwrap_or_else(|e| e.into_inner());
                if let Some(pos) = held.iter().position(|(p, e)| p == path && e.stamp == stamp) {
                    let same = held[pos].1.sha256 == digest;
                    if pos + 1 < held.len() {
                        let hit = held.remove(pos);
                        held.push(hit);
                    }
                    Some(same)
                } else {
                    None
                }
            };
            match cached_same {
                Some(true) => return Ok(false),
                Some(false) => {
                    known_different = true;
                }
                None => {}
            }
            if !known_different {
                match fleetd_infra::fs::read_regular(path) {
                    Ok(b) => {
                        let file_sha = fleetd_infra::crypto::sha256_hex(&b);
                        let held = held_of(&b);
                        if fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_file() && FileStamp::from_meta(&m) == stamp) {
                            text_cache_put(path.to_path_buf(), TextFileMeta { stamp, sha256: file_sha, held });
                        }
                        if b == text.as_bytes() {
                            return Ok(false);
                        }
                    }
                    Err(_) => {
                        text_cache_evict(path);
                    }
                }
            }
        }
        _ => {
            text_cache_evict(path);
        }
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    replace_atomic(path, text.as_bytes(), ReplaceOptions { mode: 0o600 })
        .map_err(std::io::Error::other)?;
    if let Ok(post) = fs::symlink_metadata(path) {
        if post.file_type().is_file() {
            text_cache_put(
                path.to_path_buf(),
                TextFileMeta {
                    stamp: FileStamp::from_meta(&post),
                    sha256: digest,
                    held: held_of(text.as_bytes()),
                },
            );
        } else {
            text_cache_evict(path);
        }
    }
    Ok(true)
}

fn write_text(path: &Path, text: &str) -> bool {
    write_text_checked(path, text).unwrap_or(false)
}

/// `recovery_for`: one on-demand pointer to the existing cv read, never an implicit read.
pub(crate) fn recovery_line(session: &str) -> String {
    format!("[fleet recovery] Exact predecessor span, only when asked: fleet handoff recover {session}")
}

// `pk.epoch_ts`: one UTC epoch as `%Y-%m-%dT%H:%M:%SZ`, kept in fleetd-infra time.rs.
use fleetd_infra::time::epoch_ts_f64 as epoch_ts;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_session_name_is_never_a_dot_or_a_dot_dot_and_never_leaves_the_store() {
        let base = std::env::temp_dir().join(format!("g5-pc-safename-{}", std::process::id()));
        let store = store_dir(&base);
        for bad in [".", "..", "...", ".hidden", "../x", "a/b", "..\u{2f}.."] {
            let safe = safe_name(bad);
            assert!(safe != "." && safe != "..", "{bad:?}: safe_name is {safe:?}");
            assert!(
                safe.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-')),
                "{bad:?}: safe_name {safe:?} keeps a character outside [A-Za-z0-9_-]"
            );
            assert!(!safe.starts_with('.'), "{bad:?}: safe_name {safe:?} is a hidden name");
            for (what, path) in [
                ("owners", owners_path(&base, bad)),
                ("manifest", manifest_path(&base, bad)),
                ("consumed", consumed_path(&base, bad)),
                ("reserved", reserved_path(&base, bad)),
                ("overflow", overflow_path(&base, bad, "e", "a")),
                ("plugin", store.join(format!("{}.carry.plugin.json", safe_name(bad)))),
                ("fallback", store.join(format!("{}.fallback.carry.full.txt", safe_name(bad)))),
            ] {
                assert_eq!(path.parent(), Some(store.as_path()), "{bad:?} {what}: {path:?} left the store");
                let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                assert!(name != "." && name != ".." && !name.starts_with('.'), "{bad:?} {what}: hidden or dot name {path:?}");
            }
        }
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn one_setting_turns_carry_off_for_every_seat() {
        let dir = std::env::temp_dir().join(format!("g5-pc-offswitch-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(store_dir(&dir)).unwrap();
        fs::write(store_dir(&dir).join(OPTIN_FILE), json!(["seat-a"]).to_string()).unwrap();
        let env: BTreeMap<String, String> = BTreeMap::from([(ENV_ENABLE.to_owned(), "1".to_owned())]);
        let mut off = BTreeMap::new();
        off.insert(ENABLED_SETTING.to_owned(), json!(false));
        assert!(!Knobs::new(&dir, &off).enabled(&env, Some("seat-a")), "off by one setting wins over opt-in and env");
        let on = BTreeMap::new();
        assert!(Knobs::new(&dir, &on).enabled(&BTreeMap::new(), Some("seat-a")), "opt-in still carries");
        assert!(Knobs::new(&dir, &on).enabled(&env, Some("seat-b")), "env still carries");
        assert!(!Knobs::new(&dir, &on).enabled(&BTreeMap::new(), Some("seat-b")), "no opt-in, no env: no carry");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn claude_seat_is_power_compact_by_default_hooks_knobs() {
        let dir = std::env::temp_dir().join(format!("g5-pc-default-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(store_dir(&dir)).unwrap();
        let front = dir.join("fleetd-front");
        fs::create_dir_all(front.join("seats")).unwrap();
        for (seat, harness, family) in [
            ("quill-native", "claude-native", "zeta"),
            ("quill-proxy", "claude-proxy", "eta"),
            ("quill-out", "claude-native", "zeta"),
            ("quill-num", "claude-proxy", "eta"),
            ("quill-vendor", "vendor-cli", "zeta"),
        ] {
            let rec = json!({"seat": seat, "harness": harness, "family": family});
            fleetd_seats::record::put_map(&fleetd_seats::record::Register::new(front.join("seats"), front.join("seats")), seat, &mut rec.as_object().cloned().unwrap()).unwrap();
        }
        let file = json!({"quill-out": false, "quill-num": 16384, "quill-kept": {"max_carry_bytes": 4096}});
        let mut settings = BTreeMap::new();
        settings.insert("powercompact.optin_default_bytes".to_owned(), json!(["zeta=32768", "*=65536"]));
        let env = BTreeMap::new();
        let mut wrong = Vec::new();
        for (label, written) in [("file names others", true), ("file absent", false)] {
            let path = store_dir(&dir).join(OPTIN_FILE);
            if written { fs::write(&path, file.to_string()).unwrap(); } else { let _ = fs::remove_file(&path); }
            let knobs = Knobs::new(&dir, &settings);
            let mut want_on = vec![("quill-native", true), ("quill-proxy", true), ("quill-vendor", false)];
            if written { want_on.extend([("quill-out", false), ("quill-num", true)]); }
            for (seat, want) in want_on {
                let got = knobs.enabled(&env, Some(seat));
                if got != want { wrong.push(format!("{label}: {seat} power-compact {got}, want {want}")); }
            }
            let mut want_bound = vec![("quill-native", 32768), ("quill-proxy", 65536)];
            if written { want_bound.extend([("quill-num", 16384), ("quill-kept", 4096)]); }
            for (seat, want) in want_bound {
                let got = knobs.carry_max_bytes(Some(seat));
                if got != want { wrong.push(format!("{label}: {seat} carry bound {got}, want {want}")); }
            }
        }
        let _ = fs::remove_dir_all(&dir);
        assert!(wrong.is_empty(), "a Claude seat is power-compact by default, the file only overrides: {wrong:#?}");
    }

    #[test]
    fn case_insensitive_override_and_native_family_fallback_in_hooks_knobs() {
        let dir = std::env::temp_dir().join(format!("g5-pc-case-native-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(store_dir(&dir)).unwrap();
        let front = dir.join("fleetd-front");
        fs::create_dir_all(front.join("seats")).unwrap();
        fleetd_seats::record::put_map(&fleetd_seats::record::Register::new(front.join("seats"), front.join("seats")), "quill-case-out", &mut json!({"seat": "quill-case-out", "harness": "claude-native", "family": "zeta"}).as_object().cloned().unwrap()).unwrap();
        fleetd_seats::record::put_map(&fleetd_seats::record::Register::new(front.join("seats"), front.join("seats")), "quill-case-num", &mut json!({"seat": "quill-case-num", "harness": "claude-proxy", "family": "eta"}).as_object().cloned().unwrap()).unwrap();
        fleetd_seats::record::put_map(&fleetd_seats::record::Register::new(front.join("seats"), front.join("seats")), "quill-legacy-native", &mut json!({"seat": "quill-legacy-native", "harness": "claude-native"}).as_object().cloned().unwrap()).unwrap();
        fs::write(store_dir(&dir).join(OPTIN_FILE), json!({"QUILL-CASE-OUT": false, "QUILL-CASE-NUM": 16384}).to_string()).unwrap();
        let mut settings = BTreeMap::new();
        settings.insert("powercompact.optin_default_bytes".to_owned(), json!(["claude=32768", "*=65536"]));
        settings.insert("seats.native_family".to_owned(), json!("claude"));
        let knobs = Knobs::new(&dir, &settings);
        let env = BTreeMap::new();
        let out_enabled = knobs.enabled(&env, Some("quill-case-out"));
        let num_bound = knobs.carry_max_bytes(Some("quill-case-num"));
        let legacy_bound = knobs.carry_max_bytes(Some("quill-legacy-native"));
        let _ = fs::remove_dir_all(&dir);
        assert!(!out_enabled, "case-insensitive false must opt out a Claude seat");
        assert_eq!(num_bound, 16384, "case-insensitive numeric entry must set carry bound");
        assert_eq!(legacy_bound, 32768, "legacy claude-native record without family must inherit seats.native_family");
    }

    #[test]
    fn tail_max_bytes_saturates_huge_token_budgets_without_overflow() {
        let dir = std::env::temp_dir().join(format!("g5-pc-tail-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(store_dir(&dir)).unwrap();
        fs::write(
            store_dir(&dir).join(OPTIN_FILE),
            json!({ "seat-a": { "tail_budget_tokens": i64::MAX } }).to_string(),
        )
        .unwrap();

        let mut settings = BTreeMap::new();
        settings.insert(TAIL_BUDGET_SETTING.to_owned(), json!(i64::MAX));
        let knobs = Knobs::new(&dir, &settings);

        let expected = usize::try_from(i64::MAX).unwrap_or(usize::MAX);
        assert_eq!(knobs.tail_max_bytes(Some("seat-a")), expected);
        assert_eq!(knobs.tail_max_bytes(None), expected);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn live_settings_doc_refuses_symlink_even_after_warm_cache() {
        let base = std::env::temp_dir().join(format!("g5-pc-symlink-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let live = base.join("live");
        let moved = base.join("moved");
        fs::create_dir_all(&live).unwrap();
        let settings = live.join("settings.json");
        fs::write(&settings, json!({ DELEGATED_RESULTS_BYTES_SETTING: 1234 }).to_string()).unwrap();

        // Shift clock past the 2s settle window so the first read populates CACHE with (live/settings.json, stamp).
        let _clk = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(3));
        assert!(live_settings_doc(&live).is_some(), "warm regular settings.json must load");

        // Move the directory aside so the underlying file's (dev, ino, size, mtime, ctime) stay identical,
        // then plant a symlink at live/settings.json -> moved/settings.json.
        fs::rename(&live, &moved).unwrap();
        fs::create_dir_all(&live).unwrap();
        std::os::unix::fs::symlink(moved.join("settings.json"), &settings).unwrap();

        assert!(
            live_settings_doc(&live).is_none(),
            "symlink at settings.json must never hit warm cache or bypass read_regular"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn g2_write_text_checked_zero_reread_when_unchanged_and_picks_up_external_edit() {
        let base = std::env::temp_dir().join(format!("g5-g2-pc-wtc-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let path = base.join("session.fallback.carry.full.txt");
        let text = "  - [id0001 2026-12-14T00:00:00Z] owner line payload ".repeat(14_000) + "\n";
        assert!(text.len() > 700_000);

        assert!(write_text_checked(&path, &text).unwrap());

        // 5 repeat identical calls must read 0 bytes and write 0 bytes.
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for _ in 0..5 {
            assert!(!write_text_checked(&path, &text).unwrap());
        }
        let rest_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert!(rest_rchar < 1024, "unchanged write_text_checked must read 0 file bytes, got {rest_rchar}");

        // External modification (new inode / different length) must be picked up immediately.
        let tmp = base.join("ext.tmp");
        fs::write(&tmp, "externally modified content\n").unwrap();
        fs::rename(&tmp, &path).unwrap();
        assert!(write_text_checked(&path, &text).unwrap());
        assert_eq!(fs::read_to_string(&path).unwrap(), text);

        // Next identical call after rewrite is again 0 bytes read.
        let r1 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        assert!(!write_text_checked(&path, &text).unwrap());
        let after_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r1);
        assert!(after_rchar < 1024, "post-rewrite identical write_text_checked must read 0 file bytes, got {after_rchar}");

        let _ = fs::remove_dir_all(&base);
    }
}
