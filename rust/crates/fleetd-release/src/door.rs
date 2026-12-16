//! Release door (`scripts/deploy.py` Gen5 Rust port):
//! - Immutable artifact mint, seal (`chmod a-w`), contained symlinks, and verification
//! - Atomic `current`/`front`/`bin` symlink flip under the estate flock (gen3's, on `<root>/releases`)
//! - Crash-safe `journal.jsonl` (`flip-intent` -> `flip-orphaned` or `recovered:true`,
//!   `restart-pending`, `units-removing`, `restart-complete`)
//! - Same-channel `rollback` with `--expected-front`, `promote`, `hotfix`, `pin`/`unpin`, `hold`
//! - 7-rule fail-closed `gc` with hub same-fs trash + `gc-moves.jsonl` written BEFORE move
//! - `start-rehearsal`, `front-swap`, `drain-calls`, and `node-release` (`pull`/`resident`/`collect`).

pub use crate::gc_holds::{gc_auto_apply_enabled, gen5_estate_root};

use crate::{
    append_jsonl_line, atomic_write_file, units, validate_sha, CommandOutput,
    DoorCommand, ReleaseError, ReleaseSettings,
};
use fleetd_infra::crypto::{ed25519_sign, ed25519_verify, hex_decode_lower, hex_encode, sha256_hex, Sha256Running};
use fleetd_infra::fs::read_regular;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

/// All configurable limits, paths, modes, and policies for the release door.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoorSettings {
    pub manifest_schema: String,
    pub manifest_filename: String,
    pub journal_filename: String,
    pub gc_moves_filename: String,
    pub ledger_filename: String,
    pub pins_filename: String,
    pub holds_filename: String,
    pub releases_dir: String,
    pub staging_releases_dir: String,
    pub trash_dir: String,
    pub current_link: String,
    pub front_link: String,
    pub bin_link: String,
    pub staging_suffix: String,
    pub seat_socket_rel: String,
    pub write_bits_mask: u32,
    pub gc_keep_recent_count: usize,
    pub gc_grace_age_secs: u64,
    pub gc_node_trash_reap_secs: u64,
    /// How long a release the hub's gc moved onto its trash shelf stays before the next pass may delete it (gen3
    /// `door.gc_trash_hold_h`, 24 h): the window in which a hand rollback can still rename it back.
    #[serde(default = "DoorSettings::default_gc_hub_trash_hold_secs")]
    pub gc_hub_trash_hold_secs: u64,
    pub start_rehearsal_timeout_secs: u64,
    pub front_swap_budget_ms: u64,
    pub drain_calls_timeout_secs: u64,
    pub node_state_filename: String,
    /// Where a seat's pins live in the judge's shape: `<estate>/pins/<seat> -> ../releases/<sha>`.
    pub pins_dir: String,
    /// The judge's second pin directory, `<estate>/seats/<seat> -> ../releases/<sha>`.
    pub seats_dir: String,
    /// The pair a seat is pinned to, `<estate>/front-seats/<seat> -> ../releases/<sha>`.
    pub front_pins_dir: String,
    /// How long a door verb waits for the contended estate lock before `LockBusy`. gen3 waits without bound
    /// (`fcntl.flock(lock, LOCK_EX)`, deploy.py:2157); the bound here is the longest one door pass may hold it.
    pub lock_timeout_ms: u64,
    /// The interval between lock attempts.
    pub lock_poll_ms: u64,
    /// The prefixes a mint stage directory is named with under a channel's releases dir: this crate writes `.mint-*`,
    /// the judge writes `.staging-*` (deploy.py:8730). A crash leaves one behind; a collect reaps both shapes.
    pub mint_stage_prefixes: Vec<String>,
    /// The length of a release directory name: exactly this many lowercase hex digits.
    pub release_sha_hex_len: usize,
    /// The name the judge gives a trash entry: `<name>.<time_ns>`, so the stamp is the digits after the last '.'.
    pub trash_stamp_digits_min: usize,
    /// The trash stamp's upper digit bound (nanoseconds of a current epoch).
    pub trash_stamp_digits_max: usize,
    // --- Pre-flip gate execution (gen3 `scripts/deploy.py` `_seat_lines`/`_candidate_lines`/`_start_rehearsal`) ---
    /// Seconds each candidate gate program may run before the gate refuses, `rc timed-out` (gen3
    /// `deploy.render_timeout_s`, `fleetd/defaults.d/door.json`, default 450).
    pub render_timeout_secs: u64,
    /// The user's systemd unit directory the line gates write into (gen3 `_unit_dir`, default `~/.config/systemd/user`,
    /// overridden by `$FLEET_USER_UNIT_DIR`).
    pub unit_dir: String,
    /// The candidate's seat-lines program, relative to the release root (gen3 `SEAT_LINES`, `fleetd/seatlines.py`).
    pub gate_seatlines_rel: String,
    /// The candidate's slice-limits program, relative to the release root (gen3 `SLICE_LINES`, `fleetd/slicelimits.py`).
    pub gate_slicelimits_rel: String,
    /// The candidate's rollup-line program, relative to the release root (gen3 `ROLLUP_LINE`, `fleetd/rollupline.py`).
    pub gate_rollupline_rel: String,
    /// The candidate's service-tier program, relative to the release root (gen3 `SERVICE_TIER`,
    /// `fleetd/servicetier.py`).
    pub gate_servicetier_rel: String,
    /// The start-rehearsal program, relative to the door's own tree (gen3 `START_REHEARSAL`,
    /// `scripts/start_rehearsal.py`).
    pub gate_start_rehearsal_rel: String,
    /// The gate programs' interpreter (gen3 `sys.executable`, `-I`). Empty means the script's own shebang / OS default.
    pub gate_interpreter: String,
    /// gen3 `_fab_global()`: the fab settings file the line scripts read (`$FAB_HOME/_global/settings.json`,
    /// else `~/.fab/_global/settings.json`). Empty means it is derived from the home directory at run time.
    pub fab_settings_path: String,
    /// gen3 `_fleet_global()`: the fleet settings file the rollup/servicetier scripts read
    /// (`$FLEET_HOME/_global/settings.json`, else `~/.fleet/_global/settings.json`). Empty means derived at run time.
    pub fleet_settings_path: String,
    /// The front's store file under the state root the rehearsal copies (gen3 `FRONT_STORE`, `state.sqlite3`).
    pub front_store_filename: String,
    /// In-flight hub work snapshot checked before a forward release flip (`in-flight.json`).
    #[serde(default = "DoorSettings::default_in_flight_filename")]
    pub in_flight_filename: String,
    /// Optional estate scope slug for deriving scoped release unit names (`None` = unscoped prod).
    #[serde(default)]
    pub estate_scope: Option<String>,
    /// The seat register a `seat-pin` reads to refuse an unknown seat, under the fleet global dir: the front's own
    /// records, `<global>/fleetd-front/seats/<seat>.json` (fleetd-seats record.rs `Register::own_path`).
    #[serde(default = "DoorSettings::default_seat_register_dir")]
    pub seat_register_dir: String,
    /// What the hook execs through a seat's pin, relative to the pin's target: every seat's settings.json hook runs
    /// `front-seats/$FLEET_CHAT_NAME/bin/fleetc hook ...` once the link exists, with no fallback, so a pin is written
    /// only onto a target that holds it.
    #[serde(default = "DoorSettings::default_seat_pin_client_rel")]
    pub seat_pin_client_rel: String,
}

impl DoorSettings {
    pub const DEFAULT_MANIFEST_SCHEMA: &'static str = "fleet-artifact-content-v1";
    pub const DEFAULT_MANIFEST_FILENAME: &'static str = "artifact-manifest.json";
    pub const DEFAULT_JOURNAL_FILENAME: &'static str = "journal.jsonl";
    pub const DEFAULT_GC_MOVES_FILENAME: &'static str = "gc-moves.jsonl";
    pub const DEFAULT_LEDGER_FILENAME: &'static str = "ledger.jsonl";
    pub const DEFAULT_PINS_FILENAME: &'static str = "pins.json";
    pub const DEFAULT_HOLDS_FILENAME: &'static str = "holds.json";
    pub const DEFAULT_RELEASES_DIR: &'static str = "releases";
    pub const DEFAULT_STAGING_RELEASES_DIR: &'static str = "releases-staging";
    pub const DEFAULT_TRASH_DIR: &'static str = "trash";
    pub const DEFAULT_CURRENT_LINK: &'static str = "current";
    pub const DEFAULT_FRONT_LINK: &'static str = "front";
    pub const DEFAULT_BIN_LINK: &'static str = "bin";
    pub const DEFAULT_STAGING_SUFFIX: &'static str = "-staging";
    pub const DEFAULT_SEAT_SOCKET_REL: &'static str = "run/fleetd-seat.sock";
    pub const DEFAULT_WRITE_BITS_MASK: u32 = 0o222;
    pub const DEFAULT_GC_KEEP_RECENT_COUNT: usize = 3;
    pub const DEFAULT_GC_GRACE_AGE_SECS: u64 = 3600;
    pub const DEFAULT_GC_NODE_TRASH_REAP_SECS: u64 = 6 * 3600;
    pub const DEFAULT_GC_HUB_TRASH_HOLD_SECS: u64 = 24 * 3600;
    /// Gen3 `deploy.start_rehearsal_timeout_s` (`fleetd/defaults.d/door.json`).
    pub const DEFAULT_START_REHEARSAL_TIMEOUT_SECS: u64 = 120;
    pub const DEFAULT_FRONT_SWAP_BUDGET_MS: u64 = 5000;
    pub const DEFAULT_DRAIN_CALLS_TIMEOUT_SECS: u64 = 60;
    pub const DEFAULT_NODE_STATE_FILENAME: &'static str = "node-release.json";
    pub const DEFAULT_PINS_DIR: &'static str = "pins";
    pub const DEFAULT_SEATS_DIR: &'static str = "seats";
    pub const DEFAULT_FRONT_PINS_DIR: &'static str = "front-seats";
    /// gen3 blocks on the estate flock without a bound (deploy.py:2157). The longest a holder legitimately keeps it is
    /// one release follow pass, `releasefollow.timeout_s` = 7200 (gen3 fleetd/defaults.d/fab-release.json), so a waiter
    /// gives up only after a holder that long would have finished.
    pub const DEFAULT_LOCK_TIMEOUT_MS: u64 = 7_200_000;
    pub const DEFAULT_LOCK_POLL_MS: u64 = 25;
    pub const DEFAULT_MINT_STAGE_PREFIXES: &'static [&'static str] = &[".staging-", ".mint-"];
    pub const DEFAULT_RELEASE_SHA_HEX_LEN: usize = 40;
    pub const DEFAULT_TRASH_STAMP_DIGITS_MIN: usize = 10;
    pub const DEFAULT_TRASH_STAMP_DIGITS_MAX: usize = 20;
    /// Gen3 `deploy.render_timeout_s` (`fleetd/defaults.d/door.json`, default 450).
    pub const DEFAULT_RENDER_TIMEOUT_SECS: u64 = 450;
    /// Gen3 `DEFAULT_UNIT_DIR` (`scripts/deploy.py:4191`), `$FLEET_USER_UNIT_DIR` overrides.
    pub const DEFAULT_UNIT_DIR: &'static str = "~/.config/systemd/user";
    pub const DEFAULT_GATE_SEATLINES_REL: &'static str = "fleetd/seatlines.py";
    pub const DEFAULT_GATE_SLICELIMITS_REL: &'static str = "fleetd/slicelimits.py";
    pub const DEFAULT_GATE_ROLLUPLINE_REL: &'static str = "fleetd/rollupline.py";
    pub const DEFAULT_GATE_SERVICETIER_REL: &'static str = "fleetd/servicetier.py";
    pub const DEFAULT_GATE_START_REHEARSAL_REL: &'static str = "scripts/start_rehearsal.py";
    pub const DEFAULT_FRONT_STORE_FILENAME: &'static str = "state.sqlite3";
    pub const DEFAULT_IN_FLIGHT_FILENAME: &'static str = "in-flight.json";
    pub const DEFAULT_SEAT_REGISTER_DIR: &'static str = "fleetd-front/seats";
    pub const DEFAULT_SEAT_PIN_CLIENT_REL: &'static str = "bin/fleetc";

    fn default_gc_hub_trash_hold_secs() -> u64 {
        Self::DEFAULT_GC_HUB_TRASH_HOLD_SECS
    }

    fn default_in_flight_filename() -> String {
        Self::DEFAULT_IN_FLIGHT_FILENAME.to_owned()
    }

    fn default_seat_register_dir() -> String {
        Self::DEFAULT_SEAT_REGISTER_DIR.to_owned()
    }

    fn default_seat_pin_client_rel() -> String {
        Self::DEFAULT_SEAT_PIN_CLIENT_REL.to_owned()
    }
}

impl Default for DoorSettings {
    fn default() -> Self {
        Self {
            manifest_schema: Self::DEFAULT_MANIFEST_SCHEMA.to_owned(),
            manifest_filename: Self::DEFAULT_MANIFEST_FILENAME.to_owned(),
            journal_filename: Self::DEFAULT_JOURNAL_FILENAME.to_owned(),
            gc_moves_filename: Self::DEFAULT_GC_MOVES_FILENAME.to_owned(),
            ledger_filename: Self::DEFAULT_LEDGER_FILENAME.to_owned(),
            pins_filename: Self::DEFAULT_PINS_FILENAME.to_owned(),
            holds_filename: Self::DEFAULT_HOLDS_FILENAME.to_owned(),
            releases_dir: Self::DEFAULT_RELEASES_DIR.to_owned(),
            staging_releases_dir: Self::DEFAULT_STAGING_RELEASES_DIR.to_owned(),
            trash_dir: Self::DEFAULT_TRASH_DIR.to_owned(),
            current_link: Self::DEFAULT_CURRENT_LINK.to_owned(),
            front_link: Self::DEFAULT_FRONT_LINK.to_owned(),
            bin_link: Self::DEFAULT_BIN_LINK.to_owned(),
            staging_suffix: Self::DEFAULT_STAGING_SUFFIX.to_owned(),
            seat_socket_rel: Self::DEFAULT_SEAT_SOCKET_REL.to_owned(),
            write_bits_mask: Self::DEFAULT_WRITE_BITS_MASK,
            gc_keep_recent_count: Self::DEFAULT_GC_KEEP_RECENT_COUNT,
            gc_grace_age_secs: Self::DEFAULT_GC_GRACE_AGE_SECS,
            gc_node_trash_reap_secs: Self::DEFAULT_GC_NODE_TRASH_REAP_SECS,
            gc_hub_trash_hold_secs: Self::DEFAULT_GC_HUB_TRASH_HOLD_SECS,
            start_rehearsal_timeout_secs: Self::DEFAULT_START_REHEARSAL_TIMEOUT_SECS,
            front_swap_budget_ms: Self::DEFAULT_FRONT_SWAP_BUDGET_MS,
            drain_calls_timeout_secs: Self::DEFAULT_DRAIN_CALLS_TIMEOUT_SECS,
            node_state_filename: Self::DEFAULT_NODE_STATE_FILENAME.to_owned(),
            pins_dir: Self::DEFAULT_PINS_DIR.to_owned(),
            seats_dir: Self::DEFAULT_SEATS_DIR.to_owned(),
            front_pins_dir: Self::DEFAULT_FRONT_PINS_DIR.to_owned(),
            lock_timeout_ms: Self::DEFAULT_LOCK_TIMEOUT_MS,
            lock_poll_ms: Self::DEFAULT_LOCK_POLL_MS,
            mint_stage_prefixes: Self::DEFAULT_MINT_STAGE_PREFIXES
                .iter()
                .map(|p| (*p).to_owned())
                .collect(),
            release_sha_hex_len: Self::DEFAULT_RELEASE_SHA_HEX_LEN,
            trash_stamp_digits_min: Self::DEFAULT_TRASH_STAMP_DIGITS_MIN,
            trash_stamp_digits_max: Self::DEFAULT_TRASH_STAMP_DIGITS_MAX,
            render_timeout_secs: Self::DEFAULT_RENDER_TIMEOUT_SECS,
            unit_dir: Self::DEFAULT_UNIT_DIR.to_owned(),
            gate_seatlines_rel: Self::DEFAULT_GATE_SEATLINES_REL.to_owned(),
            gate_slicelimits_rel: Self::DEFAULT_GATE_SLICELIMITS_REL.to_owned(),
            gate_rollupline_rel: Self::DEFAULT_GATE_ROLLUPLINE_REL.to_owned(),
            gate_servicetier_rel: Self::DEFAULT_GATE_SERVICETIER_REL.to_owned(),
            gate_start_rehearsal_rel: Self::DEFAULT_GATE_START_REHEARSAL_REL.to_owned(),
            gate_interpreter: String::new(),
            fab_settings_path: String::new(),
            fleet_settings_path: String::new(),
            front_store_filename: Self::DEFAULT_FRONT_STORE_FILENAME.to_owned(),
            in_flight_filename: Self::DEFAULT_IN_FLIGHT_FILENAME.to_owned(),
            estate_scope: None,
            seat_register_dir: Self::DEFAULT_SEAT_REGISTER_DIR.to_owned(),
            seat_pin_client_rel: Self::DEFAULT_SEAT_PIN_CLIENT_REL.to_owned(),
        }
    }
}

/// Isolated release channel.
///
/// The judge writes `"production"` for prod (`scripts/deploy.py:286` `CHANNELS = ("production", "staging")`), so the
/// wire names are the judge's: a journal row or manifest carrying `"production"` parses, and so does this crate's own
/// older `"prod"`. `as_str` emits the judge's word so every row this crate appends is a row the judge reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Channel {
    #[serde(rename = "production", alias = "prod")]
    Prod,
    Staging,
}

impl Channel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Prod => "production",
            Self::Staging => "staging",
        }
    }

    pub fn releases_root(self, estate_root: &Path, settings: &DoorSettings) -> PathBuf {
        match self {
            Self::Prod => estate_root.join(&settings.releases_dir),
            Self::Staging => estate_root.join(&settings.staging_releases_dir),
        }
    }

    pub fn current_link(self, estate_root: &Path, settings: &DoorSettings) -> PathBuf {
        match self {
            Self::Prod => estate_root.join(&settings.current_link),
            Self::Staging => {
                estate_root.join(format!("{}{}", settings.current_link, settings.staging_suffix))
            }
        }
    }

    pub fn front_link(self, estate_root: &Path, settings: &DoorSettings) -> PathBuf {
        match self {
            Self::Prod => estate_root.join(&settings.front_link),
            Self::Staging => {
                estate_root.join(format!("{}{}", settings.front_link, settings.staging_suffix))
            }
        }
    }

    pub fn bin_link(self, estate_root: &Path, settings: &DoorSettings) -> PathBuf {
        match self {
            Self::Prod => estate_root.join(&settings.bin_link),
            Self::Staging => {
                estate_root.join(format!("{}{}", settings.bin_link, settings.staging_suffix))
            }
        }
    }

    /// Relative symlink target from `estate_root` to a release (`releases/<sha>` or `releases-staging/<sha>`).
    pub(crate) fn relative_release_target(self, sha: &str, settings: &DoorSettings) -> PathBuf {
        Path::new(match self { Self::Prod => &settings.releases_dir, Self::Staging => &settings.staging_releases_dir }).join(sha)
    }
}

// ---------------------------------------------------------------------------
// Estate lock
// ---------------------------------------------------------------------------
//
// The judge serializes every estate mutation with one `fcntl.flock` on the RELEASES DIRECTORY itself, held for the whole
// verb (`scripts/deploy.py:2147-2158` `_estate_lock`: "One flock serializes every mutation of the estate (deploy,
// rollback, pin, unpin, gc). Held on the releases directory"). gen5 is exported into an estate gen3 has been writing, so
// this guard takes that same flock on that same inode through the fleet's shared primitive
// (`fleetd_infra::fs::LockGuard::dir_until`): the two doors exclude each other, and the kernel drops it when a holder
// dies, so no file a crashed process left can wedge the door.

struct EstateLockGuard {
    // Held only to keep the locked directory descriptor open: dropping it releases the flock.
    _guard: fleetd_infra::fs::LockGuard,
}

impl EstateLockGuard {
    fn acquire(estate_root: &Path, settings: &DoorSettings) -> Result<Self, ReleaseError> {
        // gen3 locks `<root>/releases` for every channel (deploy.py:2151), creating it first.
        let releases = estate_root.join(&settings.releases_dir);
        fs::create_dir_all(&releases)?;
        let deadline = std::time::Instant::now()
            .checked_add(std::time::Duration::from_millis(settings.lock_timeout_ms))
            .ok_or_else(|| {
                ReleaseError::Usage(format!("lock_timeout_ms {} overflows the clock", settings.lock_timeout_ms))
            })?;
        let poll = std::time::Duration::from_millis(settings.lock_poll_ms);
        match fleetd_infra::fs::LockGuard::dir_until(&releases, deadline, poll) {
            Ok(guard) => Ok(Self { _guard: guard }),
            Err(err) if err.kind() == std::io::ErrorKind::TimedOut => Err(ReleaseError::LockBusy(format!(
                "estate lock on {} still held after {} ms",
                releases.display(),
                settings.lock_timeout_ms
            ))),
            Err(err) => Err(ReleaseError::Io(err)),
        }
    }
}

// ---------------------------------------------------------------------------
// Artifact mint, seal (`chmod a-w`), contained symlinks, verify
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EntryKind {
    File,
    Symlink,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DigestRecord {
    pub kind: EntryKind,
    pub sha256: String,
    pub size: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ArtifactManifest {
    pub schema: String,
    pub sha: String,
    pub channel: Channel,
    pub minted_at: u64,
    pub sealed: bool,
    pub record_digests: BTreeMap<String, DigestRecord>,
    pub tree_digest: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signature_hex: Option<String>,
    #[serde(default, flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifyReport {
    pub sha: String,
    pub channel: Channel,
    pub file_count: usize,
    pub tree_digest: String,
    pub signature_verified: bool,
}

/// Check that a symlink located at `rel_link_path` with target `target` stays strictly
/// contained within the release root (never absolute, never traverses above root).
pub fn ensure_contained_symlink(rel_link_path: &Path, target: &Path) -> Result<(), ReleaseError> {
    let esc = || ReleaseError::SymlinkEscape { path: rel_link_path.display().to_string(), target: target.display().to_string() };
    if target.is_absolute() { return Err(esc()); }
    let mut stack: Vec<String> = rel_link_path.parent().into_iter().flat_map(Path::components)
        .filter_map(|c| match c { Component::Normal(s) => Some(s.to_string_lossy().into_owned()), _ => None }).collect();
    for comp in target.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(seg) => stack.push(seg.to_string_lossy().into_owned()),
            Component::ParentDir => if stack.pop().is_none() { return Err(esc()); },
            Component::RootDir | Component::Prefix(_) => return Err(esc()),
        }
    }
    Ok(())
}

fn compute_tree_digest(records: &BTreeMap<String, DigestRecord>) -> String {
    let mut canonical = String::new();
    for (rel, rec) in records {
        let kind_str = match rec.kind { EntryKind::File => "file", EntryKind::Symlink => "symlink" };
        canonical.push_str(&format!("{rel}\t{kind_str}\t{}\n", rec.sha256));
    }
    sha256_hex(canonical.as_bytes())
}

fn walk_sorted_rel_paths(
    root: &Path,
    cur: &Path,
    skip_name: Option<&str>,
    out: &mut Vec<PathBuf>,
) -> Result<(), ReleaseError> {
    let mut entries: Vec<PathBuf> = fs::read_dir(cur)?
        .filter_map(|e| e.ok().map(|de| de.path()))
        .collect();
    entries.sort();
    for path in entries {
        let rel = path
            .strip_prefix(root)
            .map_err(|e| ReleaseError::Usage(e.to_string()))?
            .to_path_buf();
        if rel.components().count() == 1 {
            let name = rel.file_name().and_then(|n| n.to_str());
            if name == Some(".git") || (skip_name.is_some() && name == skip_name) {
                continue;
            }
        }
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_dir() {
            walk_sorted_rel_paths(root, &path, skip_name, out)?;
        } else {
            out.push(rel);
        }
    }
    Ok(())
}

fn strip_write_bits_recursive(dir: &Path, write_mask: u32) -> Result<(), ReleaseError> {
    let mut dirs = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(cur) = stack.pop() {
        dirs.push(cur.clone());
        for entry in fs::read_dir(&cur)? {
            let entry = entry?;
            let path = entry.path();
            let meta = fs::symlink_metadata(&path)?;
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.file_type().is_dir() {
                stack.push(path);
            } else {
                let mode = meta.permissions().mode() & !write_mask;
                fs::set_permissions(&path, fs::Permissions::from_mode(mode))?;
            }
        }
    }
    // Seal directories bottom-up so children are sealed before parent becomes read-only.
    for d in dirs.into_iter().rev() {
        let meta = fs::symlink_metadata(&d)?;
        let mode = meta.permissions().mode() & !write_mask;
        fs::set_permissions(&d, fs::Permissions::from_mode(mode))?;
    }
    Ok(())
}

/// Restore owner write bits recursively so GC or cleanup can remove a sealed release tree.
pub fn unseal_tree_for_removal(dir: &Path) -> Result<(), ReleaseError> {
    if !dir.exists() {
        return Ok(());
    }
    let meta = fs::symlink_metadata(dir)?;
    if meta.file_type().is_dir() {
        let mode = meta.permissions().mode() | 0o700;
        fs::set_permissions(dir, fs::Permissions::from_mode(mode))?;
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            let emeta = fs::symlink_metadata(&path)?;
            if emeta.file_type().is_symlink() {
                continue;
            }
            if emeta.file_type().is_dir() {
                unseal_tree_for_removal(&path)?;
            } else {
                let fmode = emeta.permissions().mode() | 0o200;
                fs::set_permissions(&path, fs::Permissions::from_mode(fmode))?;
            }
        }
    }
    Ok(())
}

/// Mint, digest, optionally Ed25519-sign, seal (`chmod a-w`), and atomically place a release artifact.
///
/// A mint mutates the estate (it writes a release and a stage directory under it), so it takes the estate lock. A caller
/// that already holds the lock uses `mint_and_seal_locked`; calling this under the lock would contend with itself.
pub fn mint_and_seal(
    estate_root: &Path,
    source_dir: &Path,
    sha: &str,
    channel: Channel,
    signing_seed: Option<&[u8; 32]>,
    settings: &ReleaseSettings,
    now_secs: u64,
) -> Result<(PathBuf, ArtifactManifest), ReleaseError> {
    let _lock = EstateLockGuard::acquire(estate_root, &settings.door)?;
    mint_and_seal_locked(estate_root, source_dir, sha, channel, signing_seed, settings, now_secs)
}

/// `mint_and_seal`'s body, for a caller holding the estate lock.
fn mint_and_seal_locked(
    estate_root: &Path,
    source_dir: &Path,
    sha: &str,
    channel: Channel,
    signing_seed: Option<&[u8; 32]>,
    settings: &ReleaseSettings,
    now_secs: u64,
) -> Result<(PathBuf, ArtifactManifest), ReleaseError> {
    validate_sha(sha, settings.sha_hex_len)?;
    if !source_dir.is_dir() {
        return Err(ReleaseError::NotFound(format!(
            "source_dir {}",
            source_dir.display()
        )));
    }

    let channel_root = channel.releases_root(estate_root, &settings.door);
    fs::create_dir_all(&channel_root)?;
    let final_dir = channel_root.join(sha);
    if final_dir.exists() {
        return Err(ReleaseError::Blocked(format!(
            "release {sha} already exists in channel {}",
            channel.as_str()
        )));
    }

    let nonce = fleetd_infra::crypto::random_bytes::<6>()
        .map(|b| hex_encode(&b))
        .unwrap_or_else(|_| format!("{now_secs}"));
    let stage_dir = channel_root.join(format!(".mint-{sha}-{nonce}"));
    fs::create_dir_all(&stage_dir)?;
    // If anything below fails, remove the stage directory. The releases dir is not a place where a half-written stage
    // can be left behind: it is dot-prefixed, so no reader treats it as a release, and GC would reap it, but a failed
    // mint should clean up after itself rather than wait for a collect (a crash still leaves it, which the reaper covers).
    let mut stage_guard = StageDirGuard::new(&stage_dir);

    let mut rel_paths = Vec::new();
    walk_sorted_rel_paths(
        source_dir,
        source_dir,
        Some(&settings.door.manifest_filename),
        &mut rel_paths,
    )?;

    let mut record_digests = BTreeMap::new();
    for rel in rel_paths {
        let src_path = source_dir.join(&rel);
        let dst_path = stage_dir.join(&rel);
        if let Some(parent) = dst_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let meta = fs::symlink_metadata(&src_path)?;
        let rel_key = rel.to_string_lossy().replace('\\', "/");

        if meta.file_type().is_symlink() {
            let target = fs::read_link(&src_path)?;
            if let Err(err) = ensure_contained_symlink(&rel, &target) {
                let _ = fs::remove_dir_all(&stage_dir);
                return Err(err);
            }
            symlink(&target, &dst_path)?;
            let target_str = target.to_string_lossy().into_owned();
            let digest_input = format!("symlink:{target_str}");
            record_digests.insert(
                rel_key,
                DigestRecord {
                    kind: EntryKind::Symlink,
                    sha256: sha256_hex(digest_input.as_bytes()),
                    size: target_str.len() as u64,
                    target: Some(target_str),
                },
            );
        } else if meta.file_type().is_file() {
            let bytes = fs::read(&src_path)?;
            let mode = meta.permissions().mode();
            if mode & 0o111 != 0 {
                fleetd_infra::fs::replace_unsynced(
                    &dst_path,
                    &bytes,
                    fleetd_infra::fs::ReplaceOptions { mode: mode & 0o777 },
                )
                .map_err(|e| std::io::Error::other(e.to_string()))?;
            } else {
                fs::write(&dst_path, &bytes)?;
                fs::set_permissions(&dst_path, fs::Permissions::from_mode(mode))?;
            }
            record_digests.insert(
                rel_key,
                DigestRecord {
                    kind: EntryKind::File,
                    sha256: sha256_hex(&bytes),
                    size: bytes.len() as u64,
                    target: None,
                },
            );
        }
    }

    let tree_digest = compute_tree_digest(&record_digests);
    let signature_hex = signing_seed.map(|seed| {
        let sig = ed25519_sign(seed, tree_digest.as_bytes());
        hex_encode(&sig)
    });

    let manifest = ArtifactManifest {
        schema: settings.door.manifest_schema.clone(),
        sha: sha.to_owned(),
        channel,
        minted_at: now_secs,
        sealed: true,
        record_digests,
        tree_digest,
        signature_hex,
        extra: BTreeMap::new(),
    };

    let manifest_bytes = serde_json::to_vec_pretty(&manifest)?;
    fs::write(stage_dir.join(&settings.door.manifest_filename), &manifest_bytes)?;

    strip_write_bits_recursive(&stage_dir, settings.door.write_bits_mask)?;
    fs::rename(&stage_dir, &final_dir)?;
    // The stage is now the release; do not remove it on drop.
    stage_guard.disarm();

    Ok((final_dir, manifest))
}

/// Build and atomically write `artifact-manifest.json` for a release tree already staged on disk
/// (for example gen5 releases staged by `scripts/stage-fleetd`). Reuses the `ArtifactManifest`
/// schema, contained-symlink check, per-entry SHA-256 records, and `tree_digest` verified by
/// `verify_artifact`, and records `commit`, `home_repo`, and any preserved extra metadata
/// (such as `tree`, `package_version`, `staged_by`) for `fleet-fabd-node --release`,
/// `go/staging` `openRelease`, and other release consumers.
pub fn write_staged_manifest(
    release_dir: &Path,
    sha: &str,
    channel: Channel,
    home_repo: Option<&Path>,
    mut extra: BTreeMap<String, serde_json::Value>,
    settings: &DoorSettings,
    now_secs: u64,
) -> Result<ArtifactManifest, ReleaseError> {
    validate_sha(sha, settings.release_sha_hex_len)?;
    if !release_dir.is_dir() {
        return Err(ReleaseError::NotFound(format!(
            "release_dir {}",
            release_dir.display()
        )));
    }
    let mut rel_paths = Vec::new();
    walk_sorted_rel_paths(
        release_dir,
        release_dir,
        Some(&settings.manifest_filename),
        &mut rel_paths,
    )?;
    let mut record_digests = BTreeMap::new();
    for rel in rel_paths {
        let full_path = release_dir.join(&rel);
        let meta = fs::symlink_metadata(&full_path)?;
        let rel_key = rel.to_string_lossy().replace('\\', "/");
        let rec = if meta.file_type().is_symlink() {
            let target = fs::read_link(&full_path)?;
            ensure_contained_symlink(&rel, &target)?;
            let target_str = target.to_string_lossy().into_owned();
            DigestRecord {
                kind: EntryKind::Symlink,
                sha256: sha256_hex(format!("symlink:{target_str}").as_bytes()),
                size: target_str.len() as u64,
                target: Some(target_str),
            }
        } else if meta.file_type().is_file() {
            let bytes = read_regular(&full_path)?;
            DigestRecord {
                kind: EntryKind::File,
                sha256: sha256_hex(&bytes),
                size: bytes.len() as u64,
                target: None,
            }
        } else {
            return Err(ReleaseError::Tampered {
                path: rel_key,
                detail: "unexpected non-regular special file in staged artifact".to_owned(),
            });
        };
        record_digests.insert(rel_key, rec);
    }
    let tree_digest = compute_tree_digest(&record_digests);
    for reserved in [
        "schema",
        "sha",
        "channel",
        "minted_at",
        "sealed",
        "record_digests",
        "tree_digest",
        "signature_hex",
    ] {
        extra.remove(reserved);
    }
    extra.insert("commit".to_owned(), serde_json::Value::String(sha.to_owned()));
    if let Some(repo_str) = home_repo.map(Path::to_string_lossy).filter(|s| !s.is_empty()) {
        extra.insert(
            "home_repo".to_owned(),
            serde_json::Value::String(repo_str.into_owned()),
        );
    }
    let manifest = ArtifactManifest {
        schema: settings.manifest_schema.clone(),
        sha: sha.to_owned(),
        channel,
        minted_at: now_secs,
        sealed: false,
        record_digests,
        tree_digest,
        signature_hex: None,
        extra,
    };
    let manifest_bytes = serde_json::to_vec_pretty(&manifest)?;
    atomic_write_file(&release_dir.join(&settings.manifest_filename), &manifest_bytes)?;
    Ok(manifest)
}

/// Removes a mint stage directory when dropped, unless disarmed by the successful rename. Any early return (a bad source
/// file, a write error) leaves no litter; a process crash is covered by GC's stage reaper.
struct StageDirGuard {
    path: Option<PathBuf>,
}

impl StageDirGuard {
    fn new(path: &Path) -> Self {
        Self {
            path: Some(path.to_owned()),
        }
    }

    fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for StageDirGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = unseal_tree_for_removal(&path);
            let _ = fs::remove_dir_all(&path);
        }
    }
}

/// Verify an artifact directory against its `artifact-manifest.json`, checking:
/// schema, file/symlink completeness, contained symlinks, SHA-256 digests, tree_digest,
/// and optional Ed25519 signature.
pub fn verify_artifact(release_dir: &Path, expected_public_key: Option<&[u8; 32]>, settings: &DoorSettings) -> Result<VerifyReport, ReleaseError> {
    let manifest_path = release_dir.join(&settings.manifest_filename);
    let manifest_bytes = match read_regular(&manifest_path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Err(ReleaseError::ManifestInvalid(format!(
                "missing {}",
                manifest_path.display()
            )));
        }
        Err(err) => return Err(err.into()),
    };
    let raw_manifest: serde_json::Value = serde_json::from_slice(&manifest_bytes)?;
    if raw_manifest.get("schema").and_then(serde_json::Value::as_u64) == Some(1) {
        return verify_gen3_artifact(release_dir, &raw_manifest, expected_public_key, settings);
    }
    let manifest: ArtifactManifest = serde_json::from_slice(&manifest_bytes)?;
    if manifest.schema != settings.manifest_schema {
        return Err(ReleaseError::ManifestInvalid(format!("unexpected schema '{}', expected '{}'", manifest.schema, settings.manifest_schema)));
    }
    let mut actual_rel_paths = Vec::new();
    walk_sorted_rel_paths(release_dir, release_dir, Some(&settings.manifest_filename), &mut actual_rel_paths)?;
    let mut seen_keys = BTreeSet::new();
    for rel in actual_rel_paths {
        let rel_key = rel.to_string_lossy().replace('\\', "/");
        seen_keys.insert(rel_key.clone());
        let expected = manifest.record_digests.get(&rel_key).ok_or_else(|| ReleaseError::Tampered { path: rel_key.clone(), detail: "unexpected extra file in sealed artifact".to_owned() })?;
        let full_path = release_dir.join(&rel);
        let meta = fs::symlink_metadata(&full_path)?;
        if meta.file_type().is_symlink() {
            if expected.kind != EntryKind::Symlink { return Err(ReleaseError::Tampered { path: rel_key, detail: "expected file, found symlink".to_owned() }); }
            let target = fs::read_link(&full_path)?;
            ensure_contained_symlink(&rel, &target)?;
            let digest = sha256_hex(format!("symlink:{}", target.to_string_lossy()).as_bytes());
            if digest != expected.sha256 { return Err(ReleaseError::Tampered { path: rel_key, detail: "symlink target digest mismatch".to_owned() }); }
        } else if meta.file_type().is_file() {
            if expected.kind != EntryKind::File {
                return Err(ReleaseError::Tampered {
                    path: rel_key,
                    detail: "expected symlink, found file".to_owned(),
                });
            }
            let bytes = read_regular(&full_path)?;
            let digest = sha256_hex(&bytes);
            if digest != expected.sha256 {
                return Err(ReleaseError::Tampered {
                    path: rel_key,
                    detail: "file sha256 mismatch".to_owned(),
                });
            }
        } else {
            return Err(ReleaseError::Tampered {
                path: rel_key,
                detail: "unexpected non-regular special file in sealed artifact".to_owned(),
            });
        }
    }
    for expected_key in manifest.record_digests.keys() {
        if !seen_keys.contains(expected_key) { return Err(ReleaseError::Tampered { path: expected_key.clone(), detail: "missing file from sealed artifact".to_owned() }); }
    }
    if compute_tree_digest(&manifest.record_digests) != manifest.tree_digest {
        return Err(ReleaseError::Tampered { path: settings.manifest_filename.clone(), detail: "tree_digest mismatch".to_owned() });
    }
    let signature_verified = if let Some(pk) = expected_public_key {
        let mf = || settings.manifest_filename.clone();
        let sig_hex = manifest.signature_hex.as_deref().ok_or_else(|| ReleaseError::Tampered { path: mf(), detail: "missing required Ed25519 signature".to_owned() })?;
        let sig_bytes = hex_decode_lower(sig_hex).ok_or_else(|| ReleaseError::Tampered { path: mf(), detail: "malformed hex signature".to_owned() })?;
        let sig_arr: [u8; 64] = sig_bytes.try_into().map_err(|_| ReleaseError::Tampered { path: mf(), detail: "invalid Ed25519 signature length".to_owned() })?;
        if !ed25519_verify(pk, manifest.tree_digest.as_bytes(), &sig_arr) {
            return Err(ReleaseError::Tampered { path: mf(), detail: "Ed25519 signature verification failed".to_owned() });
        }
        true
    } else { false };
    Ok(VerifyReport { sha: manifest.sha, channel: manifest.channel, file_count: manifest.record_digests.len(), tree_digest: manifest.tree_digest, signature_verified })
}

const GEN3_DIGEST_EXCLUDED: &[&str] = &["artifact-manifest.json", "artifact-bytecode.json", "bin/fleetc", "artifact-fleetc.json", "bin/fabc-client", "help.json"];
const GEN3_RECORD_MANIFESTS: &[&str] = &["artifact-bytecode.json", "artifact-fleetc.json"];

fn is_valid_sha256_prefixed(s: &str) -> bool {
    s.strip_prefix("sha256:").is_some_and(|hex| hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
}

fn is_declarable_gen3_excluded(name: &str) -> bool {
    name.strip_suffix(".json").is_some_and(|stem| !stem.is_empty() && stem.as_bytes()[0].is_ascii_alphanumeric() && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')))
}

fn gen3_digest_domain(release_dir: &Path) -> Result<Vec<u8>, ReleaseError> {
    if fs::symlink_metadata(release_dir.join("routes.json")).is_ok() { return Ok(b"fleet-artifact-content-v1\0".to_vec()); }
    let bytes = read_regular(&release_dir.join("fab").join("fleetlegacy.py")).map_err(|_| ReleaseError::ManifestInvalid("legacy release has neither routes.json nor fab/fleetlegacy.py".into()))?;
    let raw = String::from_utf8_lossy(&bytes);
    for line in raw.lines() {
        if let Some(quoted) = line.trim().strip_prefix("OLD_PRODUCT_NAME").and_then(|r| r.trim_start().strip_prefix('=')).map(str::trim) {
            if let Some(inner) = quoted.strip_prefix('"').and_then(|s| s.strip_suffix('"')).or_else(|| quoted.strip_prefix('\'').and_then(|s| s.strip_suffix('\''))).filter(|s| !s.is_empty()) {
                return Ok(format!("{inner}-artifact-content-v1\0").into_bytes());
            }
        }
    }
    Err(ReleaseError::ManifestInvalid("cannot parse OLD_PRODUCT_NAME for legacy digest domain".into()))
}

fn walk_gen3_nodes(dir: &Path, prefix: &str, out: &mut Vec<(PathBuf, String, u32, u64)>) -> Result<(), ReleaseError> {
    let mut children: Vec<fs::DirEntry> = fs::read_dir(dir)?.collect::<Result<_, _>>()?;
    children.sort_by(|a, b| a.file_name().as_bytes().cmp(b.file_name().as_bytes()));
    for child in children {
        let name = child.file_name().to_string_lossy().into_owned();
        let rel = if prefix.is_empty() { name } else { format!("{prefix}/{name}") };
        let path = child.path();
        let md = fs::symlink_metadata(&path)?;
        let ftype = md.mode() & 0o170000;
        if ftype == 0o040000 { walk_gen3_nodes(&path, &rel, out)?; } else if ftype != 0o100000 && ftype != 0o120000 {
            return Err(ReleaseError::ManifestInvalid(format!("unsupported artifact node: {rel}")));
        }
        out.push((path, rel, md.mode(), md.size()));
    }
    Ok(())
}

fn verify_gen3_artifact(release_dir: &Path, raw: &serde_json::Value, expected_public_key: Option<&[u8; 32]>, settings: &DoorSettings) -> Result<VerifyReport, ReleaseError> {
    let tampered = |path: String, detail: &str| ReleaseError::Tampered { path, detail: detail.to_owned() };
    if expected_public_key.is_some() { return Err(tampered(settings.manifest_filename.clone(), "missing required Ed25519 signature")); }
    let commit = raw.get("commit").and_then(serde_json::Value::as_str).filter(|s| !s.is_empty()).ok_or_else(|| ReleaseError::ManifestInvalid("legacy manifest missing commit".into()))?;
    let expected_digest = raw.get("content_digest").and_then(serde_json::Value::as_str).filter(|s| is_valid_sha256_prefixed(s)).ok_or_else(|| ReleaseError::ManifestInvalid("legacy manifest missing valid sha256 content_digest".into()))?;
    let excluded: BTreeSet<String> = match raw.get("digest_excluded") {
        None | Some(serde_json::Value::Null) => GEN3_DIGEST_EXCLUDED.iter().map(|s| (*s).to_owned()).collect(),
        Some(serde_json::Value::Array(items)) => items.iter().map(|item| {
            let name = item.as_str().ok_or_else(|| ReleaseError::ManifestInvalid("digest_excluded must be strings".into()))?;
            if !GEN3_DIGEST_EXCLUDED.contains(&name) && !is_declarable_gen3_excluded(name) { return Err(ReleaseError::ManifestInvalid(format!("unsupported digest_excluded entry: {name}"))); }
            Ok(name.to_owned())
        }).collect::<Result<_, _>>()?,
        Some(_) => return Err(ReleaseError::ManifestInvalid("digest_excluded must be an array".into())),
    };
    let domain = gen3_digest_domain(release_dir)?;
    let mut nodes = Vec::new();
    walk_gen3_nodes(release_dir, "", &mut nodes)?;
    let root_md = fs::symlink_metadata(release_dir)?;
    nodes.push((release_dir.to_path_buf(), ".".to_owned(), root_md.mode(), root_md.size()));
    nodes.sort_by(|a, b| a.1.as_bytes().cmp(b.1.as_bytes()));
    let mut hasher = Sha256Running::new();
    hasher.update(&domain);
    let mut file_count = 0usize;
    for (path, rel, mode, size) in nodes {
        let ftype = mode & 0o170000;
        if excluded.contains(&rel) && !GEN3_DIGEST_EXCLUDED.contains(&rel.as_str()) && ftype != 0o100000 { return Err(tampered(rel, "excluded path is not a regular file")); }
        if excluded.contains(&rel) || rel.split('/').any(|p| p == "__pycache__") { continue; }
        let kind = match ftype { 0o040000 => "dir", 0o100000 => "file", _ => "link" };
        hasher.update(kind.as_bytes());
        hasher.update(&(rel.len() as u64).to_be_bytes());
        hasher.update(rel.as_bytes());
        hasher.update(&(mode & 0o7777).to_be_bytes());
        if kind == "file" {
            let bytes = read_regular(&path)?;
            if bytes.len() as u64 != size { return Err(tampered(rel, "file changed while hashing")); }
            hasher.update(&size.to_be_bytes());
            hasher.update(&bytes);
            file_count += 1;
        } else if kind == "link" {
            let target = fs::read_link(&path)?;
            ensure_contained_symlink(Path::new(&rel), &target)?;
            let tb = target.as_os_str().as_bytes();
            hasher.update(&(tb.len() as u64).to_be_bytes());
            hasher.update(tb);
        }
    }
    if format!("sha256:{}", hasher.hexdigest()) != expected_digest { return Err(tampered(settings.manifest_filename.clone(), "legacy content_digest mismatch")); }
    if let Some(rec_val) = raw.get("record_digests").filter(|v| !v.is_null()) {
        let rec_map = rec_val.as_object().ok_or_else(|| ReleaseError::ManifestInvalid("legacy record_digests must be an object".into()))?;
        for (name, val) in rec_map {
            if !GEN3_RECORD_MANIFESTS.contains(&name.as_str()) && !is_declarable_gen3_excluded(name) { return Err(ReleaseError::ManifestInvalid(format!("unsupported record_digests key: {name}"))); }
            let want = val.as_str().filter(|s| is_valid_sha256_prefixed(s)).ok_or_else(|| ReleaseError::ManifestInvalid(format!("malformed sha256 digest for record {name}")))?;
            let bytes = read_regular(&release_dir.join(name)).map_err(|_| tampered(name.clone(), "missing or non-regular bound record"))?;
            if format!("sha256:{}", sha256_hex(&bytes)) != want { return Err(tampered(name.clone(), "legacy record digest mismatch")); }
        }
        for known in GEN3_RECORD_MANIFESTS {
            if fs::symlink_metadata(release_dir.join(known)).is_ok() && !rec_map.contains_key(*known) { return Err(tampered((*known).to_owned(), "present record omitted from record_digests")); }
        }
    }
    Ok(VerifyReport { sha: commit.to_owned(), channel: Channel::Prod, file_count, tree_digest: expected_digest.to_owned(), signature_verified: false })
}

// ---------------------------------------------------------------------------
// Crash-safe journal (`journal.jsonl`) & atomic flip
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum JournalEventKind {
    FlipIntent,
    FlipOrphaned,
    RestartPending,
    RestartCandidateBound,
    UnitsRemoving,
    UnitsRemoved,
    RestartComplete,
    PromoteComplete,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JournalEntry {
    pub seq: u64,
    pub ts: u64,
    pub op_id: String,
    pub kind: JournalEventKind,
    pub channel: Channel,
    pub from_sha: Option<String>,
    pub to_sha: String,
    pub recovered: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(default, flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ReducedJournal {
    pub open_flip_intents: Vec<JournalEntry>,
    pub open_restart_pending: Vec<JournalEntry>,
    pub open_units_removing: Vec<JournalEntry>,
    pub next_seq: u64,
}

// ---------------------------------------------------------------------------
// Journal reading, in the judge's own row shapes
// ---------------------------------------------------------------------------
//
// The judge's journal (`scripts/deploy.py`) is a stream of `{ts, actor, action, channel, commit, digest, note}` rows:
// `action` is `deploy|hotfix|promote|rollback|flip-intent|flip-orphaned|restart-pending|restart-complete|collect|mint|...`,
// `commit` is the sha the row names, and a row the judge cannot parse is tolerated as `{"action": "_unparsed"}`
// (`_journal_entries`, deploy.py:2275-2293) rather than wedging the read. gen5 is exported into an estate gen3 has been
// writing, so every reader here must accept that vocabulary. Both directions matter:
//   - a row this crate wrote (typed `kind`/`to_sha`, channel `production`) reduces as a typed entry;
//   - a judge row carrying only `action`/`commit`/`channel` maps onto the same `JournalEntry`, so a judge deploy/hotfix
//     is a selection and a judge `flip-intent` is an open intent;
//   - a garbage line becomes an `_unparsed` marker that every reducer ignores.

/// The judge's action words this crate understands, mapped onto its own event kinds. A word absent here (a `collect`,
/// a `mint`, a `pull`) carries no flip state and is skipped by the reducer, exactly as the judge's own history ignores it.
fn judge_action_kind(action: &str) -> Option<JournalEventKind> {
    match action {
        "flip-intent" => Some(JournalEventKind::FlipIntent),
        "flip-orphaned" => Some(JournalEventKind::FlipOrphaned),
        "restart-pending" | "units-removing" => Some(JournalEventKind::RestartPending),
        "restart-complete" => Some(JournalEventKind::RestartComplete),
        // A legacy selection is history, not a restart proof.
        "deploy" | "hotfix" | "promote" | "rollback" => Some(JournalEventKind::PromoteComplete),
        _ => None,
    }
}

fn judge_channel(value: Option<&serde_json::Value>) -> Channel {
    match value.and_then(|v| v.as_str()) {
        Some("staging") => Channel::Staging,
        // Absent, "production" and this crate's older "prod" all name prod (deploy.py:2340: a row with no channel
        // counts as production). A staging row must say staging; everything else is prod.
        _ => Channel::Prod,
    }
}

/// One journal line, in whichever dialect wrote it. A line this crate wrote is a typed `JournalEntry`; a row the judge
/// wrote (or a garbage line the judge would keep as `_unparsed`) is folded onto the same entry so the reducer sees one
/// stream. `None` means the line carries no flip state (a `collect`/`mint`/`pull` row) and is skipped, not an error.
fn parse_journal_line(line: &str) -> Option<JournalEntry> {
    let value: serde_json::Value = match serde_json::from_str(line) {
        Ok(v) => v,
        // A line neither dialect can parse: the judge keeps it as `_unparsed` and reads on (`deploy.py:2288`). So do we:
        // an empty seq/op_id entry whose kind is PromoteComplete reduces to nothing and never wedges a verb.
        Err(_) => {
            return Some(JournalEntry {
                seq: 0,
                ts: 0,
                op_id: "_unparsed".to_owned(),
                kind: JournalEventKind::PromoteComplete,
                channel: Channel::Prod,
                from_sha: None,
                to_sha: String::new(),
                recovered: false,
                note: Some("_unparsed".to_owned()),
                extra: BTreeMap::new(),
            })
        }
    };
    let obj = value.as_object()?;
    // A row this crate wrote: typed kind + seq. Parse it as such.
    if obj.contains_key("kind") {
        if let Ok(entry) = serde_json::from_value::<JournalEntry>(value.clone()) {
            return Some(entry);
        }
        // A typed row whose channel word we do not know still names its kind/to_sha: fall through to the loose reader.
    }
    let action = obj.get("action").and_then(|v| v.as_str())?;
    let kind = judge_action_kind(action)?;
    let commit = obj
        .get("commit")
        .and_then(|v| v.as_str())
        .map(|s| s.to_owned());
    // A judge selection row (deploy/hotfix/promote/rollback) names the commit it selected; a rollback's commit is the
    // one it moved back to. Both are `to_sha`; the from side is unknown from the row alone.
    let to_sha = commit.or_else(|| obj.get("to_sha").and_then(|v| v.as_str()).map(|s| s.to_owned()))?;
    let from_sha = obj
        .get("from")
        .or_else(|| obj.get("from_sha"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_owned());
    Some(JournalEntry {
        seq: obj.get("seq").and_then(|v| v.as_u64()).unwrap_or(0),
        ts: obj.get("ts").and_then(|v| v.as_u64()).unwrap_or(0),
        op_id: obj
            .get("op_id")
            .and_then(|v| v.as_str())
            .map(|s| s.to_owned())
            .unwrap_or_else(|| format!("judge-{}-{to_sha}", action)),
        kind,
        channel: judge_channel(obj.get("channel")),
        from_sha,
        to_sha,
        recovered: obj.get("recovered").and_then(|v| v.as_bool()).unwrap_or(false),
        note: obj.get("note").and_then(|v| v.as_str()).map(|s| s.to_owned()),
        extra: BTreeMap::new(),
    })
}

/// Read a journal file in both dialects. Absent file -> empty. A garbage line is skipped, never a wedge (B7). The order
/// is file order, so a reducer sees the same sequence the judge does.
pub fn read_journal(path: &Path) -> Result<Vec<JournalEntry>, ReleaseError> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let content = fs::read_to_string(path)?;
    let mut out = Vec::new();
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(entry) = parse_journal_line(trimmed) {
            out.push(entry);
        }
    }
    Ok(out)
}

type JournalKey<'a> = (&'static str, &'a str);

struct RestartDebt<'a> {
    row: &'a JournalEntry,
    bound: Option<(u64, FrontInstance)>,
}

#[derive(Default)]
struct JournalReplay<'a> {
    flip_intents: BTreeMap<JournalKey<'a>, (usize, &'a JournalEntry)>,
    restart_pending: BTreeMap<JournalKey<'a>, RestartDebt<'a>>,
    units_removing: BTreeMap<JournalKey<'a>, &'a JournalEntry>,
    // Track selection order by the intent's file position. Legacy rows need not carry sequence numbers.
    selections: BTreeMap<&'static str, (usize, &'a JournalEntry)>,
    max_seq: u64,
}

fn same_selection(a: &JournalEntry, b: &JournalEntry) -> bool {
    a.op_id == b.op_id && a.channel == b.channel && a.from_sha == b.from_sha && a.to_sha == b.to_sha
}

impl<'a> JournalReplay<'a> {
    fn selected_key(&self, channel: Channel) -> Option<JournalKey<'a>> {
        let channel = channel.as_str();
        let &(position, selected) = self.selections.get(channel)?;
        let key = (channel, selected.op_id.as_str());
        let debt = self.restart_pending.get(&key)?;
        // A later unresolved intent may have moved the pointers, even to the same SHA.
        (std::ptr::eq(selected, debt.row)
            && !self.flip_intents.values().any(|&(index, intent)| {
                intent.channel.as_str() == channel && index > position
            }))
        .then_some(key)
    }

    fn read(entries: &'a [JournalEntry]) -> Self {
        let mut replay = Self::default();
        let mut seen_debts = BTreeSet::new();
        for (index, e) in entries.iter().enumerate() {
            let key = (e.channel.as_str(), e.op_id.as_str());
            replay.max_seq = replay.max_seq.max(e.seq);
            match e.kind {
                JournalEventKind::FlipIntent => {
                    replay.flip_intents.entry(key).or_insert((index, e));
                }
                JournalEventKind::FlipOrphaned => {
                    if replay.flip_intents.get(&key).is_some_and(|(_, intent)| same_selection(intent, e)) {
                        replay.flip_intents.remove(&key);
                    }
                }
                JournalEventKind::RestartPending => {
                    let intent = replay.flip_intents.get(&key).copied();
                    if let Some((position, _)) = intent.filter(|(_, i)| same_selection(i, e) && (i.seq < e.seq || e.seq == 0)) {
                        replay.flip_intents.remove(&key);
                        if e.seq != 0 && !seen_debts.contains(&key)
                            && replay.selections.get(key.0).is_none_or(|(current, _)| *current < position)
                        {
                            replay.selections.insert(key.0, (position, e));
                        }
                    }
                    if seen_debts.insert(key) {
                        replay.restart_pending.insert(key, RestartDebt { row: e, bound: None });
                    }
                }
                JournalEventKind::RestartCandidateBound | JournalEventKind::RestartComplete => {
                    if replay.selected_key(e.channel) != Some(key) {
                        continue;
                    }
                    let Some(debt) = replay.restart_pending.get_mut(&key) else { continue };
                    if e.seq <= debt.row.seq || !same_selection(e, debt.row) {
                        continue;
                    }
                    let Some(instance) = journal_instance(e) else { continue };
                    match &debt.bound {
                        None if e.kind == JournalEventKind::RestartCandidateBound => {
                            debt.bound = Some((e.seq, instance));
                        }
                        Some((seq, expected)) if e.kind == JournalEventKind::RestartComplete
                            && e.seq > *seq && &instance == expected =>
                        {
                            replay.restart_pending.remove(&key);
                        }
                        _ => {}
                    }
                }
                JournalEventKind::UnitsRemoving => {
                    replay.units_removing.insert(key, e);
                }
                JournalEventKind::UnitsRemoved => {
                    replay.units_removing.remove(&key);
                }
                JournalEventKind::PromoteComplete if !e.to_sha.is_empty() => {
                    replay.selections.insert(key.0, (index, e));
                }
                JournalEventKind::PromoteComplete => {}
            }
        }
        replay
    }
}

/// Reduce `journal.jsonl` entries to find open (unterminated) crash states.
pub fn reduce_journal(entries: &[JournalEntry]) -> ReducedJournal {
    let replay = JournalReplay::read(entries);
    ReducedJournal {
        open_flip_intents: replay.flip_intents.into_values().map(|(_, row)| row.clone()).collect(),
        open_restart_pending: replay.restart_pending.into_values().map(|debt| debt.row.clone()).collect(),
        open_units_removing: replay.units_removing.into_values().cloned().collect(),
        next_seq: replay.max_seq + 1,
    }
}

/// The channel's deploy history from the journal: the commits deployed, in order, with a `rollback` moving the position
/// back to the entry it named (`_journal_state`, deploy.py:2322-2352). Returns `(current, previous)`, where `previous`
/// is the deployed commit before the current position — the rollback target the GC must never collect.
///
/// Two writers share the file. A judge row names its action in `op_id` (`judge-<action>-<sha>`, set by
/// `parse_journal_line`); a crate row is a typed `FlipIntent`, which this crate writes first for every selection it
/// makes, carrying both `from_sha` and `to_sha`. A judge selection row appends and moves the position to its end; a judge
/// `rollback` seeks back to the commit it names (appending if the commit is not in the history), exactly as the judge
/// does. A crate `FlipIntent` appends its `to_sha`, seeding its `from_sha` ahead of it when the history is empty so a
/// first deploy after a hand-set estate still names a previous.
pub fn journal_positions(entries: &[JournalEntry], channel: Channel) -> (Option<String>, Option<String>) {
    let mut history: Vec<String> = Vec::new();
    let mut position: Option<usize> = None;
    for e in entries {
        if e.channel != channel {
            continue;
        }
        let judge_action = e
            .op_id
            .strip_prefix("judge-")
            .and_then(|rest| rest.rsplit_once('-').map(|(action, _sha)| action));
        match judge_action {
            Some("deploy") | Some("hotfix") | Some("promote") => {
                history.push(e.to_sha.clone());
                position = Some(history.len() - 1);
            }
            Some("rollback") => {
                if let Some(idx) = history.iter().rposition(|c| *c == e.to_sha) {
                    position = Some(idx);
                } else {
                    history.push(e.to_sha.clone());
                    position = Some(history.len() - 1);
                }
            }
            // Any other judge row (flip-intent, collect, mint, pull, restart-*) carries no committed selection.
            Some(_) => {}
            None => {
                // A crate row. Only a FlipIntent names a selection; restart-pending/complete share its op_id and would
                // double-count it.
                if e.kind == JournalEventKind::FlipIntent {
                    let is_rollback = e
                        .extra
                        .get("action")
                        .and_then(|v| v.as_str())
                        == Some("rollback");
                    if is_rollback {
                        if let Some(idx) = history.iter().rposition(|c| *c == e.to_sha) {
                            position = Some(idx);
                        } else {
                            history.push(e.to_sha.clone());
                            position = Some(history.len() - 1);
                        }
                    } else {
                        if history.is_empty() {
                            if let Some(from) = &e.from_sha {
                                if from != &e.to_sha {
                                    history.push(from.clone());
                                }
                            }
                        }
                        history.push(e.to_sha.clone());
                        position = Some(history.len() - 1);
                    }
                }
            }
        }
    }
    let current = position.map(|p| history[p].clone());
    let previous = position.and_then(|p| {
        if p == 0 {
            return None;
        }
        let cur = &history[p];
        history[..p].iter().rev().find(|c| *c != cur).cloned()
    });
    (current, previous)
}

pub(crate) fn latest_flip_op_id(estate_root: &Path, channel: Channel, settings: &DoorSettings) -> Result<Option<String>, ReleaseError> {
    let entries = read_journal(&estate_root.join(&settings.journal_filename))?;
    Ok(entries.into_iter().rev().find(|e| e.channel == channel && e.kind == JournalEventKind::FlipIntent).map(|e| e.op_id))
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InFlightWork {
    #[serde(default)] pub push_rungs: usize,
    #[serde(default)] pub keeper_parts: usize,
    #[serde(default)] pub live_jobs: usize,
}

impl InFlightWork {
    pub fn is_quiet(&self) -> bool { self.push_rungs == 0 && self.keeper_parts == 0 && self.live_jobs == 0 }
    pub fn describe(&self) -> String {
        [("push_rungs", self.push_rungs), ("keeper_parts", self.keeper_parts), ("live_jobs", self.live_jobs)]
            .into_iter().filter(|(_, n)| *n > 0).map(|(k, n)| format!("{k}={n}")).collect::<Vec<_>>().join(", ")
    }
}

pub fn load_in_flight(estate_root: &Path, settings: &DoorSettings) -> Result<InFlightWork, ReleaseError> {
    match read_regular(&estate_root.join(&settings.in_flight_filename)) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(InFlightWork::default()),
        Err(err) => Err(ReleaseError::Io(err)),
    }
}

/// Read symlink target's final path component as a release SHA if present.
pub fn read_link_sha(link_path: &Path) -> Option<String> {
    let target = fs::read_link(link_path).ok()?;
    target
        .file_name()
        .and_then(|n| n.to_str())
        .map(|s| s.to_owned())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryReport {
    pub orphaned_flips: Vec<String>,
    /// Flips whose three pointers this pass finished from the release (`current`, `front`, `bin`).
    pub finished_flips: Vec<String>,
    pub promoted_to_restart_pending: Vec<String>,
    pub pending_restarts: Vec<String>,
    pub pending_unit_removals: Vec<String>,
}

/// Resolve a release symlink (`current`/`front`) to its target SHA, following chained symlinks into `channel_root`.
fn resolve_link_sha(link_path: &Path, channel_root: &Path) -> Option<String> {
    if let Ok(real) = fs::canonicalize(link_path) {
        let releases_real = fs::canonicalize(channel_root).unwrap_or_else(|_| channel_root.to_path_buf());
        if real.parent() == Some(releases_real.as_path()) {
            if let Some(name) = real.file_name().and_then(|n| n.to_str()) { return Some(name.to_owned()); }
        }
    }
    read_link_sha(link_path)
}

/// Drive `current`, `front` and `bin` to `to_sha` from the release, so a flip that died between its pointers is
/// finished rather than declared done on `current` alone (`_reduce_flip_intents`, deploy.py:2396-2440: "The flip may
/// have died between its pointers: finish it from the release"). Idempotent: a pointer already at the release is left as
/// it is, so a second pass double-writes nothing. Returns whether any pointer moved.
fn finish_selection_pointers(
    estate_root: &Path,
    channel: Channel,
    release_dir: &Path,
    to_sha: &str,
    settings: &DoorSettings,
) -> Result<bool, ReleaseError> {
    let mut moved = false;
    let rel_target = channel.relative_release_target(to_sha, settings);
    let set = |link: PathBuf| -> Result<bool, ReleaseError> {
        if read_link_sha(&link).as_deref() == Some(to_sha) {
            return Ok(false);
        }
        atomic_swap_symlink(&link, &rel_target)?;
        Ok(true)
    };
    moved |= set(channel.current_link(estate_root, settings))?;
    moved |= set(channel.front_link(estate_root, settings))?;
    let bin_target = release_dir.join(&settings.bin_link);
    if bin_target.exists() && read_link_sha(&channel.bin_link(estate_root, settings)).as_deref() != Some(to_sha) {
        atomic_swap_symlink(&channel.bin_link(estate_root, settings), &rel_target.join(&settings.bin_link))?;
        moved = true;
    }
    Ok(moved)
}

/// Recover open crash states from `journal.jsonl`.
/// - Open `flip-intent` where `current` == `to_sha` (or any of the three pointers does): the flip landed partway; finish
///   ALL THREE pointers from the release, then append `restart-pending` (`recovered: true`).
/// - Open `flip-intent` where no pointer names `to_sha`: the flip never landed; append `flip-orphaned` (`recovered: true`).
/// - Open `restart-pending` / `units-removing` -> reported so the caller completes them.
///
/// `atomic_flip` and every mutating door verb call this while holding the estate lock. A caller that reaches here without
/// the lock (`follow`, `nightly`) still runs it under `estate_lock` below.
pub fn recover_journal(
    estate_root: &Path,
    settings: &DoorSettings,
    now_secs: u64,
) -> Result<RecoveryReport, ReleaseError> {
    let _lock = EstateLockGuard::acquire(estate_root, settings)?;
    recover_journal_locked(estate_root, settings, now_secs)
}

/// `recover_journal`'s body, for a caller that already holds the estate lock (a door verb must not take the flock twice:
/// the second take would wait on the first and time out).
fn recover_journal_locked(
    estate_root: &Path,
    settings: &DoorSettings,
    now_secs: u64,
) -> Result<RecoveryReport, ReleaseError> {
    let journal_path = estate_root.join(&settings.journal_filename);
    let entries = read_journal(&journal_path)?;
    let mut reduced = reduce_journal(&entries);
    let mut next_seq = reduced.next_seq;
    let mut report = RecoveryReport {
        orphaned_flips: Vec::new(),
        finished_flips: Vec::new(),
        promoted_to_restart_pending: Vec::new(),
        pending_restarts: Vec::new(),
        pending_unit_removals: Vec::new(),
    };

    for intent in reduced.open_flip_intents.drain(..) {
        let release_dir = intent
            .channel
            .releases_root(estate_root, settings)
            .join(&intent.to_sha);
        // The flip "landed" if ANY of its pointers already names the target: the judge finishes from the release once
        // one pointer was written, and a flip may die after `current` and before `front`/`bin`.
        let landed = [intent.channel.current_link(estate_root, settings),
                      intent.channel.front_link(estate_root, settings),
                      intent.channel.bin_link(estate_root, settings)]
            .iter()
            .any(|l| read_link_sha(l).as_deref() == Some(intent.to_sha.as_str()));
        if landed && release_dir.is_dir() {
            finish_selection_pointers(
                estate_root,
                intent.channel,
                &release_dir,
                &intent.to_sha,
                settings,
            )?;
            let entry = JournalEntry {
                seq: next_seq,
                ts: now_secs,
                op_id: intent.op_id.clone(),
                kind: JournalEventKind::RestartPending,
                channel: intent.channel,
                from_sha: intent.from_sha.clone(),
                to_sha: intent.to_sha.clone(),
                recovered: true,
                note: Some(
                    "crash after a partial flip; finished current/front/bin from the release, promoted to restart-pending"
                        .to_owned(),
                ),
                extra: BTreeMap::new(),
            };
            append_jsonl_line(&journal_path, &entry)?;
            next_seq += 1;
            report.finished_flips.push(intent.op_id.clone());
            report.promoted_to_restart_pending.push(intent.op_id.clone());
            report.pending_restarts.push(intent.op_id);
        } else {
            let entry = JournalEntry {
                seq: next_seq,
                ts: now_secs,
                op_id: intent.op_id.clone(),
                kind: JournalEventKind::FlipOrphaned,
                channel: intent.channel,
                from_sha: intent.from_sha.clone(),
                to_sha: intent.to_sha.clone(),
                recovered: true,
                note: Some("crash before symlink flip; marked flip-orphaned".to_owned()),
                extra: BTreeMap::new(),
            };
            append_jsonl_line(&journal_path, &entry)?;
            next_seq += 1;
            report.orphaned_flips.push(intent.op_id);
        }
    }

    for rp in &reduced.open_restart_pending {
        report.pending_restarts.push(rp.op_id.clone());
    }
    for ur in &reduced.open_units_removing {
        report.pending_unit_removals.push(ur.op_id.clone());
    }

    Ok(report)
}

/// Pre-flip gate checklist (all 5 gates must pass before flipping).
///
/// The report is a CLAIM about what the door did. The judge never trusts a caller's boolean: it runs each gate
/// (`deploy.py` `_candidate_lines`, `_slice_lines`, `_rollup_line`, `_service_tier`, `_start_rehearsal`) and refuses a
/// flip whose gates did not all run. Each field is `Option<bool>`: `Some(true)` ran and passed, `Some(false)` ran and
/// failed, `None` did not run. A `None` is admitted ONLY when the report names why in `skipped` (gen3's not-due arms,
/// or a path that deliberately writes no lines); a `Some(true)` is admitted ONLY when it is named in `executed`. So the
/// report can say "I did not check, because <reason>" — never a bare green for a gate it did not run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreFlipGateReport {
    pub seatlines_ok: Option<bool>,
    pub slicelimits_ok: Option<bool>,
    pub rollupline_ok: Option<bool>,
    pub servicetier_ok: Option<bool>,
    pub start_rehearsal_ok: Option<bool>,
    /// The gates that RAN and passed, named in the report's own order, recorded for the journal. Empty means no gate ran.
    #[serde(default)]
    pub executed: Vec<String>,
    /// The gates that did NOT run, each with the reason, named so a reader never mistakes a skip for a pass. A gate that
    /// is `None` and absent here is unaccounted and refuses (`check`).
    #[serde(default)]
    pub skipped: BTreeMap<String, String>,
}

impl PreFlipGateReport {
    /// A report that names NO gate and gives no reason. It is what a caller gets when it has not run the gates, so a
    /// flip built on it is refused (a false green can no longer be manufactured by calling `all_green`).
    pub fn none_run() -> Self {
        Self {
            seatlines_ok: None,
            slicelimits_ok: None,
            rollupline_ok: None,
            servicetier_ok: None,
            start_rehearsal_ok: None,
            executed: Vec::new(),
            skipped: BTreeMap::new(),
        }
    }

    /// Every gate ran and passed, each named in `executed`. A caller that has ACTUALLY run the five gates lists them
    /// here; the production paths run them (`run_pre_flip_gates`, `rollback_gate_report`) and never call this.
    pub fn all_green() -> Self {
        Self {
            seatlines_ok: Some(true),
            slicelimits_ok: Some(true),
            rollupline_ok: Some(true),
            servicetier_ok: Some(true),
            start_rehearsal_ok: Some(true),
            executed: vec![
                "seatlines".to_owned(),
                "slicelimits".to_owned(),
                "rollupline".to_owned(),
                "servicetier".to_owned(),
                "start-rehearsal".to_owned(),
            ],
            skipped: BTreeMap::new(),
        }
    }

    /// Refuse a report that claims a pass it did not name, or omits a gate without saying why. Every gate must be one of:
    /// `Some(false)` (ran and failed — refuses), `Some(true)` AND named in `executed`, or `None` AND named in `skipped`.
    /// `executed` may only name gates reading `Some(true)`; `skipped` may only name gates reading `None`.
    pub fn check(&self) -> Result<(), ReleaseError> {
        let gates = self.gates();
        for (name, ok) in gates {
            match ok {
                Some(true) if !self.executed.iter().any(|n| n == name) => {
                    return Err(ReleaseError::GateFailed {
                        gate: name.to_owned(),
                        detail: "pre-flip gate reads passed but the report does not name it executed".to_owned(),
                    })
                }
                Some(true) => {}
                Some(false) => {
                    return Err(ReleaseError::GateFailed {
                        gate: name.to_owned(),
                        detail: "pre-flip gate returned false".to_owned(),
                    })
                }
                None if !self.skipped.contains_key(name) => {
                    return Err(ReleaseError::GateFailed {
                        gate: name.to_owned(),
                        detail: "pre-flip gate was not run and the report gives no reason; a flip may not assert a gate it did not perform".to_owned(),
                    })
                }
                None => {}
            }
        }
        for name in &self.executed {
            match gates.iter().find(|(n, _)| n == name) {
                Some((_, Some(true))) => {}
                _ => {
                    return Err(ReleaseError::GateFailed {
                        gate: name.clone(),
                        detail: "report names executed a gate that did not run and pass".to_owned(),
                    })
                }
            }
        }
        for name in self.skipped.keys() {
            match gates.iter().find(|(n, _)| n == name) {
                Some((_, None)) => {}
                _ => {
                    return Err(ReleaseError::GateFailed {
                        gate: name.clone(),
                        detail: "report names skipped a gate that is not an unrun gate".to_owned(),
                    })
                }
            }
        }
        Ok(())
    }

    /// The five gates as `(name, Option<bool>)`; `None` is "did not run".
    pub fn gates(&self) -> [(&'static str, Option<bool>); 5] {
        [
            ("seatlines", self.seatlines_ok),
            ("slicelimits", self.slicelimits_ok),
            ("rollupline", self.rollupline_ok),
            ("servicetier", self.servicetier_ok),
            ("start-rehearsal", self.start_rehearsal_ok),
        ]
    }
}

fn atomic_swap_symlink(link_path: &Path, target: &Path) -> Result<(), ReleaseError> {
    if let Some(parent) = link_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let name = link_path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| ReleaseError::Usage(format!("invalid symlink path {}", link_path.display())))?;
    let nonce = fleetd_infra::crypto::random_bytes::<6>()
        .map(|b| hex_encode(&b))
        .unwrap_or_else(|_| format!("{}", std::process::id()));
    let tmp_link = link_path.with_file_name(format!(".{name}.tmp.{nonce}"));
    symlink(target, &tmp_link)?;
    if let Err(err) = fs::rename(&tmp_link, link_path) {
        let _ = fs::remove_file(&tmp_link);
        return Err(err.into());
    }
    Ok(())
}

/// Atomically create or update `<estate_root>/current` (or `current-staging` for `Staging`) to `releases/<sha>`.
pub fn point_current_link(estate_root: &Path, channel: Channel, sha: &str, settings: &DoorSettings) -> Result<PathBuf, ReleaseError> {
    validate_sha(sha, settings.release_sha_hex_len)?;
    let _lock = EstateLockGuard::acquire(estate_root, settings)?;
    if !channel.releases_root(estate_root, settings).join(sha).is_dir() {
        return Err(ReleaseError::NotFound(format!("release {sha} not found in channel {}", channel.as_str())));
    }
    let link_path = channel.current_link(estate_root, settings);
    atomic_swap_symlink(&link_path, &channel.relative_release_target(sha, settings))?;
    Ok(link_path)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlipOutcome {
    pub op_id: String,
    pub channel: Channel,
    pub from_sha: Option<String>,
    pub to_sha: String,
    pub recovery: RecoveryReport,
}

/// Atomically flip `current`, `front`, and `bin` symlinks for `channel` to `to_sha`,
/// guarded by estate lock, journal crash recovery, hold check, artifact verification,
/// and pre-flip gates.
pub fn atomic_flip(
    estate_root: &Path,
    channel: Channel,
    to_sha: &str,
    gates: &PreFlipGateReport,
    bypass_hold: bool,
    settings: &ReleaseSettings,
    now_secs: u64,
) -> Result<FlipOutcome, ReleaseError> {
    validate_sha(to_sha, settings.sha_hex_len)?;
    let _lock = EstateLockGuard::acquire(estate_root, &settings.door)?;
    flip_locked(
        estate_root,
        channel,
        to_sha,
        gates,
        bypass_hold,
        false,
        None,
        BTreeMap::new(),
        settings,
        now_secs,
    )
}

/// The front a conditional selection expects, compared only while the caller holds the estate lock
/// (`_require_expected_front`, deploy.py:5018-5031). `None` is the ordinary door.
fn require_expected_front(
    estate_root: &Path,
    channel: Channel,
    expected: Option<&str>,
    settings: &ReleaseSettings,
) -> Result<(), ReleaseError> {
    let Some(exp) = expected else {
        return Ok(());
    };
    validate_sha(exp, settings.sha_hex_len)?;
    let actual = read_link_sha(&channel.front_link(estate_root, &settings.door));
    if actual.as_deref() != Some(exp) {
        return Err(ReleaseError::FrontMismatch {
            expected: exp.to_owned(),
            actual,
        });
    }
    Ok(())
}

/// `atomic_flip`'s body, for a caller holding the estate lock. An expected front is judged before and again after the
/// open intents are replayed, as the judge's rollback does (deploy.py:9162-9164).
#[allow(clippy::too_many_arguments)]
fn flip_locked(
    estate_root: &Path,
    channel: Channel,
    to_sha: &str,
    gates: &PreFlipGateReport,
    bypass_hold: bool,
    is_rollback: bool,
    expected_front: Option<&str>,
    intent_extra: BTreeMap<String, serde_json::Value>,
    settings: &ReleaseSettings,
    now_secs: u64,
) -> Result<FlipOutcome, ReleaseError> {
    require_expected_front(estate_root, channel, expected_front, settings)?;
    let recovery = recover_journal_locked(estate_root, &settings.door, now_secs)?;
    require_expected_front(estate_root, channel, expected_front, settings)?;

    if !bypass_hold {
        let hold = load_hold(estate_root, &settings.door)?;
        if let Some(reason) = hold.reason {
            return Err(ReleaseError::Blocked(format!("release door held: {reason}")));
        }
        let in_flight = load_in_flight(estate_root, &settings.door)?;
        if !in_flight.is_quiet() {
            return Err(ReleaseError::Blocked(format!(
                "flip deferred: hub is not quiet, work in flight ({})",
                in_flight.describe()
            )));
        }
        if let Some(rb_hold) =
            crate::canary::active_rollback_hold(estate_root, channel, settings, now_secs)?
        {
            let existing_j = read_journal(&estate_root.join(&settings.door.journal_filename))?;
            let (_, kept_rb) = journal_positions(&existing_j, channel);
            return Err(ReleaseError::Blocked(format!(
                "flip refused: canary rollback is held for {} ({}); lift the hold first (kept rollback: {})",
                rb_hold.target_sha,
                rb_hold.reason,
                kept_rb.as_deref().unwrap_or("<none>")
            )));
        }
    }

    let release_dir = channel.releases_root(estate_root, &settings.door).join(to_sha);
    if !release_dir.is_dir() {
        return Err(ReleaseError::NotFound(format!(
            "release {to_sha} not found in channel {}",
            channel.as_str()
        )));
    }
    let report = verify_artifact(&release_dir, None, &settings.door)?;
    if report.sha != to_sha || report.channel != channel {
        return Err(ReleaseError::Tampered {
            path: settings.door.manifest_filename.clone(),
            detail: format!(
                "manifest identity mismatch: expected ({to_sha}, {}), found ({}, {})",
                channel.as_str(),
                report.sha,
                report.channel.as_str(),
            ),
        });
    }
    gates.check()?;

    let journal_path = estate_root.join(&settings.door.journal_filename);
    let existing = read_journal(&journal_path)?;
    let mut seq = reduce_journal(&existing).next_seq;
    let from_sha = read_link_sha(&channel.current_link(estate_root, &settings.door));
    let op_nonce = fleetd_infra::crypto::random_bytes::<4>()
        .map(|b| hex_encode(&b))
        .unwrap_or_else(|_| format!("{seq}"));
    let op_id = format!("flip-{now_secs}-{op_nonce}");

    // 1. Append flip-intent BEFORE touching symlinks.
    append_jsonl_line(
        &journal_path,
        &JournalEntry {
            seq,
            ts: now_secs,
            op_id: op_id.clone(),
            kind: JournalEventKind::FlipIntent,
            channel,
            from_sha: from_sha.clone(),
            to_sha: to_sha.to_owned(),
            recovered: false,
            note: None,
            extra: intent_extra,
        },
    )?;
    seq += 1;

    // 2. Atomic rename of current, front, and bin symlinks (relative target `releases/<sha>` matching gen3).
    let rel_target = channel.relative_release_target(to_sha, &settings.door);
    atomic_swap_symlink(&channel.current_link(estate_root, &settings.door), &rel_target)?;
    atomic_swap_symlink(&channel.front_link(estate_root, &settings.door), &rel_target)?;
    let bin_target = release_dir.join(&settings.door.bin_link);
    if bin_target.exists() {
        atomic_swap_symlink(&channel.bin_link(estate_root, &settings.door), &rel_target.join(&settings.door.bin_link))?;
    }

    // Ensure run/ dir exists for seat socket (create-only, never overwrites live socket).
    let sock_path = estate_root.join(&settings.door.seat_socket_rel);
    if let Some(parent) = sock_path.parent() {
        fs::create_dir_all(parent)?;
    }

    // 3. Append restart-pending AFTER symlink swap.
    append_jsonl_line(
        &journal_path,
        &JournalEntry {
            seq,
            ts: now_secs,
            op_id: op_id.clone(),
            kind: JournalEventKind::RestartPending,
            channel,
            from_sha: from_sha.clone(),
            to_sha: to_sha.to_owned(),
            recovered: false,
            note: None,
            extra: BTreeMap::new(),
        },
    )?;

    // 4. Arm the 15-minute post-flip fork-rate watch on forward flips.
    if !is_rollback {
        crate::canary::arm_fork_watch(estate_root, channel, to_sha, &settings.canary, now_secs)?;
    }

    Ok(FlipOutcome {
        op_id,
        channel,
        from_sha,
        to_sha: to_sha.to_owned(),
        recovery,
    })
}

/// Opaque instance identity and epoch reserved by the trusted front manager, not inferred from a PID or SHA.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrontInstance {
    pub instance: String,
    pub epoch: u64,
}

impl FrontInstance {
    fn valid(&self) -> bool {
        !self.instance.is_empty() && self.instance.bytes().all(|byte| byte.is_ascii_graphic())
    }
}

const RESTART_INSTANCE_KEY: &str = "restart_instance";

fn journal_instance(row: &JournalEntry) -> Option<FrontInstance> {
    let instance: FrontInstance = serde_json::from_value(row.extra.get(RESTART_INSTANCE_KEY)?.clone()).ok()?;
    instance.valid().then_some(instance)
}

pub struct RoutedFrontProof {
    pub release: String,
    pub instance: FrontInstance,
    pub challenge: [u8; 16],
}

/// The trusted front manager binds the instance for this selection independently of what the
/// routed probe returns. These calls run under the estate lock and must not reenter the door.
/// Only `start_unbound` may start the selected front. It is not called on retries after the
/// journal binds that selection to an instance. Reservation and routed proof are read-only.
pub trait RestartFrontManager {
    /// Run an already-authorized restart adapter after the selected journal row and both links
    /// have been verified. A manager that supervises startup elsewhere has nothing to do here.
    fn start_unbound(&mut self, _selection: &JournalEntry) -> Result<(), ReleaseError> {
        Ok(())
    }

    fn expected_instance(&mut self, selection: &JournalEntry) -> Result<FrontInstance, ReleaseError>;

    /// A bounded challenge round trip through the channel's routed endpoint, not a private
    /// candidate socket or a cached health record.
    fn prove_routed(
        &mut self,
        channel: Channel,
        challenge: [u8; 16],
    ) -> Result<RoutedFrontProof, ReleaseError>;
}

// A crash can leave a partial last record. Delimit it before a retry so it cannot eat the next proof row.
// The reader already ignores the resulting malformed line. These writes use the same estate lock.
fn delimit_journal_tail(path: &Path) -> Result<(), ReleaseError> {
    use std::io::{Read, Seek, SeekFrom, Write};
    // fail-open-allow: no fail-open (every error propagates); a read+append open of the journal to delimit a torn tail
    let mut file = fs::OpenOptions::new().read(true).append(true).open(path)?;
    if file.metadata()?.len() != 0 {
        file.seek(SeekFrom::End(-1))?;
        let mut last = [0u8];
        file.read_exact(&mut last)?;
        if last != *b"\n" {
            file.write_all(b"\n")?;
            file.sync_all()?;
        }
    }
    Ok(())
}

/// Bind a pending selection to the manager's reserved instance before trying its routed proof.
/// Only that instance can discharge this debt, including after a timeout or process crash.
#[allow(clippy::too_many_arguments)]
pub fn complete_restart(
    estate_root: &Path,
    op_id: &str,
    channel: Channel,
    from_sha: Option<String>,
    to_sha: &str,
    recovered: bool,
    settings: &DoorSettings,
    now_secs: u64,
    manager: &mut impl RestartFrontManager,
) -> Result<(), ReleaseError> {
    let _lock = EstateLockGuard::acquire(estate_root, settings)?;
    let journal_path = estate_root.join(&settings.journal_filename);
    let existing = read_journal(&journal_path)?;
    let replay = JournalReplay::read(&existing);
    let debt = replay.selected_key(channel)
        .filter(|key| key.1 == op_id)
        .and_then(|key| replay.restart_pending.get(&key))
        .filter(|debt| debt.row.from_sha == from_sha && debt.row.to_sha == to_sha)
        .ok_or_else(|| ReleaseError::Blocked(format!("restart {op_id} is not the selected pending operation")))?;
    for link in [channel.current_link(estate_root, settings), channel.front_link(estate_root, settings)] {
        if read_link_sha(&link).as_deref() != Some(to_sha) {
            return Err(ReleaseError::Blocked(format!("restart {op_id} no longer names the selected release")));
        }
    }

    let mut row = debt.row.clone();
    row.seq = replay.max_seq + 1;
    row.ts = now_secs;
    row.recovered |= recovered;
    row.note = None;
    row.extra.clear();
    let expected = if let Some((_, expected)) = &debt.bound {
        expected.clone()
    } else {
        manager.start_unbound(debt.row)?;
        let expected = manager.expected_instance(debt.row)?;
        if !expected.valid() {
            return Err(ReleaseError::Blocked(format!("restart {op_id} has no valid reserved front instance")));
        }
        row.kind = JournalEventKind::RestartCandidateBound;
        row.extra.insert(RESTART_INSTANCE_KEY.to_owned(), serde_json::to_value(&expected)?);
        delimit_journal_tail(&journal_path)?;
        append_jsonl_line(&journal_path, &row)?;
        row.seq += 1;
        expected
    };

    let challenge = fleetd_infra::crypto::random_bytes::<16>()?;
    let proof = manager.prove_routed(channel, challenge)?;
    if proof.challenge != challenge || proof.release != to_sha || proof.instance != expected {
        return Err(ReleaseError::Blocked(format!("restart {op_id} did not prove the bound instance on the routed endpoint")));
    }
    row.kind = JournalEventKind::RestartComplete;
    row.extra.insert(RESTART_INSTANCE_KEY.to_owned(), serde_json::to_value(&expected)?);
    delimit_journal_tail(&journal_path)?;
    append_jsonl_line(&journal_path, &row)
}

// ---------------------------------------------------------------------------
// Rollback (same-channel + --expected-front), Promote, Pins, Holds
// ---------------------------------------------------------------------------

/// Roll back `channel` to `target_sha`.
/// Enforces same-channel isolation and the optional `--expected-front` compare, both under the estate lock
/// (`_do_rollback`, deploy.py:9159-9166).
///
/// The rollback leaves its `restart-pending` open: the judge journals `restart-complete` only after `_restart_units`
/// returned the units it restarted (deploy.py:9207-9230), and this door restarts none, so the restart stays owed to
/// whoever restarts the resident set (`complete_restart`).
pub fn rollback(
    estate_root: &Path,
    channel: Channel,
    target_sha: &str,
    expected_front: Option<&str>,
    settings: &ReleaseSettings,
    now_secs: u64,
) -> Result<FlipOutcome, ReleaseError> {
    validate_sha(target_sha, settings.sha_hex_len)?;
    if let Some(exp) = expected_front {
        validate_sha(exp, settings.sha_hex_len)?;
    }
    let _lock = EstateLockGuard::acquire(estate_root, &settings.door)?;
    require_expected_front(estate_root, channel, expected_front, settings)?;

    // Verify target exists in THIS channel (same-channel isolation).
    let target_dir = channel
        .releases_root(estate_root, &settings.door)
        .join(target_sha);
    if !target_dir.is_dir() {
        return Err(ReleaseError::ChannelMismatch {
            expected: channel.as_str().to_owned(),
            actual: format!("release {target_sha} missing in {}", channel.as_str()),
        });
    }

    // gen3 rehearses a rollback's target exactly as a deploy rehearses its candidate (`_do_rollback`, deploy.py:9189:
    // "A rollback stops the serving front as a deploy does, so its target is rehearsed the same way"). A rollback that
    // asserts five passing gates it never ran is the false green this door refuses.
    let gates = rollback_gate_report(estate_root, channel, target_sha, settings);

    let mut extra = BTreeMap::new();
    extra.insert("action".to_owned(), serde_json::Value::String("rollback".to_owned()));
    flip_locked(
        estate_root,
        channel,
        target_sha,
        &gates,
        true,
        true,
        expected_front,
        extra,
        settings,
        now_secs,
    )
}

/// Operator hand rollback to the channel's kept rollback release.
pub fn hand_rollback(
    estate_root: &Path, channel: Channel, target_sha: &str, actor: &str, reason: &str,
    settings: &ReleaseSettings, now_secs: u64,
) -> Result<FlipOutcome, ReleaseError> {
    validate_sha(target_sha, settings.sha_hex_len)?;
    if actor.trim().is_empty() || reason.trim().is_empty() {
        return Err(ReleaseError::Usage("hand-rollback requires non-empty --actor and --reason".to_owned()));
    }
    let _lock = EstateLockGuard::acquire(estate_root, &settings.door)?;
    let _ = recover_journal_locked(estate_root, &settings.door, now_secs)?;
    let entries = read_journal(&estate_root.join(&settings.door.journal_filename))?;
    match journal_positions(&entries, channel).1 {
        None => return Err(ReleaseError::Blocked("hand rollback refused: no kept rollback release recorded in journal".to_owned())),
        Some(prev) if prev != target_sha => {
            return Err(ReleaseError::Blocked(format!("hand rollback refused: {target_sha} is not the kept rollback target; kept rollback is {prev}")));
        }
        Some(_) => {}
    }
    if !channel.releases_root(estate_root, &settings.door).join(target_sha).is_dir() {
        return Err(ReleaseError::ChannelMismatch { expected: channel.as_str().to_owned(), actual: format!("release {target_sha} missing in {}", channel.as_str()) });
    }
    let gates = rollback_gate_report(estate_root, channel, target_sha, settings);
    let extra = BTreeMap::from([
        ("action".to_owned(), serde_json::json!("rollback")),
        ("hand_rollback".to_owned(), serde_json::json!(true)),
        ("actor".to_owned(), serde_json::json!(actor)),
        ("reason".to_owned(), serde_json::json!(reason)),
    ]);
    flip_locked(estate_root, channel, target_sha, &gates, true, true, None, extra, settings, now_secs)
}

/// The pre-flip gate report a ROLLBACK earns, computed from what actually ran. gen3's rollback rehearses its target's
/// start (deploy.py:9189) and moves no lines (`_seat_lines_due` is false there: a rollback does not re-derive seats), so
/// this runs the start rehearsal and records the four line gates as `skipped` with that reason, never as passes. A
/// rehearsal that does not run, or runs and fails, refuses in `check` like any other failed gate.
fn rollback_gate_report(
    estate_root: &Path,
    channel: Channel,
    target_sha: &str,
    settings: &ReleaseSettings,
) -> PreFlipGateReport {
    let mut report = PreFlipGateReport::none_run();
    for name in ["seatlines", "slicelimits", "rollupline", "servicetier"] {
        report.skipped.insert(
            name.to_owned(),
            "a rollback re-derives no lines; rollback rehearses its target's start and moves no line gates"
                .to_owned(),
        );
    }
    let start = crate::probes::run_start_rehearsal(estate_root, channel, target_sha, settings);
    if start == Some(true) {
        report.start_rehearsal_ok = Some(true);
        report.executed.push("start-rehearsal".to_owned());
    } else if start == Some(false) {
        report.start_rehearsal_ok = Some(false);
    } else {
        report.skipped.insert(
            "start-rehearsal".to_owned(),
            "the candidate ships no start_rehearsal.py, so the rollback target's start was not rehearsed"
                .to_owned(),
        );
    }
    report
}

/// Promote a verified artifact from `Staging` to `Prod`.
pub fn promote(
    estate_root: &Path,
    sha: &str,
    settings: &ReleaseSettings,
    now_secs: u64,
) -> Result<PathBuf, ReleaseError> {
    validate_sha(sha, settings.sha_hex_len)?;
    let staging_dir = Channel::Staging
        .releases_root(estate_root, &settings.door)
        .join(sha);
    if !staging_dir.is_dir() {
        return Err(ReleaseError::NotFound(format!(
            "staging release {sha} not found"
        )));
    }
    verify_artifact(&staging_dir, None, &settings.door)?;
    let _lock = EstateLockGuard::acquire(estate_root, &settings.door)?;
    let (prod_dir, _) = mint_and_seal_locked(
        estate_root,
        &staging_dir,
        sha,
        Channel::Prod,
        None,
        settings,
        now_secs,
    )?;
    let journal_path = estate_root.join(&settings.door.journal_filename);
    let existing = read_journal(&journal_path)?;
    let seq = reduce_journal(&existing).next_seq;
    append_jsonl_line(
        &journal_path,
        &JournalEntry {
            seq,
            ts: now_secs,
            op_id: format!("promote-{now_secs}"),
            kind: JournalEventKind::PromoteComplete,
            channel: Channel::Prod,
            from_sha: None,
            to_sha: sha.to_owned(),
            recovered: false,
            note: Some("promoted from staging".to_owned()),
            extra: BTreeMap::new(),
        },
    )?;
    Ok(prod_dir)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PinsState {
    pub pins: BTreeMap<String, String>,
    #[serde(default, flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HoldState {
    pub reason: Option<String>,
    pub updated_at: Option<u64>,
    #[serde(default, flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

pub fn load_pins(estate_root: &Path, settings: &DoorSettings) -> Result<PinsState, ReleaseError> {
    let p = estate_root.join(&settings.pins_filename);
    if !p.exists() {
        return Ok(PinsState::default());
    }
    Ok(serde_json::from_slice(&fs::read(&p)?)?)
}

pub fn pin_release(
    estate_root: &Path,
    sha: &str,
    reason: &str,
    settings: &ReleaseSettings,
) -> Result<PinsState, ReleaseError> {
    validate_sha(sha, settings.sha_hex_len)?;
    let _lock = EstateLockGuard::acquire(estate_root, &settings.door)?;
    let mut state = load_pins(estate_root, &settings.door)?;
    state.pins.insert(sha.to_owned(), reason.to_owned());
    atomic_write_file(
        &estate_root.join(&settings.door.pins_filename),
        &serde_json::to_vec_pretty(&state)?,
    )?;
    Ok(state)
}

pub fn unpin_release(
    estate_root: &Path,
    sha: &str,
    settings: &ReleaseSettings,
) -> Result<PinsState, ReleaseError> {
    validate_sha(sha, settings.sha_hex_len)?;
    let _lock = EstateLockGuard::acquire(estate_root, &settings.door)?;
    let mut state = load_pins(estate_root, &settings.door)?;
    state.pins.remove(sha);
    atomic_write_file(
        &estate_root.join(&settings.door.pins_filename),
        &serde_json::to_vec_pretty(&state)?,
    )?;
    Ok(state)
}


// ---------------------------------------------------------------------------
// Seat pins: `<estate>/front-seats/<seat>`, the link every seat's hook follows
// ---------------------------------------------------------------------------
//
// gen3's `scripts/move_seat.py` (a760f49072, `set_link` + `apply_move`) wrote `front-seats/<seat>` as one atomic
// link under the estate lock; gen5 had no writer for it after the 12-07 cutover. Every seat's hook command starts
// `: fleet move_seat front-seats;` and execs `front-seats/$FLEET_CHAT_NAME/bin/fleetc` when that link exists, so this
// is the per-seat release switch. A seat pins onto the gen5 estate (`release.gen5_follow.estate_root`): its `live`
// link, so every follow carries the seat, or one release by sha.

/// The capability a `seat-pin`/`seat-unpin` write asks of its caller on the front: gen3 move_seat ran as the front's
/// administrator, whose grants carry `seats.manage` (move_seat.py `seat_grants`).
pub const SEAT_PIN_CAPABILITY: &str = "seats.manage";

/// What one `seat-pin`/`seat-unpin` did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeatPinOutcome {
    pub seat: String,
    pub link: String,
    /// The link's text before the act (None: there was none).
    pub was: Option<String>,
    /// The link's text after the act (None: no pin left).
    pub now: Option<String>,
    /// Where `now` resolves (the release the seat's hook runs).
    pub resolves: Option<String>,
    /// The exact link the first pin of this run replaced (the door's own record's `prior_link`), which an unpin restores.
    pub prior: Option<String>,
}

/// The hook's own guard (`case "$FLEET_CHAT_NAME" in ""|*/*|.|..`) and the register's name rule (fleetd-seats record.rs
/// `valid_name`: ASCII alphanumerics, `.`, `_`, `-`, at most 64), plus no leading dot, which is the tmp links' prefix.
fn validate_seat_pin_name(seat: &str) -> Result<(), ReleaseError> {
    let ok = !seat.is_empty()
        && seat.len() <= 64
        && !seat.starts_with('.')
        && seat.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if ok { Ok(()) } else { Err(ReleaseError::Usage(format!("invalid seat name {seat:?}"))) }
}

fn seat_pin_global(settings: &ReleaseSettings) -> Result<PathBuf, ReleaseError> {
    settings
        .global_root
        .as_deref()
        .map(|g| crate::duty::fleet_global_for(g).to_path_buf())
        .ok_or_else(|| ReleaseError::Blocked("no fleet global dir: the seat register cannot be read".to_owned()))
}

fn fsync_dir(dir: &Path) -> Result<(), ReleaseError> {
    fleetd_infra::fs::sync_dir(dir)?;
    Ok(())
}

/// The hook execs `<pin>/<seat_pin_client_rel>` with no fallback: a target is pinnable only when that is an executable file.
fn require_seat_client(target: &Path, settings: &DoorSettings) -> Result<(), ReleaseError> {
    let client = target.join(&settings.seat_pin_client_rel);
    match fs::metadata(&client) {
        Ok(m) if m.is_file() && m.permissions().mode() & 0o111 != 0 => Ok(()),
        _ => Err(ReleaseError::Blocked(format!(
            "{} is not an executable file: the seat's hook would exec nothing",
            client.display()
        ))),
    }
}

fn append_seat_pin_row(estate_root: &Path, action: &str, commit: &str, note: String, settings: &DoorSettings, now_secs: u64) -> Result<(), ReleaseError> {
    // A judge-shaped row (`{ts, action, commit, note}`, as move_seat's `_journal_append`): its action names no flip
    // state, so `parse_journal_line` skips it and no reducer (positions, rollback target, gc rule 5) ever reads it.
    append_jsonl_line(
        &estate_root.join(&settings.journal_filename),
        &serde_json::json!({ "ts": now_secs, "action": action, "commit": commit, "note": note }),
    )
}

/// The door's OWN record of a seat's hook pin, `<estate>/seat-moves/<seat>.gen5-hook-pin.json`
/// (`{target, prior_link, at, actor}`), beside and never in place of gen3 move_seat's `<seat>.json`: the door never
/// rewrites or archives a gen3 move record (lead's record-owner decision, row 031829c20467). gc_holds' census reads it, so
/// both the release the pin names and the one its prior link names are held from collection while it stands.
pub fn seat_pin_record(estate_root: &Path, seat: &str) -> PathBuf {
    estate_root.join(crate::gc_holds::SEAT_MOVES_DIR).join(format!("{seat}{}", crate::gc_holds::SEAT_PIN_RECORD_SUFFIX))
}

/// The record's `prior_link`: Ok(None) no record; Ok(Some(None)) the seat had no pin before.
fn read_seat_prior(record: &Path) -> Result<Option<Option<String>>, ReleaseError> {
    let bytes = match read_regular(record) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(ReleaseError::Io(e)),
    };
    let doc: serde_json::Value = serde_json::from_slice(&bytes)?;
    if !doc.is_object() {
        return Err(ReleaseError::Blocked(format!("{} is not a seat pin record (not a JSON object)", record.display())));
    }
    match doc.get("prior_link") {
        None | Some(serde_json::Value::Null) => Ok(Some(None)),
        Some(serde_json::Value::String(s)) if !s.is_empty() => Ok(Some(Some(s.clone()))),
        Some(other) => Err(ReleaseError::Blocked(format!("{} prior_link is {other}", record.display()))),
    }
}

/// `fab release door seat-pin <seat> --target <sha> [--reason TEXT] [--dry-run]`: point `<estate>/front-seats/<seat>`
/// at one exact release: a gen5 release (`<gen5 estate>/releases/<sha>`), else one of this estate's own (gen3)
/// `releases/<sha>`, written `../releases/<sha>` as the judge does. `live` is refused until the follower certifies the
/// hook client before it moves `live` (codex row 32d008a20a78). A new link is renamed over the old under the estate lock.
/// The first pin of a run records the exact link it replaced in the door's own record, so `seat-unpin` puts that back.
/// Refuses a seat the register does not hold, a target without an executable client for the hook, and a pin path that is
/// not a link. `--dry-run` makes every check and says the link it would write, writing nothing.
#[allow(clippy::too_many_arguments)]
pub fn seat_pin(
    estate_root: &Path,
    seat: &str,
    target: &str,
    reason: Option<&str>,
    actor: Option<&str>,
    dry_run: bool,
    settings: &ReleaseSettings,
    now_secs: u64,
) -> Result<SeatPinOutcome, ReleaseError> {
    validate_seat_pin_name(seat)?;
    if target == crate::gen5follow::LIVE_LINK {
        return Err(ReleaseError::Usage(
            "seat-pin takes an exact release sha: live is refused until the follower certifies the hook client before it moves live".to_owned(),
        ));
    }
    validate_sha(target, settings.sha_hex_len)?;
    let global = seat_pin_global(settings)?;
    let register = global.join(&settings.door.seat_register_dir).join(format!("{seat}.json"));
    match fs::symlink_metadata(&register) {
        Ok(m) if m.file_type().is_file() => {}
        Ok(_) => return Err(ReleaseError::Blocked(format!("unknown seat {seat}: {} is not a record file", register.display()))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Err(ReleaseError::Blocked(format!("unknown seat {seat}: the register holds no {}", register.display())))
        }
        Err(e) => return Err(ReleaseError::Blocked(format!("seat register unreadable at {}: {e}", register.display()))),
    }
    let gen5 = crate::gen5follow::estate_root(&global);
    let in_gen5 = gen5.join(&settings.door.releases_dir).join(target);
    let in_gen3 = Channel::Prod.releases_root(estate_root, &settings.door).join(target);
    // (the link's text, the directory it resolves to)
    let (link_target, resolved) = if in_gen5.is_dir() {
        (in_gen5.clone(), in_gen5)
    } else if in_gen3.is_dir() {
        // The judge's shape, relative (`../releases/<sha>`), so gc rule 3 (the census's pin links) holds it.
        let mut rel = PathBuf::new();
        for _ in Path::new(&settings.door.front_pins_dir).components() {
            rel.push("..");
        }
        (rel.join(&settings.door.releases_dir).join(target), in_gen3)
    } else {
        return Err(ReleaseError::NotFound(format!("release {target} is in neither {} nor {}", in_gen5.display(), in_gen3.display())));
    };
    require_seat_client(&resolved, &settings.door)?;
    let dir = estate_root.join(&settings.door.front_pins_dir);
    let link = dir.join(seat);
    let record = seat_pin_record(estate_root, seat);
    let _lock = if dry_run { None } else { Some(EstateLockGuard::acquire(estate_root, &settings.door)?) };
    let was = match fs::symlink_metadata(&link) {
        Ok(m) if m.file_type().is_symlink() => Some(fs::read_link(&link)?.display().to_string()),
        Ok(_) => return Err(ReleaseError::Blocked(format!("{} is not a symlink: refusing to replace it", link.display()))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(ReleaseError::Io(e)),
    };
    // A re-pin keeps the prior link the first pin recorded; the record is written before the link moves, so a crash between
    // the two never loses what the seat ran before.
    let prior = match read_seat_prior(&record)? {
        Some(prior) => prior,
        None => was.clone(),
    };
    let now = link_target.display().to_string();
    if dry_run {
        let resolves = fs::canonicalize(&resolved).ok().map(|p| p.display().to_string());
        return Ok(SeatPinOutcome { seat: seat.to_owned(), link: link.display().to_string(), was, now: Some(now), resolves, prior });
    }
    let doc = serde_json::json!({
        "seat": seat,
        "target": now,
        "prior_link": prior,
        "at": now_secs,
        "actor": actor,
    });
    atomic_write_file(&record, &serde_json::to_vec_pretty(&doc)?)?;
    atomic_swap_symlink(&link, &link_target)?;
    fsync_dir(&dir)?;
    let resolves = fs::canonicalize(&link).ok().map(|p| p.display().to_string());
    append_seat_pin_row(
        estate_root,
        "seat-pin",
        target,
        format!(
            "seat={seat} target={now} was={} prior={} actor={} reason={}",
            was.as_deref().unwrap_or("-"),
            prior.as_deref().unwrap_or("-"),
            actor.unwrap_or("-"),
            reason.unwrap_or("-")
        ),
        &settings.door,
        now_secs,
    )?;
    Ok(SeatPinOutcome { seat: seat.to_owned(), link: link.display().to_string(), was, now: Some(now), resolves, prior })
}

/// `fab release door seat-unpin <seat> [--dry-run]`: put back the exact link the seat's first pin replaced (the door's own
/// record's `prior_link`), else remove `<estate>/front-seats/<seat>` so its hook runs the estate's `front`; then retire
/// only the door's own record. Under the estate lock. A prior that no longer holds an executable client is refused and the
/// pin stands. Removes only a symlink with a Gen5 record; no pin and no record is a no-op, and a pin without a record
/// is refused. A seat the register no longer holds may still be unpinned if its Gen5 record exists. gen3's move record
/// is never read, written or moved.
pub fn seat_unpin(
    estate_root: &Path,
    seat: &str,
    actor: Option<&str>,
    dry_run: bool,
    settings: &ReleaseSettings,
    now_secs: u64,
) -> Result<SeatPinOutcome, ReleaseError> {
    validate_seat_pin_name(seat)?;
    let dir = estate_root.join(&settings.door.front_pins_dir);
    let link = dir.join(seat);
    let record = seat_pin_record(estate_root, seat);
    let _lock = if dry_run { None } else { Some(EstateLockGuard::acquire(estate_root, &settings.door)?) };
    let was = match fs::symlink_metadata(&link) {
        Ok(m) if m.file_type().is_symlink() => Some(fs::read_link(&link)?.display().to_string()),
        Ok(_) => return Err(ReleaseError::Blocked(format!("{} is not a symlink: refusing to remove it", link.display()))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(ReleaseError::Io(e)),
    };
    let recorded = read_seat_prior(&record)?;
    let prior = recorded.clone().flatten();
    let outcome = |now: Option<String>, resolves: Option<String>| SeatPinOutcome {
        seat: seat.to_owned(),
        link: link.display().to_string(),
        was: was.clone(),
        now,
        resolves,
        prior: prior.clone(),
    };
    if recorded.is_none() {
        if was.is_none() {
            return Ok(outcome(None, None));
        }
        return Err(ReleaseError::Blocked(format!(
            "{} has no fleet seat-pin record; leaving the existing pin unchanged", link.display()
        )));
    }
    match &prior {
        Some(p) => {
            let p_path = PathBuf::from(p);
            let resolved = if p_path.is_absolute() { p_path.clone() } else { dir.join(&p_path) };
            require_seat_client(&resolved, &settings.door).map_err(|e| {
                ReleaseError::Blocked(format!("the prior pin {p} cannot be put back ({e}); {seat}'s pin stands"))
            })?;
            if dry_run {
                return Ok(outcome(prior.clone(), fs::canonicalize(&resolved).ok().map(|p| p.display().to_string())));
            }
            atomic_swap_symlink(&link, &p_path)?;
        }
        None => {
            if dry_run {
                return Ok(outcome(None, None));
            }
            if was.is_some() {
                fs::remove_file(&link)?;
            }
        }
    }
    fsync_dir(&dir)?;
    if recorded.is_some() {
        // Retired, not deleted: a name that no longer ends in .json, so the census stops holding what it named.
        fs::rename(&record, record.with_file_name(format!("{seat}{}.retired-{now_secs}", crate::gc_holds::SEAT_PIN_RECORD_SUFFIX)))?;
    }
    let resolves = prior.as_ref().and_then(|_| fs::canonicalize(&link).ok()).map(|p| p.display().to_string());
    append_seat_pin_row(
        estate_root,
        "seat-unpin",
        "-",
        format!("seat={seat} was={} restored={} actor={}", was.as_deref().unwrap_or("-"), prior.as_deref().unwrap_or("-"), actor.unwrap_or("-")),
        &settings.door,
        now_secs,
    )?;
    Ok(outcome(prior.clone(), resolves))
}

pub fn load_hold(estate_root: &Path, settings: &DoorSettings) -> Result<HoldState, ReleaseError> {
    let p = estate_root.join(&settings.holds_filename);
    if !p.exists() {
        return Ok(HoldState::default());
    }
    Ok(serde_json::from_slice(&fs::read(&p)?)?)
}

pub fn set_hold(
    estate_root: &Path,
    reason: Option<String>,
    settings: &DoorSettings,
    now_secs: u64,
) -> Result<HoldState, ReleaseError> {
    let _lock = EstateLockGuard::acquire(estate_root, settings)?;
    // Preserve any member this crate does not define: a newer door's hold state must survive an unrelated
    // set_hold, or the write silently drops a field another reader relies on (round trip, not just parse).
    let extra = load_hold(estate_root, settings)?.extra;
    let state = HoldState {
        reason,
        updated_at: Some(now_secs),
        extra,
    };
    atomic_write_file(
        &estate_root.join(&settings.holds_filename),
        &serde_json::to_vec_pretty(&state)?,
    )?;
    Ok(state)
}

// ---------------------------------------------------------------------------
// 7-Rule Fail-Closed GC Custody + Hub same-fs trash + gc-moves.jsonl
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GcMode {
    /// Dry-run: compute custody and eligible releases without mutating disk or ledgers.
    DryRun,
    /// Hub NEVER deletes releases: logs to `gc-moves.jsonl` BEFORE moving to same-fs `trash/`.
    HubTrash,
    /// Node deletes eligible releases and reaps trash entries older than `gc_node_trash_reap_secs`.
    NodeDelete,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProcSnapshot {
    /// Rule 7 (fail-closed): if true, `/proc` had an unreadable PID -> retain ALL releases!
    pub unreadable_pid_detected: bool,
    /// Rule 4: release SHAs referenced by live processes' cwd/exe/maps.
    pub live_release_shas: BTreeSet<String>,
}

impl Default for ProcSnapshot {
    /// FAIL-CLOSED by default: a snapshot nobody filled is treated as "custody unknown" (`unreadable_pid_detected = true`),
    /// so `run_gc` retains every release. A caller that scanned `/proc` and found it readable says so with
    /// `ProcSnapshot::scanned(live)`; a caller that did not scan must not be able to collect
    /// (`_proc_holders`, deploy.py:10830: a doubt retains every release).
    fn default() -> Self {
        Self {
            unreadable_pid_detected: true,
            live_release_shas: BTreeSet::new(),
        }
    }
}

impl ProcSnapshot {
    /// A snapshot from a `/proc` scan that found every PID readable.
    pub fn scanned(live_release_shas: BTreeSet<String>) -> Self {
        Self {
            unreadable_pid_detected: false,
            live_release_shas,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GcMoveRecord {
    pub ts: u64,
    pub sha: String,
    pub channel: Channel,
    pub from_path: String,
    pub to_path: String,
    pub reason: String,
    #[serde(default, flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GcReport {
    pub aborted_unreadable_proc: bool,
    pub retained: BTreeMap<String, Vec<String>>,
    pub moved_to_trash: Vec<String>,
    pub deleted: Vec<String>,
    pub reaped_trash: Vec<String>,
    /// Trash entries past the hold that a custody still names, each with its reasons (the hub's reap only).
    #[serde(default)]
    pub kept_trash: BTreeMap<String, Vec<String>>,
    /// A dry run's releases no custody holds: what a collecting pass would move. Never counted as retained (before 12-13 a
    /// dry run filed them under `retained` as `dry_run:eligible`, and "gen5 gc retained=98" read as nothing to free).
    #[serde(default)]
    pub eligible: Vec<String>,
    /// Disk bytes (allocated blocks, each hard-linked file once) of the releases this pass moved or deleted, or in a dry run
    /// would have: what the pass frees, or frees once the trash shelf is reaped.
    #[serde(default)]
    pub bytes: u64,
}

impl GcReport {
    /// The pass's one-line count, as the door and the scheduled timer print it.
    pub fn summary(&self) -> String {
        format!(
            "retained={} moved={} deleted={} trash_reaped={} trash_kept={} eligible={} bytes={}",
            self.retained.len(),
            self.moved_to_trash.len(),
            self.deleted.len(),
            self.reaped_trash.len(),
            self.kept_trash.len(),
            self.eligible.len(),
            self.bytes
        )
    }
}

/// Disk bytes under `root` (allocated blocks, never following a symlink), counting a hard-linked file once across `seen`.
/// An entry that cannot be read counts nothing: the figure is a report, never a custody input.
fn tree_bytes(root: &Path, seen: &mut BTreeSet<(u64, u64)>) -> u64 {
    use std::os::unix::fs::MetadataExt;
    let mut total = 0u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(path) = stack.pop() {
        let Ok(meta) = fs::symlink_metadata(&path) else { continue };
        if meta.nlink() > 1 && !meta.is_dir() && !seen.insert((meta.dev(), meta.ino())) {
            continue;
        }
        total = total.saturating_add(meta.blocks().saturating_mul(512));
        if meta.is_dir() {
            if let Ok(entries) = fs::read_dir(&path) {
                stack.extend(entries.filter_map(|e| e.ok().map(|e| e.path())));
            }
        }
    }
    total
}

/// Run 7-rule fail-closed GC on `channel`.
///
/// The 7 custody rules:
/// 1. Active `current` symlink target
/// 2. Active `front` symlink target
/// 3. Pinned SHAs (`pins.json` AND the judge's `pins/`, `seats/`, `front-seats/` symlinks)
/// 4. Live process references (`ProcSnapshot::live_release_shas`)
/// 5. Open journal references (`flip-intent`, `restart-pending`, `units-removing`) AND the rollback target
///    (the journal's previous deployed commit — `_gc_held`, deploy.py:10551-10615)
/// 6. Recent count (`gc_keep_recent_count`) or grace window (`gc_grace_age_secs`)
/// 7. Unreadable `/proc` guard (`unreadable_pid_detected == true` -> retain ALL)
///
/// Only a directory whose name is a release sha is a candidate (deploy.py:10549: `_SHA256_HEX`/`_release_name_ok`);
/// a stage directory a crash left behind (`.staging-*`) and a hand-made directory are never collected as releases.
/// GC mutates the estate, so it takes the estate lock for the whole pass.
pub fn run_gc(
    estate_root: &Path,
    channel: Channel,
    mode: GcMode,
    proc_snapshot: &ProcSnapshot,
    settings: &DoorSettings,
    now_secs: u64,
) -> Result<GcReport, ReleaseError> {
    let _lock = EstateLockGuard::acquire(estate_root, settings)?;
    let gen5 = crate::gc_holds::gen5_estate_root(settings);
    let link_roots: Vec<&Path> = gen5.as_deref().into_iter().collect();
    run_gc_locked(estate_root, channel, mode, proc_snapshot, settings, now_secs, GcScope { gen5_holds: None, link_roots: &link_roots })
}

/// What a gc pass over the Gen5 estate did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Gen5Gc {
    /// A follow tick or a hand mint holds `follow.lock`; the next pass collects.
    Busy(String),
    Ran(GcReport),
}

/// The door's gc over the Gen5 follower's estate (`gen5_estate_root`): its `releases/<sha>` under the same 7 rules and
/// census as the door's channels, plus what only the follower records (`gc_holds::gen5_holds`: `live`, an armed watch's
/// release and its pre-flip one, a pending activation's ends, a top-level estate link). It runs under `follow.lock`, the
/// lock every Gen5 mint takes, so a release mid-stage is never read; a held lock skips the pass. A moved release
/// is rebuilt by the follower from its commit if it is ever wanted again (`follow_in` builds a missing `releases/<sha>`).
pub fn run_gen5_gc(
    gen5_root: &Path,
    door_estate: &Path,
    mode: GcMode,
    proc_snapshot: &ProcSnapshot,
    settings: &DoorSettings,
    now_secs: u64,
) -> Result<Gen5Gc, ReleaseError> {
    let _follow = match fleetd_infra::fs::LockGuard::try_exclusive(&gen5_root.join("follow.lock")) {
        Ok(g) => g,
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
            return Ok(Gen5Gc::Busy(format!("{} is held (a follow tick or mint)", gen5_root.join("follow.lock").display())))
        }
        Err(e) => return Err(ReleaseError::Io(e)),
    };
    let holds = crate::gc_holds::gen5_holds(gen5_root, settings.release_sha_hex_len)?;
    let _lock = EstateLockGuard::acquire(gen5_root, settings)?;
    run_gc_locked(gen5_root, Channel::Prod, mode, proc_snapshot, settings, now_secs, GcScope { gen5_holds: Some(&holds), link_roots: &[door_estate] }).map(Gen5Gc::Ran)
}

/// Resolve GC keep-N as gen3 `scripts/deploy.py::_keep_n` did: `$FLEET_RELEASE_KEEP_N` for one run, else the host's
/// `door.gc_keep_n` (`fleet settings set`, through its `--until`), else `settings.gc_keep_recent_count`, whose default is
/// the catalog's (3). Invalid or negative values refuse fail-closed. Before 12-11 gen5 never read `door.gc_keep_n`.
fn effective_gc_keep_n(settings: &DoorSettings) -> Result<usize, ReleaseError> {
    match std::env::var("FLEET_RELEASE_KEEP_N") {
        Err(std::env::VarError::NotPresent) => match crate::gc_holds::door_setting_override(settings, "door.gc_keep_n")? {
            None => Ok(settings.gc_keep_recent_count),
            Some(v) => v
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .ok_or_else(|| ReleaseError::Usage(format!("invalid door.gc_keep_n value: {v}"))),
        },
        Ok(raw) => raw
            .trim()
            .parse::<usize>()
            .map_err(|_| ReleaseError::Usage(format!("invalid keep-N value: {raw:?}"))),
        Err(_) => Err(ReleaseError::Usage("invalid keep-N value (non-UTF-8)".to_owned())),
    }
}

/// What a pass reads beyond its own estate: the Gen5 follower's holds (its folder's pass only) and the other estates
/// whose links can name one of its releases (`gc_holds::collect_census`).
#[derive(Clone, Copy)]
struct GcScope<'a> {
    gen5_holds: Option<&'a BTreeMap<String, Vec<String>>>,
    link_roots: &'a [&'a Path],
}

/// `run_gc`'s body, for a caller holding the estate lock (a node's collect, deploy.py:10551 `_gc_held`).
fn run_gc_locked(
    estate_root: &Path,
    channel: Channel,
    mode: GcMode,
    proc_snapshot: &ProcSnapshot,
    settings: &DoorSettings,
    now_secs: u64,
    scope: GcScope<'_>,
) -> Result<GcReport, ReleaseError> {
    let GcScope { gen5_holds, link_roots } = scope;
    let no_holds = BTreeMap::new();
    let extra_holds = gen5_holds.unwrap_or(&no_holds);
    let keep_n = effective_gc_keep_n(settings)?;
    let channel_root = channel.releases_root(estate_root, settings);
    let sha_len = settings.release_sha_hex_len;
    let mut candidates: Vec<(String, PathBuf, Option<u64>)> = Vec::new();
    if channel_root.is_dir() {
        for entry in fs::read_dir(&channel_root)? {
            let entry = entry?;
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let name = match path.file_name().and_then(|n| n.to_str()) {
                Some(n) if !n.starts_with('.') => n.to_owned(),
                _ => continue,
            };
            // A release is a directory NAMED a release sha. A hand-made directory, or one a human named for a rollback
            // copy, is not a release and is never collected (deploy.py:10549, `_release_name_ok`).
            if !is_release_name(&name, sha_len) {
                continue;
            }
            // Keep unreadable/corrupt timestamps distinct (None) from real times; never substitute `now_secs`, or they
            // would sort to the top of keep-N forever.
            let minted_at = read_manifest_minted_at(&path, settings);
            candidates.push((name, path, minted_at));
        }
    }
    // Newest first by minted_at (Some(ts) descending before None), tie-break by sha descending. A release with no readable
    // mint time sorts BELOW every dated release, so a corrupt manifest can never shield itself at the top of keep-N.
    candidates.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| b.0.cmp(&a.0)));

    let mut report = GcReport {
        aborted_unreadable_proc: false,
        retained: BTreeMap::new(),
        moved_to_trash: Vec::new(),
        deleted: Vec::new(),
        reaped_trash: Vec::new(),
        kept_trash: BTreeMap::new(),
        eligible: Vec::new(),
        bytes: 0,
    };
    let mut seen_inodes = BTreeSet::new();

    // A stage a crash left behind is not a release, so it falls under no custody rule: reap it on every mutating pass,
    // BEFORE the Rule-7 fail-closed return, so litter does not survive just because `/proc` was unreadable.
    if mode != GcMode::DryRun {
        reap_stage_litter(&channel_root, settings, &mut report)?;
    }

    let trash_root = estate_root.join(&settings.trash_dir);
    // A node deletes what it collects and nothing on a node empties its trash, so its own shelf is reaped here too; that
    // is custody-independent cleanup, not live-release collection, so it too runs before the Rule-7 return.
    if mode == GcMode::NodeDelete {
        reap_trash(&trash_root, settings, now_secs, settings.gc_node_trash_reap_secs, &|_, _| Vec::new(), &mut report)?;
    }

    // Rule 7: unreadable /proc PID -> fail-closed, retain ALL (`custody-unknown`).
    if proc_snapshot.unreadable_pid_detected {
        report.aborted_unreadable_proc = true;
        for (sha, _, _) in &candidates {
            report
                .retained
                .entry(sha.clone())
                .or_default()
                .extend(["rule7:unreadable_proc".to_owned(), "custody-unknown".to_owned()]);
        }
        return Ok(report);
    }

    let census = crate::gc_holds::collect_census(estate_root, &channel_root, settings, link_roots)?;

    let current_sha = resolve_link_sha(&channel.current_link(estate_root, settings), &channel_root);
    let front_sha = resolve_link_sha(&channel.front_link(estate_root, settings), &channel_root);
    // Rule 3: pins from BOTH shapes — this crate's `pins.json` map AND the judge's symlink pins in pins/, seats/ and
    // front-seats/ (deploy.py:10607-10617, `_link_release_target`). A seat pinned in the judge's shape protects its release.
    let mut pinned: BTreeSet<String> = load_pins(estate_root, settings)?.pins.into_keys().collect();
    pinned.extend(census.pin_links.iter().cloned());

    let journal_entries = read_journal(&estate_root.join(&settings.journal_filename))?;
    let reduced = reduce_journal(&journal_entries);
    let mut journal_protected = BTreeSet::new();
    for e in reduced
        .open_flip_intents
        .iter()
        .chain(reduced.open_restart_pending.iter())
        .chain(reduced.open_units_removing.iter())
    {
        journal_protected.insert(e.to_sha.clone());
        if let Some(f) = &e.from_sha {
            journal_protected.insert(f.clone());
        }
    }
    // Rule 5, second half: the ROLLBACK TARGET — the last completed deploy's previous commit (`_journal_state`'s
    // `previous`, deploy.py:2322-2352). It survives the flip-intent being closed at restart-pending, which is exactly the
    // window rule 5's open rows miss after a normal deploy (deploy.py:10664 "journal-previous").
    let (_journal_current, journal_previous) = journal_positions(&journal_entries, channel);
    if let Some(prev) = &journal_previous {
        journal_protected.insert(prev.clone());
    }

    // Rule 6: the keep-N window holds only DATED releases. An unreadable-time release is never in `recent_set`, so it is
    // evictable; and the window is filled from dated releases only, so a corrupt dir cannot displace a real one.
    let recent_set: BTreeSet<String> = candidates
        .iter()
        .filter(|(_, _, minted_at)| minted_at.is_some())
        .take(keep_n)
        .map(|(sha, _, _)| sha.clone())
        .collect();

    // Kept-pair protection (gen3 `_gc_held`: a kept release's old half stays with it).
    let mut kept_for_pairs: BTreeSet<String> = pinned.union(&recent_set).cloned().collect();
    for s in [&current_sha, &front_sha, &journal_previous].into_iter().flatten() {
        kept_for_pairs.insert(s.clone());
    }
    kept_for_pairs.extend(extra_holds.keys().cloned());
    kept_for_pairs.extend(census.link_holds.keys().cloned());
    let held_old = crate::gc_holds::held_old_halves(&candidates, &kept_for_pairs, settings)?;

    let moves_ledger = estate_root.join(&settings.gc_moves_filename);

    for (sha, path, minted_at) in candidates {
        let release_str = path.display().to_string();
        let release_real = fs::canonicalize(&path)
            .unwrap_or_else(|_| path.clone())
            .display()
            .to_string();
        let mut reasons = Vec::new();
        if current_sha.as_deref() == Some(sha.as_str()) {
            reasons.push("rule1:active_current".to_owned());
            reasons.push("current".to_owned());
        }
        if front_sha.as_deref() == Some(sha.as_str()) {
            reasons.push("rule2:active_front".to_owned());
            if current_sha.as_deref() != Some(sha.as_str()) {
                reasons.push("front".to_owned());
            }
        }
        if let Some(holder) = held_old.get(&sha) {
            reasons.push(old_half_reason(holder));
        }
        if pinned.contains(&sha) {
            reasons.push("rule3:pinned".to_owned());
            reasons.push("pinned".to_owned());
        }
        if let Some(seat_why) = census.seat_holds.get(&sha) {
            reasons.push(seat_why.clone());
        }
        if let Some(link) = census.link_holds.get(&sha) {
            reasons.push(link.clone());
        }
        if let Some(why) = extra_holds.get(&sha) {
            reasons.extend(why.iter().cloned());
        }
        if proc_snapshot.live_release_shas.contains(&sha) {
            reasons.push("rule4:live_proc".to_owned());
            reasons.push("live-process".to_owned());
        }
        if journal_protected.contains(&sha) {
            if journal_previous.as_deref() == Some(sha.as_str()) {
                reasons.push("rule5:journal_previous".to_owned());
                reasons.push("journal-previous".to_owned());
            } else {
                reasons.push("rule5:open_journal".to_owned());
            }
        }
        let in_grace = minted_at
            .map(|ts| now_secs.saturating_sub(ts) < settings.gc_grace_age_secs)
            .unwrap_or(false);
        if recent_set.contains(&sha) {
            reasons.push("rule6:recent_or_grace".to_owned());
            reasons.push("keep-N".to_owned());
        } else if in_grace {
            reasons.push("rule6:recent_or_grace".to_owned());
        }
        let text_hit = |blobs: &[String]| {
            blobs
                .iter()
                .any(|t| t.contains(&release_str) || t.contains(&release_real))
        };
        if text_hit(&census.settings_blobs) {
            reasons.push("settings-reference".to_owned());
        }
        if text_hit(&census.unit_blobs) || census.unit_shas.contains(&sha) {
            reasons.push("unit-file".to_owned());
        }
        if text_hit(&census.git_hook_blobs) {
            reasons.push("git-hook".to_owned());
        }
        if text_hit(&census.overlay_blobs) {
            reasons.push("incident-overlay".to_owned());
        }
        if census.rollback_links.iter().any(|link| {
            crate::gc_holds::path_names_release(link, &release_str)
                || crate::gc_holds::path_names_release(link, &release_real)
        }) {
            reasons.push("rollback-record".to_owned());
        }

        if !reasons.is_empty() {
            report.retained.insert(sha, reasons);
            continue;
        }

        match mode {
            GcMode::DryRun => {
                report.bytes = report.bytes.saturating_add(tree_bytes(&path, &mut seen_inodes));
                report.eligible.push(sha);
            }
            GcMode::HubTrash => {
                report.bytes = report.bytes.saturating_add(tree_bytes(&path, &mut seen_inodes));
                fs::create_dir_all(&trash_root)?;
                // The judge's trash shape: `<name>.<time_ns>` (deploy.py:10221), so a node's reap finds the stamp.
                let dst = trash_root.join(trash_entry_name(&sha, now_secs));
                let move_rec = GcMoveRecord {
                    ts: now_secs,
                    sha: sha.clone(),
                    channel,
                    from_path: path.display().to_string(),
                    to_path: dst.display().to_string(),
                    reason: "gc_eligible_hub_trash".to_owned(),
                    extra: gen5_holds
                        .map(|_| BTreeMap::from([("estate".to_owned(), serde_json::Value::from("gen5"))]))
                        .unwrap_or_default(),
                };
                // CRITICAL invariant: append gc-moves.jsonl BEFORE moving!
                append_jsonl_line(&moves_ledger, &move_rec)?;
                // Moving a sealed (chmod a-w) directory across parents updates its `..` entry,
                // which requires owner-write on the directory itself during rename.
                let orig_mode = fs::symlink_metadata(&path)?.permissions().mode();
                fs::set_permissions(&path, fs::Permissions::from_mode(orig_mode | 0o200))?;
                fs::rename(&path, &dst)?;
                fs::set_permissions(&dst, fs::Permissions::from_mode(orig_mode))?;
                report.moved_to_trash.push(sha);
            }
            GcMode::NodeDelete => {
                report.bytes = report.bytes.saturating_add(tree_bytes(&path, &mut seen_inodes));
                unseal_tree_for_removal(&path)?;
                fs::remove_dir_all(&path)?;
                report.deleted.push(sha);
            }
        }
    }

    // The hub drains its own shelf past the hold, under the census this pass just read: a trash entry whose release a
    // custody still names (current, front, a pin, a seat, the journal, a live process, a unit, setting, hook, overlay or
    // rollback record naming its trash path) is kept. A node reaped its shelf above, before Rule 7.
    if mode == GcMode::HubTrash {
        let held = |name: &str, path: &Path| -> Vec<String> {
            let sha = name.get(..sha_len).filter(|s| is_release_name(s, sha_len)).unwrap_or("");
            let mut why = Vec::new();
            for (hit, label) in [
                (current_sha.as_deref() == Some(sha), "current"),
                (front_sha.as_deref() == Some(sha), "front"),
                (pinned.contains(sha), "pinned"),
                (census.seat_holds.contains_key(sha), "seat"),
                (journal_protected.contains(sha), "journal"),
                (proc_snapshot.live_release_shas.contains(sha), "live-process"),
                (census.unit_shas.contains(sha), "unit-file"),
                (extra_holds.contains_key(sha), "gen5-hold"),
                (census.link_holds.contains_key(sha), "link"),
            ] {
                if hit && !sha.is_empty() {
                    why.push(label.to_owned());
                }
            }
            let shown = path.display().to_string();
            let named = |blobs: &[String]| blobs.iter().any(|t| t.contains(&shown));
            for (blobs, label) in [
                (&census.settings_blobs, "settings-reference"),
                (&census.unit_blobs, "unit-file"),
                (&census.git_hook_blobs, "git-hook"),
                (&census.overlay_blobs, "incident-overlay"),
            ] {
                if named(blobs) && !why.iter().any(|w| w == label) {
                    why.push(label.to_owned());
                }
            }
            if census.rollback_links.iter().any(|link| crate::gc_holds::path_names_release(link, &shown)) {
                why.push("rollback-record".to_owned());
            }
            why
        };
        reap_trash(&trash_root, settings, now_secs, settings.gc_hub_trash_hold_secs, &held, &mut report)?;
    }

    Ok(report)
}

/// Reap a gc trash shelf: an entry moved there more than `hold_secs` ago is deleted, by the move-time stamp on its name
/// (judge `<name>.<time_ns>`, deploy.py:10216; this crate's older `<sha>-<ts>`), else its mtime is not trusted and it is
/// left; an entry `held` names a custody for is kept, its reasons in `report.kept_trash`. A node deletes what it collects
/// and nothing on a node empties its trash (deploy.py:10261 `_reap_node_trash`), so it reaps with no custody, even when
/// `/proc` was unreadable. The hub moves what it collects onto this shelf and its pass drains it past
/// `gc_hub_trash_hold_secs` under the collect's own census (gen3 a672ed4703 `_reap_trash`): 12-07 to 12-11 the hub's
/// shelf only grew, since the port reaped a node's and nothing reaped the hub's.
fn reap_trash(
    trash_root: &Path,
    settings: &DoorSettings,
    now_secs: u64,
    hold_secs: u64,
    held: &dyn Fn(&str, &Path) -> Vec<String>,
    report: &mut GcReport,
) -> Result<(), ReleaseError> {
    if !trash_root.is_dir() {
        return Ok(());
    }
    for entry in fs::read_dir(trash_root)? {
        let entry = entry?;
        let path = entry.path();
        let name = match path.file_name().and_then(|n| n.to_str()) {
            Some(n) => n.to_owned(),
            None => continue,
        };
        let Some(stamp) = trash_stamp(&name, settings) else { continue };
        if now_secs.saturating_sub(stamp) < hold_secs {
            continue;
        }
        let reasons = held(&name, &path);
        if !reasons.is_empty() {
            report.kept_trash.insert(name, reasons);
            continue;
        }
        unseal_tree_for_removal(&path)?;
        if path.is_dir() {
            fs::remove_dir_all(&path)?;
        } else {
            fs::remove_file(&path)?;
        }
        report.reaped_trash.push(name);
    }
    Ok(())
}

/// Is `name` a release directory name: exactly `sha_len` lowercase hex digits.
pub(crate) fn is_release_name(name: &str, sha_len: usize) -> bool {
    name.len() == sha_len && name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The trash entry name `<name>.<time_ns>` the judge writes (deploy.py:10221 `_move_to_trash`). `now_secs` is this
/// crate's clock, in seconds; the judge's is nanoseconds, and the reap divides by 1e9, so the stamp is written in the
/// same unit here.
fn trash_entry_name(name: &str, now_secs: u64) -> String {
    format!("{name}.{}", now_secs as u128 * 1_000_000_000)
}

/// Read a trash entry's move-time stamp, if it carries one: the digits after the last '.', 13-20 of them (a judge
/// nanosecond stamp), else this crate's older trailing `-<secs>` suffix. `None` means the name carries no stamp.
fn trash_stamp(name: &str, settings: &DoorSettings) -> Option<u64> {
    if let Some((_, digits)) = name.rsplit_once('.') {
        if digits.len() >= settings.trash_stamp_digits_min
            && digits.len() <= settings.trash_stamp_digits_max
            && digits.bytes().all(|b| b.is_ascii_digit())
        {
            // Nanoseconds -> seconds, as the judge's reap does (`_TRASH_STAMP` / 1e9).
            return digits.parse::<u128>().ok().map(|ns| (ns / 1_000_000_000) as u64);
        }
    }
    // This crate's older `<sha>-<ts>` shape: only the trailing dash field, and only if it parses as seconds.
    name.rsplit_once('-')
        .and_then(|(_, ts)| ts.parse::<u64>().ok())
        .filter(|_| name.len() > settings.release_sha_hex_len)
}

/// Reap the stage directories a crashed mint left under the releases dir (`.staging-*`), so litter never accumulates.
fn reap_stage_litter(
    channel_root: &Path,
    settings: &DoorSettings,
    report: &mut GcReport,
) -> Result<(), ReleaseError> {
    if !channel_root.is_dir() {
        return Ok(());
    }
    for entry in fs::read_dir(channel_root)? {
        let entry = entry?;
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if settings.mint_stage_prefixes.iter().any(|p| name.starts_with(p.as_str())) {
            unseal_tree_for_removal(&path)?;
            fs::remove_dir_all(&path)?;
            report.reaped_trash.push(name.to_owned());
        }
    }
    Ok(())
}

fn read_manifest_minted_at(release_dir: &Path, settings: &DoorSettings) -> Option<u64> {
    let bytes = fs::read(release_dir.join(&settings.manifest_filename)).ok()?;
    let m: ArtifactManifest = serde_json::from_slice(&bytes).ok()?;
    Some(m.minted_at)
}

// ---------------------------------------------------------------------------
// Companion ops: start-rehearsal, front-swap-meter, drain-calls, node-release
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrontSwapMeter {
    pub sha: String,
    pub duration_ms: u64,
    pub budget_ms: u64,
    pub within_budget: bool,
}

pub fn measure_front_swap(sha: &str, duration_ms: u64, settings: &DoorSettings) -> FrontSwapMeter {
    FrontSwapMeter {
        sha: sha.to_owned(),
        duration_ms,
        budget_ms: settings.front_swap_budget_ms,
        within_budget: duration_ms <= settings.front_swap_budget_ms,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DrainCallsOutcome {
    Drained,
    Waiting { active_calls: usize },
    TimedOut { active_calls: usize },
}

pub fn evaluate_drain_calls(
    active_calls: usize,
    elapsed_secs: u64,
    settings: &DoorSettings,
) -> DrainCallsOutcome {
    if active_calls == 0 {
        return DrainCallsOutcome::Drained;
    }
    if elapsed_secs >= settings.drain_calls_timeout_secs {
        return DrainCallsOutcome::TimedOut { active_calls };
    }
    DrainCallsOutcome::Waiting { active_calls }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NodeReleasePhase {
    Pull,
    Resident,
    Collect,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NodeReleaseState {
    pub pulled_sha: Option<String>,
    pub resident_sha: Option<String>,
    pub last_collected_at: Option<u64>,
    #[serde(default, flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

/// Execute `node_release` (`pull` / `resident` / `collect`) state transition.
///
/// A node's `collect` is the door's release gc run on the node's estate after a follow moved it (node_release.py
/// `collect` -> `deploy._gc_held`), so it only has meaning once a resident is installed and running a release. Collecting
/// with nothing resident would mark a node collected that never ran a release; it refuses instead.
pub fn run_node_release(
    estate_root: &Path,
    phase: NodeReleasePhase,
    sha: Option<&str>,
    settings: &ReleaseSettings,
    now_secs: u64,
) -> Result<NodeReleaseState, ReleaseError> {
    let _lock = EstateLockGuard::acquire(estate_root, &settings.door)?;
    let state_path = estate_root.join(&settings.door.node_state_filename);
    let mut state: NodeReleaseState = if state_path.exists() {
        serde_json::from_slice(&fs::read(&state_path)?)?
    } else {
        NodeReleaseState {
            pulled_sha: None,
            resident_sha: None,
            last_collected_at: None,
            extra: BTreeMap::new(),
        }
    };

    match phase {
        NodeReleasePhase::Pull => {
            let target = sha.ok_or_else(|| ReleaseError::Usage("pull requires sha".to_owned()))?;
            validate_sha(target, settings.sha_hex_len)?;
            let dir = Channel::Prod
                .releases_root(estate_root, &settings.door)
                .join(target);
            verify_artifact(&dir, None, &settings.door)?;
            state.pulled_sha = Some(target.to_owned());
        }
        NodeReleasePhase::Resident => {
            let target = sha
                .or(state.pulled_sha.as_deref())
                .ok_or_else(|| ReleaseError::Blocked("no pulled release to activate".to_owned()))?;
            validate_sha(target, settings.sha_hex_len)?;
            state.resident_sha = Some(target.to_owned());
        }
        NodeReleasePhase::Collect => {
            // A collect runs the door's release gc over the resident's release after a follow moved the node. With no
            // resident there is nothing to collect over, so the collect records NOTHING (leaves `last_collected_at` as
            // it was). Marking a bare node collected would claim a collect that never had a release to judge.
            if state.resident_sha.is_some() {
                state.last_collected_at = Some(now_secs);
            }
        }
    }

    atomic_write_file(&state_path, &serde_json::to_vec_pretty(&state)?)?;
    Ok(state)
}

/// Dispatch any `DoorCommand` verb.
pub fn run_door_command(
    estate_root: &Path,
    cmd: DoorCommand,
    settings: &ReleaseSettings,
    now_secs: u64,
) -> Result<CommandOutput, ReleaseError> {
    match cmd {
        DoorCommand::Mint {
            source_dir,
            sha,
            channel,
        } => {
            let (dir, manifest) =
                mint_and_seal(estate_root, &source_dir, &sha, channel, None, settings, now_secs)?;
            Ok(CommandOutput::ok(
                format!("minted {} at {}", manifest.sha, dir.display()),
                Some(serde_json::to_value(&manifest)?),
            ))
        }
        DoorCommand::Deploy {
            sha,
            channel,
            gates,
        } => {
            let outcome = atomic_flip(estate_root, channel, &sha, &gates, false, settings, now_secs)?;
            Ok(CommandOutput::ok(
                format!("flipped {} -> {}", channel.as_str(), outcome.to_sha),
                Some(serde_json::to_value(&outcome)?),
            ))
        }
        DoorCommand::Hotfix {
            sha,
            channel,
            reason,
            gates,
        } => {
            let outcome = atomic_flip(estate_root, channel, &sha, &gates, true, settings, now_secs)?;
            Ok(CommandOutput::ok(
                format!("hotfix {} -> {} ({reason})", channel.as_str(), outcome.to_sha),
                Some(serde_json::to_value(&outcome)?),
            ))
        }
        DoorCommand::Promote { sha } => {
            let dir = promote(estate_root, &sha, settings, now_secs)?;
            Ok(CommandOutput::ok(
                format!("promoted {sha} to {}", dir.display()),
                Some(serde_json::json!({ "sha": sha, "path": dir.display().to_string() })),
            ))
        }
        DoorCommand::Rollback {
            channel,
            target_sha,
            expected_front,
        } => {
            let outcome = rollback(
                estate_root,
                channel,
                &target_sha,
                expected_front.as_deref(),
                settings,
                now_secs,
            )?;
            Ok(CommandOutput::ok(
                format!("rolled back {} -> {}", channel.as_str(), outcome.to_sha),
                Some(serde_json::to_value(&outcome)?),
            ))
        }
        DoorCommand::StatusAll => {
            let (pc, pf) = (read_link_sha(&Channel::Prod.current_link(estate_root, &settings.door)), read_link_sha(&Channel::Prod.front_link(estate_root, &settings.door)));
            let (sc, sf) = (read_link_sha(&Channel::Staging.current_link(estate_root, &settings.door)), read_link_sha(&Channel::Staging.front_link(estate_root, &settings.door)));
            let (hold, pins) = (load_hold(estate_root, &settings.door)?, load_pins(estate_root, &settings.door)?);
            let val = serde_json::json!({ "production": { "current": pc, "front": pf }, "staging": { "current": sc, "front": sf }, "hold": hold.reason, "pins": pins.pins });
            Ok(CommandOutput::ok(
                format!("channel=production current={} front={}\nchannel=staging current={} front={}", pc.as_deref().unwrap_or("<none>"), pf.as_deref().unwrap_or("<none>"), sc.as_deref().unwrap_or("<none>"), sf.as_deref().unwrap_or("<none>")),
                Some(val),
            ))
        }
        DoorCommand::Status { channel } => {
            let current = read_link_sha(&channel.current_link(estate_root, &settings.door));
            let front = read_link_sha(&channel.front_link(estate_root, &settings.door));
            let hold = load_hold(estate_root, &settings.door)?;
            let pins = load_pins(estate_root, &settings.door)?;
            let val = serde_json::json!({
                "channel": channel.as_str(),
                "current": current,
                "front": front,
                "hold": hold.reason,
                "pins": pins.pins,
            });
            Ok(CommandOutput::ok(
                format!(
                    "channel={} current={} front={}",
                    channel.as_str(),
                    current.as_deref().unwrap_or("<none>"),
                    front.as_deref().unwrap_or("<none>")
                ),
                Some(val),
            ))
        }
        DoorCommand::Ledger => {
            // Read in both dialects (a judge row or a crate row), tolerating an unparsable line so a legacy or
            // judge-written journal is readable (B7).
            let entries = read_journal(&estate_root.join(&settings.door.journal_filename))?;
            Ok(CommandOutput::ok(
                format!("{} journal entries", entries.len()),
                Some(serde_json::to_value(&entries)?),
            ))
        }
        DoorCommand::Hold { reason, clear } => {
            let next = if clear { None } else { reason };
            let state = set_hold(estate_root, next, &settings.door, now_secs)?;
            Ok(CommandOutput::ok(
                format!("hold={}", state.reason.as_deref().unwrap_or("<cleared>")),
                Some(serde_json::to_value(&state)?),
            ))
        }
        DoorCommand::Promotion => {
            let staging = read_link_sha(&Channel::Staging.current_link(estate_root, &settings.door));
            let prod = read_link_sha(&Channel::Prod.current_link(estate_root, &settings.door));
            Ok(CommandOutput::ok(
                format!(
                    "staging={} prod={}",
                    staging.as_deref().unwrap_or("<none>"),
                    prod.as_deref().unwrap_or("<none>")
                ),
                Some(serde_json::json!({ "staging": staging, "prod": prod })),
            ))
        }
        DoorCommand::Pin { sha, reason } => {
            let pins = pin_release(estate_root, &sha, &reason, settings)?;
            Ok(CommandOutput::ok(
                format!("pinned {sha}"),
                Some(serde_json::to_value(&pins)?),
            ))
        }
        DoorCommand::Unpin { sha } => {
            let pins = unpin_release(estate_root, &sha, settings)?;
            Ok(CommandOutput::ok(
                format!("unpinned {sha}"),
                Some(serde_json::to_value(&pins)?),
            ))
        }
        DoorCommand::SeatPin { seat, target, reason, actor, dry_run } => {
            let out = seat_pin(estate_root, &seat, &target, reason.as_deref(), actor.as_deref(), dry_run, settings, now_secs)?;
            Ok(CommandOutput::ok(
                format!(
                    "{}seat-pin {seat} -> {} (resolves {}; was {})",
                    if dry_run { "WOULD " } else { "" },
                    out.now.as_deref().unwrap_or("-"),
                    out.resolves.as_deref().unwrap_or("-"),
                    out.was.as_deref().unwrap_or("unpinned")
                ),
                Some(serde_json::to_value(&out)?),
            ))
        }
        DoorCommand::SeatUnpin { seat, actor, dry_run } => {
            let out = seat_unpin(estate_root, &seat, actor.as_deref(), dry_run, settings, now_secs)?;
            let said = match (&out.was, &out.now) {
                (_, Some(prior)) => format!("seat-unpin {seat}: put back its prior pin {prior} (was {})", out.was.as_deref().unwrap_or("unpinned")),
                (Some(was), None) => format!("seat-unpin {seat}: removed the pin to {was}; its hook runs front"),
                (None, None) => format!("seat-unpin {seat}: no pin"),
            };
            let said = if dry_run { format!("WOULD {said}") } else { said };
            Ok(CommandOutput::ok(said, Some(serde_json::to_value(&out)?)))
        }
        DoorCommand::StartRehearsal { sha, channel } => {
            validate_sha(&sha, settings.sha_hex_len)?;
            // Gen3's `start-rehearsal` is `scripts/start_rehearsal.py`: the CANDIDATE's own fleetd opens a private
            // copy of this host's store (deploy.py `_start_rehearsal`, `_do_start_rehearsal`), selects nothing and
            // journals nothing. Verifying the sealed artifact is NOT that rehearsal: on 11-12 the door selected a
            // release whose store OPENING failed and every start of it died for 13 minutes while the artifact verified
            // fine. So this runs the candidate's rehearsal program and reports its real exit; a candidate that ships
            // none refuses by name rather than answering "ok" for a check nobody ran.
            let release_dir = channel.releases_root(estate_root, &settings.door).join(&sha);
            if !release_dir.is_dir() {
                return Err(ReleaseError::NotFound(format!(
                    "release {sha} not found in channel {}",
                    channel.as_str()
                )));
            }
            match crate::probes::run_start_rehearsal_for(&release_dir, settings) {
                Some(true) => Ok(CommandOutput::ok(
                    format!("start-rehearsal ok for {sha}"),
                    Some(serde_json::json!({ "sha": sha, "rehearsed": true })),
                )),
                Some(false) => Err(ReleaseError::GateFailed {
                    gate: "start-rehearsal".to_owned(),
                    detail: format!(
                        "the release {sha}'s own fleetd could not start on a private copy of this host's store \
                         (start-rehearsal reported a failure)"
                    ),
                }),
                None => Err(ReleaseError::Blocked(format!(
                    "start-rehearsal cannot run: the release {sha} ships no start-rehearsal program \
                     ({} relative to the release root or configured absolute), and verifying the sealed artifact is \
                     not that rehearsal. Nothing ran",
                    settings.door.gate_start_rehearsal_rel
                ))),
            }
        }
        DoorCommand::RestartResidents { units: unit_list } => do_restart_residents(estate_root, &unit_list, None, None, settings),
        DoorCommand::RestartResidentsPaced { units: unit_list, live_jobs, batch_size } => {
            do_restart_residents(estate_root, &unit_list, live_jobs, batch_size, settings)
        }
        DoorCommand::HandRollback { channel, target_sha, actor, reason } => {
            let outcome = hand_rollback(estate_root, channel, &target_sha, &actor, &reason, settings, now_secs)?;
            Ok(CommandOutput::ok(format!("hand-rolled back {} -> {} (actor={actor})", channel.as_str(), outcome.to_sha), Some(serde_json::to_value(&outcome)?)))
        }
        DoorCommand::RollbackHold { channel, target_sha, reason, expires_at, clear } => {
            if clear {
                let cleared = crate::canary::clear_rollback_hold(estate_root, &settings.canary)?;
                Ok(CommandOutput::ok(format!("rollback-hold cleared={cleared}"), Some(serde_json::json!({ "cleared": cleared }))))
            } else {
                let hold = crate::canary::set_rollback_hold(estate_root, channel, target_sha.as_deref(), reason.as_deref().unwrap_or(""), expires_at, settings, now_secs)?;
                Ok(CommandOutput::ok(format!("rollback-hold set for {} ({})", hold.target_sha, hold.reason), Some(serde_json::to_value(&hold)?)))
            }
        }
        DoorCommand::ForkWatch { channel, forks_per_sec } => {
            let val = crate::canary::check_fork_watch(estate_root, channel, forks_per_sec, &settings.canary, now_secs)?;
            Ok(CommandOutput::ok(format!("fork-watch status={}", val["status"].as_str().unwrap_or("unknown")), Some(val)))
        }
        DoorCommand::SettingCanaryOpen { key, old_value, new_value, actor, reason, incarnation, release_sha } => {
            let arm = crate::canary::open_setting_canary(estate_root, &key, old_value, new_value, &actor, &reason, release_sha.as_deref(), &incarnation, settings, now_secs)?;
            Ok(CommandOutput::ok(format!("setting canary opened for {} ({} -> {}, deadline={})", arm.key, arm.previous_value, arm.new_value, arm.deadline), Some(serde_json::to_value(&arm)?)))
        }
        DoorCommand::SettingCanaryTick { settings_file } => {
            let (arm, msg) = crate::canary::tick_setting_canary(estate_root, settings_file.as_deref(), settings, now_secs)?;
            Ok(CommandOutput::ok(msg, Some(serde_json::to_value(&arm)?)))
        }
        DoorCommand::SettingCanaryStatus => {
            let val = crate::canary::setting_canary_status(estate_root, &settings.canary)?;
            Ok(CommandOutput::ok("setting canary status", Some(val)))
        }
        DoorCommand::DrainCalls {
            active_calls,
            elapsed_secs,
        } => {
            let outcome = evaluate_drain_calls(active_calls, elapsed_secs, &settings.door);
            Ok(CommandOutput::ok(
                format!("drain-calls: {outcome:?}"),
                Some(serde_json::to_value(&outcome)?),
            ))
        }
        DoorCommand::Gc {
            channel,
            mode,
            proc_snapshot,
        } => {
            let report = run_gc(
                estate_root,
                channel,
                mode,
                &proc_snapshot,
                &settings.door,
                now_secs,
            )?;
            Ok(CommandOutput::ok(
                format!("gc {}", report.summary()),
                Some(serde_json::to_value(&report)?),
            ))
        }
        DoorCommand::InstallUnits { channel, sha, scope, unit_dir } => {
            do_unit_door(estate_root, channel, &sha, scope.as_deref(), unit_dir, None, settings)
        }
        DoorCommand::GateUnits { channel, sha, scope, unit_dir, bed } => {
            do_unit_door(estate_root, channel, &sha, scope.as_deref(), unit_dir, Some(bed), settings)
        }
        DoorCommand::InstallLandResident { dest_key, repo_dir, queue_dir, unit_dir, tmpdir, enable_boot } => {
            let width = units::land_resident_width(&settings.door.fab_settings_path, now_secs)?;
            let mut spec = units::LandResidentUnitSpec::new(dest_key, repo_dir, queue_dir, &settings.units);
            spec.land_env = units::land_resident_env(width);
            spec.tmpdir = tmpdir;
            let dir = unit_dir.unwrap_or_else(|| estate_root.join("systemd").join("user"));
            let installed = units::install_land_resident_unit(&spec, &dir, enable_boot, &settings.units)?;
            Ok(CommandOutput::ok(
                installed.switches.iter().fold(
                    format!("land-resident installed unit={} path={}", installed.unit_name, installed.unit_path.display()),
                    |said, line| format!("{said}\n{line}"),
                ),
                Some(serde_json::to_value(&installed)?),
            ))
        }
        DoorCommand::BoxWeight { apply, settings_file, unit_dir } => {
            let sf = settings_file.unwrap_or_else(|| PathBuf::from(crate::probes::resolve_settings_path(&settings.door.fleet_settings_path, "FLEET_HOME", ".fleet")));
            let ud = unit_dir.unwrap_or_else(|| PathBuf::from(crate::probes::resolve_unit_dir(&settings.door.unit_dir)));
            let out = crate::boxweight::serve_door(apply, &sf, &ud);
            let exit_code = if out.rc == 0 { crate::ExitCode::Ok } else { crate::ExitCode::Err };
            Ok(CommandOutput::with_exit(exit_code, out.lines.join("\n"), "", Some(serde_json::to_value(&out)?)))
        }
        DoorCommand::PointCurrent { channel, sha } => {
            let link = point_current_link(estate_root, channel, &sha, &settings.door)?;
            let target = channel.relative_release_target(&sha, &settings.door);
            Ok(CommandOutput::ok(
                format!("{} -> {}", link.display(), target.display()),
                Some(serde_json::json!({ "channel": channel.as_str(), "sha": sha, "link": link.display().to_string(), "target": target.display().to_string() })),
            ))
        }
        DoorCommand::Seats => do_seats(estate_root, &settings.door),
        // Verbs this duty does not serve. Each refuses naming the duty the ledger gives it (ledger/rows.jsonl), so a
        // caller never reads an "ok" for work nobody did.
        DoorCommand::Hooks => Err(ReleaseError::OtherDuty {
            verb: "fleet hooks".to_owned(),
            owner: "06-hooks-rulehost (invocation:routes:fleet hooks)".to_owned(),
        }),
        DoorCommand::ClaudeChanges => Err(ReleaseError::OtherDuty {
            verb: "fleet claude-changes".to_owned(),
            owner: "01-front-router (invocation:routes:fleet claude-changes)".to_owned(),
        }),
        DoorCommand::Duties => Err(ReleaseError::OtherDuty {
            verb: "duties".to_owned(),
            owner: "15-dead-staging (retired)".to_owned(),
        }),
        DoorCommand::HostFiles => Err(ReleaseError::OtherDuty {
            verb: "host-files".to_owned(),
            owner: "15-dead-staging (retired)".to_owned(),
        }),
        DoorCommand::NativeRoutePlan => Err(ReleaseError::OtherDuty {
            verb: "native route plan".to_owned(),
            owner: "15-dead-staging (retired)".to_owned(),
        }),
    }
}

fn do_unit_door(
    estate_root: &Path, channel: Channel, sha: &str, scope: Option<&str>, unit_dir: Option<PathBuf>, bed: Option<bool>, settings: &ReleaseSettings,
) -> Result<CommandOutput, ReleaseError> {
    validate_sha(sha, settings.sha_hex_len)?;
    let release_dir = channel.releases_root(estate_root, &settings.door).join(sha);
    if !release_dir.is_dir() { return Err(ReleaseError::NotFound(format!("release {sha} not found in channel {}", channel.as_str()))); }
    let effective = units::effective_estate_scope(channel, scope.or(settings.door.estate_scope.as_deref()))?;
    let dir = unit_dir.unwrap_or_else(|| PathBuf::from(crate::probes::resolve_unit_dir(&settings.door.unit_dir)));
    let units_settings = if !settings.door.fleet_settings_path.trim().is_empty() {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        settings.units.with_fleet_settings(Path::new(settings.door.fleet_settings_path.trim()), now)
    } else {
        settings.units.clone()
    };
    let Some(use_bed) = bed else {
        let plan = units::install_release_units(&release_dir, &dir, effective.as_deref(), &units_settings)?;
        return Ok(CommandOutput::ok(format!("installed {} unit(s) into {}", plan.units.len(), dir.display()), Some(serde_json::to_value(&plan)?)));
    };
    let report = if use_bed {
        let slug = effective.as_deref().ok_or_else(|| ReleaseError::Blocked("staging bed gate requires an estate scope (--scope or --channel staging) so live units are never touched".to_owned()))?;
        let mut runner = units::StagingBedRunner::new(&dir, slug, units_settings.bed_settle_ms)?.with_cleanup_paths(Vec::new());
        let rep = units::run_release_unit_gate(&release_dir, &dir, Some(slug), &units_settings, &mut runner)?;
        let _ = runner.teardown();
        rep
    } else {
        let mut runner = units::ScopedSystemctlRunner::new(effective.clone(), std::time::Duration::from_secs(settings.door.render_timeout_secs.max(1)))?;
        if effective.is_some() { runner = runner.with_bed_life(&dir, Vec::new()); }
        let rep = units::run_release_unit_gate(&release_dir, &dir, effective.as_deref(), &units_settings, &mut runner)?;
        if effective.is_some() { let _ = runner.teardown_bed(); }
        rep
    };
    if !report.passed {
        return Err(ReleaseError::GateFailed { gate: "unit-restart".to_owned(), detail: report.failure_detail.unwrap_or_else(|| "one or more release units failed to start".to_owned()) });
    }
    Ok(CommandOutput::ok(format!("unit gate passed ({} unit(s) restarted)", report.restarted_units.len()), Some(serde_json::to_value(&report)?)))
}

fn do_restart_residents(
    estate_root: &Path, unit_list: &[String], live_jobs_override: Option<usize>,
    batch_size_override: Option<usize>, settings: &ReleaseSettings,
) -> Result<CommandOutput, ReleaseError> {
    let env_units: Vec<String>;
    let effective_units = if unit_list.is_empty() {
        env_units = std::env::var("FLEET_RELEASE_RESTART_UNITS")
            .ok()
            .map(|raw| {
                raw.split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        &env_units[..]
    } else {
        unit_list
    };
    let plan = units::plan_restart_residents(effective_units, &settings.units);
    let live_jobs = match live_jobs_override {
        Some(n) => n,
        None => load_in_flight(estate_root, &settings.door)?.live_jobs,
    };
    let batch_size = batch_size_override.unwrap_or(settings.units.fab_restart_replace_batch_size);
    let replace_plan = units::plan_restart_replace(live_jobs, batch_size, settings.units.fab_restart_replace_interval_secs)?;
    Ok(CommandOutput::ok(
        format!("planned {} resident restart(s), {} paced replace wave(s) for {} live job(s)", plan.units.len(), replace_plan.waves.len(), replace_plan.total_jobs),
        Some(serde_json::json!({ "units": plan.units, "skipped": plan.skipped, "replace_plan": replace_plan })),
    ))
}

/// `fleet seats`: list the estate's seat links (`<root>/seats/<seat> -> <release>`), one line each with its target and
/// where it resolves, as the judge does (`_do_seats`, scripts/deploy.py:9609-9627). A name that is not a symlink is named
/// as such; an empty or absent directory says "none". Read-only.
fn do_seats(estate_root: &Path, settings: &DoorSettings) -> Result<CommandOutput, ReleaseError> {
    let seats = estate_root.join(&settings.seats_dir);
    let mut names: Vec<String> = Vec::new();
    if seats.is_dir() {
        for entry in fs::read_dir(&seats)? {
            let name = entry?.file_name().to_string_lossy().into_owned();
            if !name.starts_with('.') {
                names.push(name);
            }
        }
    }
    names.sort();
    if names.is_empty() {
        return Ok(CommandOutput::ok(
            "fleet seats: none\n",
            Some(serde_json::json!({ "seats": [] })),
        ));
    }
    let mut lines = String::new();
    let mut rows = Vec::new();
    for name in names {
        let path = seats.join(&name);
        match fs::read_link(&path) {
            Err(_) => {
                lines.push_str(&format!("fleet seats: {name} (not a symlink)\n"));
                rows.push(serde_json::json!({ "seat": name, "target": null, "resolves": null }));
            }
            Ok(target) => {
                let resolves = fs::canonicalize(&path);
                let shown = match &resolves {
                    Ok(real) => real.display().to_string(),
                    Err(err) => format!("<does not resolve: {err}>"),
                };
                lines.push_str(&format!(
                    "fleet seats: {name} -> {} (resolves {shown})\n",
                    target.display()
                ));
                rows.push(serde_json::json!({
                    "seat": name,
                    "target": target.display().to_string(),
                    "resolves": resolves.ok().map(|p| p.display().to_string()),
                }));
            }
        }
    }
    Ok(CommandOutput::ok(lines, Some(serde_json::json!({ "seats": rows }))))
}

fn old_half_reason(holder: &str) -> String {
    let short: String = holder.chars().take(12).collect();
    format!("old half of {short}")
}

#[cfg(test)]
mod utf8_slice_tests {
    use super::old_half_reason;

    #[test]
    fn old_half_reason_handles_non_ascii_holder_crossing_byte_12() {
        assert_eq!(old_half_reason("0123456789abcdef0123"), "old half of 0123456789ab");
        assert_eq!(old_half_reason("short"), "old half of short");
        // 'é' occupies bytes 11..13, straddling byte index 12.
        assert_eq!(old_half_reason("aaaaaaaaaaaé1234"), "old half of aaaaaaaaaaaé");
    }
}
