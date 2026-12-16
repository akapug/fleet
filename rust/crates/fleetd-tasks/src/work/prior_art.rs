//! Shared advisory for managed claims and builder briefs. No Git, no admission decision.

use fleetd_infra::stalled_lanes::{self, Snapshot, Status};
use fleetd_store::settings::catalog::SHIPPED_FLEET_JSON;
use fleetd_store::settings_catalog::SettingsCatalog;
use serde_json::{json, Map, Value};
use std::fs::{self, Metadata};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

const MAX_AGE_KEY: &str = "stalled_lanes.max_age_s";
const IDLE_KEY: &str = "stalled_lanes.idle_hours";
/// These advisory keys must stay unread when an explicitly configured override is invalid.
pub const SETTING_KEYS: [&str; 2] = [MAX_AGE_KEY, IDLE_KEY];
const MAX_CRATES: usize = 8;
const MAX_NAME: usize = 64;
const MAX_LEADS: usize = 3;

/// Snapshot freshness and candidate idle time are separate clocks.
#[derive(Clone, Copy, Debug)]
pub struct Policy {
    max_age_s: u64,
    idle_s: u64,
}

impl Policy {
    /// Read values the caller already holds. The shipped catalog owns defaults, types, and bounds.
    pub fn from_values<'a>(get: impl Fn(&str) -> Option<&'a Value>) -> Option<Self> {
        static CATALOG: OnceLock<Option<SettingsCatalog>> = OnceLock::new();
        let catalog = CATALOG
            .get_or_init(|| {
                let shipped: Value = serde_json::from_str(SHIPPED_FLEET_JSON).ok()?;
                let keys: Map<String, Value> = SETTING_KEYS
                    .into_iter()
                    .map(|key| Some((key.to_owned(), shipped.get("keys")?.get(key)?.clone())))
                    .collect::<Option<_>>()?;
                let mut catalog = SettingsCatalog::new();
                catalog
                    .load_json_str("shipped_fleet.json", &json!({"keys": keys}).to_string())
                    .ok()?;
                Some(catalog)
            })
            .as_ref()?;
        let read = |key| {
            let value = get(key).or_else(|| catalog.resolve(key).map(|spec| &spec.default))?;
            catalog.validate(key, value).ok()?;
            value.as_u64()
        };
        Some(Self {
            max_age_s: read(MAX_AGE_KEY)?,
            idle_s: read(IDLE_KEY)?.checked_mul(3600)?,
        })
    }
}

#[derive(PartialEq, Eq)]
struct Stamp(u64, u64, u64, (i64, i64), (i64, i64));

fn stamp(meta: Metadata) -> Option<Stamp> {
    meta.is_file().then(|| {
        Stamp(
            meta.dev(),
            meta.ino(),
            meta.len(),
            (meta.mtime(), meta.mtime_nsec()),
            (meta.ctime(), meta.ctime_nsec()),
        )
    })
}

struct Held {
    path: PathBuf,
    stamp: Stamp,
    snapshot: Option<Snapshot>,
}

// One retained projection. Only a snapshot that read is cached; every call applies its own clock and policy. A read that
// failed is never kept, so a transient error (a busy disk, a half-written replacement) is read again on the next call
// (neon e0f2effb P1). A concurrent advisory waits for the one bounded read (MAX_BYTES) rather than answering UNKNOWN for
// a contention that says nothing about the inventory. A replacement or symlink never borrows the old answer.
static HELD: Mutex<Option<Held>> = Mutex::new(None);

fn file_stamp(path: &Path) -> Option<Stamp> {
    stamp(fs::symlink_metadata(path).ok()?)
}

fn scope(text: &str) -> Option<Vec<&str>> {
    if text.len() > MAX_CRATES * (MAX_NAME + 2) {
        return None;
    }
    let mut crates = Vec::new();
    for name in text.split(',').map(str::trim) {
        if name.is_empty()
            || name.len() > MAX_NAME
            || crates.len() == MAX_CRATES
            || !name.as_bytes()[0].is_ascii_alphanumeric()
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
            || crates.contains(&name)
        {
            return None;
        }
        crates.push(name);
    }
    Some(crates)
}

/// Return only prose. Explicit comma-separated crate names are hints, not proof of a footprint or a sweep.
/// `own_lane` is the managed claim's bare lane, excluded so we do not recommend it back to its claimant.
pub fn note(
    root: Option<&Path>,
    now: u64,
    policy: Option<Policy>,
    crates: &str,
    own_lane: Option<&str>,
) -> String {
    let Some(crates) = scope(crates) else {
        return "UNKNOWN: name one to eight crates, comma-separated".into();
    };
    let Some(policy) = policy else {
        return "UNKNOWN: stalled-lane settings are missing from the catalog or invalid".into();
    };
    read_note(root, now, policy, &crates, own_lane).unwrap_or_else(|| {
        "UNKNOWN: the front has no fresh, complete stalled-lane inventory available".into()
    })
}

fn read_note(
    root: Option<&Path>,
    now: u64,
    policy: Policy,
    crates: &[&str],
    own_lane: Option<&str>,
) -> Option<String> {
    let root = root?;
    let path = root.join(stalled_lanes::FILE_NAME);
    let before = file_stamp(&path)?;
    let mut held = HELD.lock().unwrap_or_else(|p| p.into_inner());
    if held
        .as_ref()
        .is_none_or(|h| h.path != path || h.stamp != before)
    {
        // The reader's temporal check is neutral at (MAX, MAX). Cache the validated bytes, never the wall-clock
        // verdict: an unchanged file can recover when the window grows or the clock catches up to its stamp.
        let snapshot = stalled_lanes::read(root, u64::MAX, u64::MAX).ok();
        if file_stamp(&path).as_ref() != Some(&before) {
            return None;
        }
        *held = None;
        // A failed read returns here with nothing kept.
        *held = Some(Held {
            path,
            stamp: before,
            snapshot: Some(snapshot?),
        });
    }
    let snapshot = held.as_ref()?.snapshot.as_ref()?;
    if now.checked_sub(snapshot.measured_at_epoch)? > policy.max_age_s {
        return None;
    }
    Some(report(snapshot, now, policy.idle_s, crates, own_lane))
}

fn report(
    snapshot: &Snapshot,
    now: u64,
    idle_s: u64,
    crates: &[&str],
    own_lane: Option<&str>,
) -> String {
    let mut leads = Vec::new();
    let mut uncovered = false;
    for leaf in &snapshot.leaves {
        let own = own_lane.is_some_and(|name| {
            leaf.ref_name
                .strip_prefix("lane/")
                .or_else(|| leaf.ref_name.split_once("/lane/").map(|(_, lane)| lane))
                == Some(name)
        });
        if own || leaf.queued || leaf.status == Status::LandedInContent {
            continue;
        }
        let Some(idle) = now.checked_sub(leaf.committer_epoch) else {
            uncovered = true;
            continue;
        };
        if idle < idle_s {
            continue;
        }
        let status = match leaf.status {
            Status::Novel => "novel",
            Status::Conflict => "conflict",
            _ => {
                uncovered = true;
                continue;
            }
        };
        let Some(krate) = crates
            .iter()
            .find(|&&krate| leaf.crates.iter().any(|name| name == krate))
        else {
            // An unscoped conflict has no clean merged tree. A measured novel change can legitimately touch no crate.
            uncovered |= leaf.crates.is_empty()
                && (leaf.status == Status::Conflict
                    || leaf.added.is_none()
                    || leaf.deleted.is_none());
            continue;
        };
        if leads.len() == MAX_LEADS {
            leads.push("more leads exist".into());
            break;
        }
        let seat = leaf.seat.as_deref().unwrap_or("unknown seat");
        leads.push(format!(
            "{krate}: {:.120} @ {} ({status}, {:.64})",
            leaf.ref_name, leaf.tip, seat
        ));
    }
    if !leads.is_empty() {
        format!(
            "same-crate leads to inspect, not proof of duplication: {}",
            leads.join("; ")
        )
    } else if uncovered {
        "UNKNOWN: the stalled-lane inventory contains candidates without measured crate scope"
            .into()
    } else {
        "no same-crate stalled-lane match in the fresh snapshot for the declared crates (not a prior-art sweep)".into()
    }
}

#[cfg(test)]
mod held_tests {
    use super::*;
    use std::time::Duration;

    fn inventory(root: &Path, body: &str) {
        fs::create_dir_all(root).unwrap();
        fs::write(root.join(stalled_lanes::FILE_NAME), body).unwrap();
    }

    fn fresh(measured: u64) -> String {
        json!({"schema_version": 1, "main": "a".repeat(40), "ref_digest": "c".repeat(64), "measured_at_epoch": measured,
            "complete": true, "leaves": [{"ref": "origin/lane/stalled", "tip": "b".repeat(40), "seat": "s",
            "committer_epoch": 1, "status": "novel", "queued": false, "added": 1, "deleted": 0, "crates": ["fleetd-tasks"]}]})
        .to_string()
    }

    /// neon e0f2effb P1 (prior_art.rs): a read that failed was kept under the file's stamp, so the advisory said
    /// UNKNOWN until the file changed; and a reader that found the projection busy said UNKNOWN at once. A failed read
    /// keeps nothing, and a busy projection is waited for.
    #[test]
    fn a_failed_read_is_never_kept_and_a_busy_projection_is_waited_for() {
        let root = std::env::temp_dir().join(format!("prior-art-held-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        inventory(&root, "{not json");
        let policy = Policy::from_values(|_| None).unwrap();
        assert!(note(Some(&root), 100, Some(policy), "fleetd-tasks", None).starts_with("UNKNOWN"));
        assert!(HELD.lock().unwrap_or_else(|p| p.into_inner()).is_none(), "a failed read is not kept");

        inventory(&root, &fresh(25_300));
        let busy = std::thread::spawn(|| {
            let _g = HELD.lock().unwrap_or_else(|p| p.into_inner());
            std::thread::sleep(Duration::from_millis(300));
        });
        std::thread::sleep(Duration::from_millis(50));
        let said = note(Some(&root), 25_300, Some(policy), "fleetd-tasks", None);
        busy.join().unwrap();
        assert!(said.contains("same-crate leads"), "a busy projection is waited for, never UNKNOWN: {said}");
        let _ = fs::remove_dir_all(&root);
    }
}
