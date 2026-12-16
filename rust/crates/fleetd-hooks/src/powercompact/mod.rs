//! Power-compaction (duty 6; gen3 fleetd/hooks/powercompact.py, the power-compact arms of compactend.py and of
//! compaction.py `for_hook`/`_fold_carry`, and resumeturn.py `note_precompact`, at gen3 0b45c850). Moved here from the
//! fleetd-seats `carry` declaration (DECISIONS 12-04): it answers PreCompact and SessionStart(compact) and writes the carry
//! the `compaction.carry` fact reads, so it is the hooks duty's.
//!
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
//! 1. PreCompact ([`precompact`], called by the chain's PreCompact enrichment): the steering hint the summarizer reads, from
//!    what is already kept (no transcript read on the answer path), and one `powercompact_precompact` effect. Once the
//!    answer has left ([`settle_precompact`]) that effect writes the resume record SessionStart vouches from
//!    (`<global>/.state/resumeturn.json` `precompact`) and, for a power-compact seat, the generation-bound manifest.
//! 2. SessionStart(compact) ([`fold_carry`], the `compaction.carry` fact): the fold's manifest verified and carried, or the
//!    INCOMPLETE banner; the `powercompact_consume` effect marks it consumed once the answer has left
//!    ([`settle_consume`]), so an unpublished retry never loses the carry, and the `powercompact_score` effect writes the
//!    fold's one terminal score once it reached the seat ([`settle_score`], task/13433).
//!
//! ONE BINDING FOR BOTH STAGES ([`caller_seat`]). A signed caller's capture and fold are both accounted to the seat its
//! key proves, and a caller whose key is enrolled under another session captures and carries nothing; only an unsigned
//! caller's seat is resolved as gen3 resolves it. The stored PreCompact record names its session, and a record of
//! another session vouches for nothing.
//!
//! ONE CARRIER PER GENERATION. The generation a start carries is reserved for that one response (never its logical call:
//! two answers to one client attempt are two holders) under the session's carry lock: an overlapping start is answered
//! without it, and the carrier settles it by its own response token (crate::settle::answered), delivered consuming it,
//! undelivered releasing it to the next start, even where its call's once-only after-work already ran for the other
//! answer. An answer that never settles holds it [`RESERVE_S`]. This is exactly-once delivery as far as the
//! front's settlement knows; a send the front counts delivered that the seat never shows is beyond it.
//!
//! THE STANDING GRANTS CARD (gen3 cf5730477f62, `fleetd_store::grants` — moved there so duty 2's seat carriers render
//! the same bytes) is not a fold file: it is rendered fresh at each
//! SessionStart(compact) from the setting and the owner-words record, so it carries whether or not the seat is
//! power-compact and whatever a tick or an earlier answer published.
//!
//! FLOORS (gen3 behaviour not carried here, each a case of blackbox/06-hooks-rulehost/gap-powercompact-carry-wording.json):
//! the published fold fallback and seed sweep (`publish_carry`, `seed_carries`, `fallback_carry`),
//! relayed owner directives (`record_relayed_directive`), the score's transcript boundary metrics and the incident ledger
//! (FLOORS in [`score`]), the
//! cross-family (codex, pi, devin) owner readers, and compactend's non-power PreCompact hint and handoff nag.

mod attach;
pub(crate) mod delegated;
pub mod fallback;
mod owners;
mod render;
mod score;

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use fleetd_infra::fs::{replace_atomic, ReplaceOptions};
use fleetd_infra::heap::Reading;
use serde_json::Value;

pub use attach::{fold_carry, inline_carry, precompact, release, render_manifest, settle_consume, settle_precompact, FoldCarry, CONSUME, PLUGIN_ROW_FRESH_S, PRECOMPACT, RESERVE_S, RULES_FILE};
pub(crate) use attach::delegated_within;
pub use owners::{capture, distinct, OwnerReader, OwnerWord};
pub use score::{settle_score, FOLD_WAIT, SCORE};
pub use render::{incomplete_banner, not_inline_line, not_inline_variants, older_owner_note, stale_banner, steering_hint, Carry, InlineCarry, KEEP_IN_REPLY};

pub const ENV_ENABLE: &str = "FLEET_POWER_COMPACT";
/// The one setting that turns carry off everywhere (owner 12-16: "undo with one setting"): false wins over the opt-in
/// file and the environment; absent or true leaves them in charge.
pub const ENABLED_SETTING: &str = "powercompact.enabled";
/// `compaction.summary_instructions_text` (gen3 9acf1db6e95a): what the PreCompact answer asks of the summary itself.
pub const SUMMARY_INSTRUCTIONS_SETTING: &str = "compaction.summary_instructions_text";
const OPTIN_FILE: &str = "optin-seats.json";
const INLINE_MAX_BYTES_SETTING: &str = "compaction.powercompact_inline_max_bytes";
const TAIL_WINDOW_SETTING: &str = "compaction.powercompact_tail_s";
const TAIL_BUDGET_SETTING: &str = "compaction.powercompact_tail_tokens";
const TAIL_SCAN_SETTING: &str = "compaction.powercompact_tail_scan_bytes";
const STALE_SCAN_SETTING: &str = "compaction.powercompact_stale_scan_bytes";
/// The stale-manifest bound's setting (gen3 holds it as the literal `DEFAULT_STALE_MANIFEST_S` = 600, powercompact.py:72;
/// gen5's default is the catalog's, 2400 s: a compaction is applied up to 27 minutes after PreCompact).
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
    /// The proved seat of a signed caller, else an unsigned caller's seat as gen3 resolves it (none: a session key).
    Seat(Option<String>),
    /// A signed caller whose key is enrolled under another session than the payload's: neither stage carries for it.
    Mismatch { seat: String },
}

/// [`CallerSeat`] for a call on `session`: a signed caller's proved seat, refused outright when the session its key is
/// enrolled under is not `session` (no ambient or payload seat stands in for a binding that disagrees); an unsigned
/// caller's from `unsigned` (gen3's resolution: the roster, the environment, the session record).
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
    settings: &'a BTreeMap<String, Value>,
    optin: BTreeMap<String, serde_json::Map<String, Value>>,
}

impl<'a> Knobs<'a> {
    pub fn new(global_dir: &'a Path, settings: &'a BTreeMap<String, Value>) -> Self {
        Knobs { global_dir, settings, optin: load_optin(global_dir) }
    }

    /// `powercompact.enabled(seat)`: `FLEET_POWER_COMPACT=1` in the caller's environment, or the seat in the opt-in file,
    /// and never when `powercompact.enabled` is set false: that one setting is the undo (owner 12-16).
    pub fn enabled(&self, environ: &BTreeMap<String, String>, seat: Option<&str>) -> bool {
        if self.settings.get(ENABLED_SETTING).and_then(Value::as_bool) == Some(false) { return false; }
        environ.get(ENV_ENABLE).map(String::as_str) == Some("1")
            || seat.map(str::trim).filter(|s| !s.is_empty()).is_some_and(|s| self.optin.contains_key(s))
    }

    /// `optin_seats`: the seats the opt-in file names.
    fn optin_seats(&self) -> impl Iterator<Item = &String> {
        self.optin.keys()
    }

    /// A per-seat integer option (never a bool).
    fn seat_int(&self, seat: Option<&str>, key: &str) -> Option<i64> {
        let seat = seat.map(str::trim).filter(|s| !s.is_empty())?;
        self.optin.get(seat)?.get(key).filter(|v| !v.is_boolean()).and_then(Value::as_i64)
    }

    fn setting_int(&self, key: &str) -> Option<i64> {
        self.settings.get(key).filter(|v| !v.is_boolean()).and_then(Value::as_i64)
    }

    pub(crate) fn inline_max_bytes(&self, seat: Option<&str>) -> usize {
        self.seat_int(seat, "inline_max_bytes")
            .filter(|v| *v >= 0)
            .or_else(|| self.setting_int(INLINE_MAX_BYTES_SETTING).filter(|v| *v >= 0))
            .map_or(DEFAULT_INLINE_MAX_BYTES, |v| v as usize)
    }

    fn carry_max_bytes(&self, seat: Option<&str>) -> usize {
        self.seat_int(seat, "max_carry_bytes").filter(|v| *v > 0).map_or(DEFAULT_CARRY_MAX_BYTES, |v| v as usize)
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
        self.setting_int(TAIL_BUDGET_SETTING)
            .filter(|v| *v >= 0)
            .map_or(DEFAULT_TAIL_MAX_BYTES, |t| {
                usize::try_from(t.saturating_mul(BYTES_PER_TOKEN)).unwrap_or(usize::MAX)
            })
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

    /// `compaction.selfcheck_frame_text` read live per answer (gen3 63b63fe91361): live `settings.json` overrides the
    /// boot-time snapshot so a changed setting updates the very next answer on the same HooksDuty.
    fn selfcheck_frame_text(&self) -> Option<String> {
        let live = live_settings_doc(self.global_dir)
            .and_then(|v| v.get("compaction.selfcheck_frame_text").and_then(Value::as_str).map(str::to_string));
        live.or_else(|| self.settings.get("compaction.selfcheck_frame_text").and_then(Value::as_str).map(str::to_string))
    }

    /// `compaction.summary_instructions_text` read live per answer (gen3 9acf1db6e95a): live `settings.json` overrides
    /// the boot-time snapshot, falling back to the shipped catalog default when blank or absent, with `{session}` filled
    /// by `session` (or `"SESSION"` when empty).
    pub fn summary_instructions(&self, session: &str) -> String {
        let non_empty = |v: &Value| v.as_str().filter(|s| !s.trim().is_empty()).map(str::to_string);
        let raw = live_settings_doc(self.global_dir)
            .and_then(|v| v.get(SUMMARY_INSTRUCTIONS_SETTING).and_then(non_empty))
            .or_else(|| self.settings.get(SUMMARY_INSTRUCTIONS_SETTING).and_then(non_empty))
            .or_else(|| crate::facts::catalog_default(SUMMARY_INSTRUCTIONS_SETTING).and_then(non_empty))
            .unwrap_or_default();
        raw.trim().replace("{session}", if session.is_empty() { "SESSION" } else { session })
    }
}

fn live_settings_doc(global_dir: &Path) -> Option<Arc<Value>> {
    crate::facts::seat::live_settings_doc(global_dir)
}

/// `_load_optin`: `{seat: options}` from a list of names or an object of per-seat options; {} on any fault.
fn load_optin(global_dir: &Path) -> BTreeMap<String, serde_json::Map<String, Value>> {
    let Ok(bytes) = fleetd_infra::fs::read_regular(&store_dir(global_dir).join(OPTIN_FILE)) else { return BTreeMap::new() };
    match fleetd_infra::json::decode::<Value>(&bytes) {
        Ok(Value::Array(items)) => {
            items.iter().filter_map(Value::as_str).filter(|s| !s.trim().is_empty()).map(|s| (s.to_string(), Default::default())).collect()
        }
        Ok(Value::Object(map)) => map
            .into_iter()
            .filter(|(k, v)| !k.trim().is_empty() && !matches!(v, Value::Bool(false) | Value::Null))
            .map(|(k, v)| (k, if let Value::Object(m) = v { m } else { Default::default() }))
            .collect(),
        _ => BTreeMap::new(),
    }
}

fn store_dir(global_dir: &Path) -> PathBuf {
    global_dir.join(".state").join("powercompact")
}

fn safe_name(text: &str) -> String {
    text.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') { c } else { '_' }).collect()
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

/// `_overflow_path`: one fold generation's full verbatim carry.
fn overflow_path(global_dir: &Path, session: &str, epoch: &str, attempt: &str) -> PathBuf {
    let gen = fleetd_infra::crypto::sha256_hex(format!("{epoch}|{attempt}").as_bytes());
    store_dir(global_dir).join(format!("{}.{}.carry.full.txt", safe_name(session), &gen[..12]))
}

const TEXT_FILE_CACHE_CAP: usize = 64;

pub(super) type FileStamp = (u64, u64, u64, i128, i128, u32);

pub(super) fn file_stamp(meta: &fs::Metadata) -> FileStamp {
    let mtime_ns = i128::from(meta.mtime()) * 1_000_000_000 + i128::from(meta.mtime_nsec());
    let ctime_ns = i128::from(meta.ctime()) * 1_000_000_000 + i128::from(meta.ctime_nsec());
    (meta.dev(), meta.ino(), meta.len(), mtime_ns, ctime_ns, meta.mode())
}

struct TextFileMeta {
    stamp: FileStamp,
    sha256: String,
    owner_lines: usize,
}

static TEXT_FILE_CACHE: OnceLock<Mutex<Vec<(PathBuf, TextFileMeta)>>> = OnceLock::new();

fn text_file_cache() -> &'static Mutex<Vec<(PathBuf, TextFileMeta)>> {
    TEXT_FILE_CACHE.get_or_init(Default::default)
}

fn count_owner_lines(bytes: &[u8]) -> usize {
    String::from_utf8_lossy(bytes)
        .lines()
        .filter(|l| l.starts_with("  - [") && !l.starts_with("  - [reminder="))
        .count()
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

pub(super) fn cached_owner_lines(path: &Path) -> usize {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_file() => m,
        _ => {
            text_cache_evict(path);
            return 0;
        }
    };
    let stamp = file_stamp(&meta);
    {
        let mut held = text_file_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = held.iter().position(|(p, e)| p == path && e.stamp == stamp) {
            let lines = held[pos].1.owner_lines;
            if pos + 1 < held.len() {
                let hit = held.remove(pos);
                held.push(hit);
            }
            return lines;
        }
    }
    let Ok(bytes) = fleetd_infra::fs::read_regular(path) else {
        text_cache_evict(path);
        return 0;
    };
    let lines = count_owner_lines(&bytes);
    if fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_file() && file_stamp(&m) == stamp) {
        let sha256 = fleetd_infra::crypto::sha256_hex(&bytes);
        text_cache_put(path.to_path_buf(), TextFileMeta { stamp, sha256, owner_lines: lines });
    }
    lines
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
    let stamp = file_stamp(&meta);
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
        "TEXT_FILE_CACHE_CAP (64) stat-keyed text file digests and owner-line counts",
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
    out.extend(owners::census());
    out.extend(fallback::census());
    out
}

/// `_write_changed` + `pk.atomic_write`: write unless the file already holds `text`, its folder made first. Lost, never
/// raised: a carry file that cannot be written leaves the answer standing.
fn write_text_checked(path: &Path, text: &str) -> std::io::Result<bool> {
    let digest = fleetd_infra::crypto::sha256_hex(text.as_bytes());
    let mut known_different = false;
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_file() => {
            let stamp = file_stamp(&meta);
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
                        let lines = count_owner_lines(&b);
                        if fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_file() && file_stamp(&m) == stamp) {
                            text_cache_put(path.to_path_buf(), TextFileMeta { stamp, sha256: file_sha, owner_lines: lines });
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
                    stamp: file_stamp(&post),
                    sha256: digest,
                    owner_lines: count_owner_lines(text.as_bytes()),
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

    /// 0.1.1 (owner 12-16: undo with one setting): `powercompact.enabled=false` turns carry off for every seat, even
    /// one the opt-in file names and one whose environment says on; absent or true keeps the opt-in and env behaviour.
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
