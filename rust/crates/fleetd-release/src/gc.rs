//! The 7-rule fail-closed GC: the hub's `run_gc` over a channel estate, the follower estate's pass, and the trash and stage reaps.

use crate::door::{
    is_release_name, read_link_sha, load_pins, read_journal, reduce_journal, journal_positions,
    unseal_tree_for_removal, ArtifactManifest, Channel, DoorSettings, EstateLockGuard,
};
use crate::{append_jsonl_line, ReleaseError};
use fleetd_infra::fs::read_regular;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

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

// ---------------------------------------------------------------------------
// 7-Rule Fail-Closed GC Custody + Hub same-fs trash + gc-moves.jsonl
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GcMode {
    /// Dry-run: the hub's pass with every step walked and nothing moved, deleted or logged.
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
    /// FAIL-CLOSED by default: a snapshot nobody filled is treated as "custody unknown" (`unreadable_pid_detected = true`), so `run_gc` retains every release.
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
    /// A dry run's releases no custody holds: what a collecting pass would move.
    #[serde(default)]
    pub eligible: Vec<String>,
    /// What a dry run's pass would delete for good: crashed stages and trash entries past the hold. Named by the same
    /// walk that deletes them.
    #[serde(default)]
    pub would_reap: Vec<String>,
    /// Disk bytes (allocated blocks, each hard-linked file once) of the releases this pass moved or deleted, or in a dry run
    /// would have: what the pass frees, or frees once the trash shelf is reaped.
    #[serde(default)]
    pub bytes: u64,
}

impl GcReport {
    /// The count, then each thing the pass moved or deleted, or in a dry run would: the same names either way.
    pub fn text(&self) -> String {
        let mut out = self.summary();
        for (verb, names) in [
            ("would move to the trash", &self.eligible),
            ("would delete for good", &self.would_reap),
            ("moved to the trash", &self.moved_to_trash),
            ("deleted for good", &self.deleted),
            ("deleted for good", &self.reaped_trash),
        ] {
            for name in names {
                out.push_str(&format!("\n  {verb}: {name}"));
            }
        }
        out
    }

    /// The pass's one-line count.
    pub fn summary(&self) -> String {
        format!(
            "retained={} moved={} deleted={} trash_reaped={} trash_kept={} eligible={} would_reap={} bytes={}",
            self.retained.len(),
            self.moved_to_trash.len(),
            self.deleted.len(),
            self.reaped_trash.len(),
            self.kept_trash.len(),
            self.eligible.len(),
            self.would_reap.len(),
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
pub fn run_gc(
    estate_root: &Path,
    channel: Channel,
    mode: GcMode,
    proc_snapshot: &ProcSnapshot,
    settings: &DoorSettings,
    now_secs: u64,
) -> Result<GcReport, ReleaseError> {
    let _lock = EstateLockGuard::acquire(estate_root, settings)?;
    let follower = crate::gc_holds::follower_estate_root(settings);
    let link_roots: Vec<&Path> = follower.as_deref().into_iter().collect();
    run_gc_locked(estate_root, channel, mode, proc_snapshot, settings, now_secs, GcScope { follower_holds: None, link_roots: &link_roots })
}

/// What a gc pass over the follower estate did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FollowerGc {
    /// A follow tick or a hand mint holds `follow.lock`; the next pass collects.
    Busy(String),
    Ran(GcReport),
}

/// The door's gc over the release follower's estate (`follower_estate_root`): its `releases/<sha>` under the same 7 rules and
/// census as the door's channels, plus what only the follower records (`gc_holds::follower_holds`: `live`, an armed watch's
/// release and its pre-flip one, a pending activation's ends, a top-level estate link). It runs under `follow.lock`, the
/// lock every follower mint takes, so a release mid-stage is never read; a held lock skips the pass. A moved release
/// is rebuilt by the follower from its commit if it is ever wanted again (`follow_in` builds a missing `releases/<sha>`).
pub fn run_follower_gc(
    follower_root: &Path,
    door_estate: &Path,
    mode: GcMode,
    proc_snapshot: &ProcSnapshot,
    settings: &DoorSettings,
    now_secs: u64,
) -> Result<FollowerGc, ReleaseError> {
    let _follow = match fleetd_infra::fs::LockGuard::try_exclusive(&follower_root.join("follow.lock")) {
        Ok(g) => g,
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
            return Ok(FollowerGc::Busy(format!("{} is held (a follow tick or mint)", follower_root.join("follow.lock").display())))
        }
        Err(e) => return Err(ReleaseError::Io(e)),
    };
    let holds = crate::gc_holds::follower_holds(follower_root, settings.release_sha_hex_len)?;
    let _lock = EstateLockGuard::acquire(follower_root, settings)?;
    run_gc_locked(follower_root, Channel::Prod, mode, proc_snapshot, settings, now_secs, GcScope { follower_holds: Some(&holds), link_roots: &[door_estate] }).map(FollowerGc::Ran)
}

fn effective_gc_keep_n(settings: &DoorSettings) -> Result<usize, ReleaseError> {
    match std::env::var("FLEET_RELEASE_KEEP_N") {
        Err(std::env::VarError::NotPresent) => Ok(settings.gc_keep_recent_count),
        Ok(raw) => raw
            .trim()
            .parse::<usize>()
            .map_err(|_| ReleaseError::Usage(format!("invalid keep-N value: {raw:?}"))),
        Err(_) => Err(ReleaseError::Usage("invalid keep-N value (non-UTF-8)".to_owned())),
    }
}

#[derive(Clone, Copy)]
struct GcScope<'a> {
    follower_holds: Option<&'a BTreeMap<String, Vec<String>>>,
    link_roots: &'a [&'a Path],
}

// writes: fleet's own
fn run_gc_locked(
    estate_root: &Path,
    channel: Channel,
    mode: GcMode,
    proc_snapshot: &ProcSnapshot,
    settings: &DoorSettings,
    now_secs: u64,
    scope: GcScope<'_>,
) -> Result<GcReport, ReleaseError> {
    let GcScope { follower_holds, link_roots } = scope;
    let no_holds = BTreeMap::new();
    let extra_holds = follower_holds.unwrap_or(&no_holds);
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
        would_reap: Vec::new(),
        bytes: 0,
    };
    let mut seen_inodes = BTreeSet::new();

    // A stage a crash left behind is not a release, so it falls under no custody rule: reap it on every pass,
    // BEFORE the Rule-7 fail-closed return, so litter does not survive just because `/proc` was unreadable.
    reap_stage_litter(&channel_root, settings, mode, &mut report)?;

    let trash_root = estate_root.join(&settings.trash_dir);
    // A node deletes what it collects and nothing on a node empties its trash, so its own shelf is reaped here too; that
    // is custody-independent cleanup, not live-release collection, so it too runs before the Rule-7 return.
    if mode == GcMode::NodeDelete {
        reap_trash(&trash_root, settings, now_secs, settings.gc_node_trash_reap_secs, &|_, _| Vec::new(), mode, &mut report)?;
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
                let dst = trash_root.join(trash_entry_name(&sha, now_secs));
                let move_rec = GcMoveRecord {
                    ts: now_secs,
                    sha: sha.clone(),
                    channel,
                    from_path: path.display().to_string(),
                    to_path: dst.display().to_string(),
                    reason: "gc_eligible_hub_trash".to_owned(),
                    extra: follower_holds
                        .map(|_| BTreeMap::from([("estate".to_owned(), serde_json::Value::from("current"))]))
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
    if mode != GcMode::NodeDelete {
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
                (extra_holds.contains_key(sha), "current-hold"),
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
        reap_trash(&trash_root, settings, now_secs, settings.gc_hub_trash_hold_secs, &held, mode, &mut report)?;
    }

    Ok(report)
}

// writes: fleet's own
fn reap_trash(
    trash_root: &Path,
    settings: &DoorSettings,
    now_secs: u64,
    hold_secs: u64,
    held: &dyn Fn(&str, &Path) -> Vec<String>,
    mode: GcMode,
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
        if mode == GcMode::DryRun {
            report.would_reap.push(name);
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
// writes: fleet's own
fn reap_stage_litter(
    channel_root: &Path,
    settings: &DoorSettings,
    mode: GcMode,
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
            if mode == GcMode::DryRun {
                report.would_reap.push(name.to_owned());
                continue;
            }
            unseal_tree_for_removal(&path)?;
            fs::remove_dir_all(&path)?;
            report.reaped_trash.push(name.to_owned());
        }
    }
    Ok(())
}

fn read_manifest_minted_at(release_dir: &Path, settings: &DoorSettings) -> Option<u64> {
    let bytes = read_regular(&release_dir.join(&settings.manifest_filename)).ok()?;
    let m: ArtifactManifest = serde_json::from_slice(&bytes).ok()?;
    Some(m.minted_at)
}

pub(crate) fn old_half_reason(holder: &str) -> String {
    let short: String = holder.chars().take(12).collect();
    format!("old half of {short}")
}
