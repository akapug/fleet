//! The disk cushions a submit is judged by.

use crate::{now_ms, ErrorCode, FabError};
use serde::Deserialize;
use serde_json::json;
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Injectable filesystem usage probe returning `(total_bytes, avail_bytes)`.
pub type DiskUsageProbe = Arc<dyn Fn(&Path) -> io::Result<(u64, u64)> + Send + Sync>;
/// Roles on the same filesystem share a single crossing, even through different paths.
pub type DiskDeviceProbe = Arc<dyn Fn(&Path) -> io::Result<u64> + Send + Sync>;

fn used_percent(total: u64, avail: u64) -> u64 {
    ((total.saturating_sub(avail) as u128 * 100) / total as u128) as u64
}

/// The submission-only projection of fabd_node::apply_disk's merged state/disk.json.
/// A missing or rejected catalog uses the shipped disk roles. Neither GC arm controls admission.
#[derive(Deserialize)]
struct CatalogCushion {
    schema: String,
    node: Option<String>,
    settings: CushionSettings,
    disks: BTreeMap<String, DiskRole>,
}
const CUSHION_WARN_PCT: u64 = 90;
const CUSHION_REFUSE_PCT: u64 = 97;
#[derive(Deserialize)]
struct CushionSettings { cushion_warn_pct: Option<u64>, cushion_refuse_pct: Option<u64> }
#[derive(Deserialize)]
struct DiskRole { path: String }

impl CatalogCushion {
    fn shipped() -> Self {
        Self {
            schema: "fab-disk-policy/2".into(), node: None,
            settings: CushionSettings { cushion_warn_pct: None, cushion_refuse_pct: None },
            disks: BTreeMap::from([("root".into(), DiskRole { path: "/".into() }), ("work".into(), DiskRole { path: "~/fab".into() })]),
        }
    }

    fn read(home: &Path) -> Option<Self> {
        let (bytes, _) = fleetd_infra::fs::read_no_follow(&home.join("disk.json"), 1 << 20, false).ok()?;
        let policy: Self = serde_json::from_slice(&bytes).ok()?;
        (policy.schema == "fab-disk-policy/2").then_some(policy)
    }

    fn path(&self, role: &DiskRole) -> Option<PathBuf> {
        let mut path = role.path.clone();
        for (token, tier) in [("{hot}", "work"), ("{cold}", "cold")] {
            if path.contains(token) {
                let base = &self.disks.get(tier)?.path;
                if base.is_empty() || base.contains("{hot}") || base.contains("{cold}") { return None; }
                path = path.replace(token, base);
            }
        }
        if path.contains("{node}") { path = path.replace("{node}", self.node.as_deref()?); }
        let path = crate::route_read::expand_tilde(&path);
        path.is_absolute().then_some(path)
    }
}

pub struct StorageManager {
    events_path: PathBuf, fab_home: PathBuf,
    pub disk_probe: Mutex<DiskUsageProbe>,
    pub disk_device: Mutex<DiskDeviceProbe>,
    work_warn_latched: Mutex<bool>,
    // Replaced on each submission, bounded by the current catalog's filesystem count.
    catalog_levels: Mutex<BTreeMap<u64, u8>>,
}

impl StorageManager {
    pub fn new(fab_home: PathBuf) -> Self {
        let events_path = fab_home.join("events.jsonl");
        let disk_probe: DiskUsageProbe = Arc::new(|p: &Path| fleetd_infra::fs::statvfs(p).map(|space| (space.total, space.avail)));
        let disk_device: DiskDeviceProbe = Arc::new(|p| fs::metadata(p).map(|m| m.dev()));
        Self { events_path, fab_home, disk_probe: Mutex::new(disk_probe), disk_device: Mutex::new(disk_device),
            work_warn_latched: Mutex::new(false), catalog_levels: Mutex::new(BTreeMap::new()) }
    }

    #[cfg(debug_assertions)]
    pub fn work_warn_latched(&self) -> bool { self.work_warn_latched.lock().map(|g| *g).unwrap_or(false) }

    fn check_catalog_cushion(&self, probe: impl Fn(&Path) -> Option<(u64, u64)>) -> Result<(), FabError> {
        let mut volumes = BTreeMap::new();
        let policy = CatalogCushion::read(&self.fab_home).unwrap_or_else(CatalogCushion::shipped);
        let warn = policy.settings.cushion_warn_pct.or(Some(CUSHION_WARN_PCT)).filter(|n| *n < 100);
        let refuse = policy.settings.cushion_refuse_pct.or(Some(CUSHION_REFUSE_PCT)).filter(|n| *n < 100);
        if warn.is_some() || refuse.is_some() {
            let device = self.disk_device.lock().map_err(|_| FabError::internal("storage lock poisoned"))?.clone();
            for path in policy.disks.values().filter_map(|role| policy.path(role)) {
                let Ok(dev) = device(&path) else { continue };
                if volumes.contains_key(&dev) { continue; }
                let Some((total, avail)) = probe(&path) else { continue };
                if total > 0 { volumes.insert(dev, (path, total, avail)); }
            }
        }
        let mut seen = self.catalog_levels.lock().map_err(|_| FabError::internal("storage lock poisoned"))?;
        let previous = std::mem::take(&mut *seen);
        let mut worst: Option<(u64, u64, FabError)> = None;
        let mut events = Vec::new();
        for (dev, (path, total, avail)) in volumes {
            let pct = used_percent(total, avail);
            let (level, event, setting, threshold) = if let Some(n) = refuse.filter(|n| pct >= *n) {
                (2, "disk.cushion_refuse", "disk.cushion_refuse_pct", n)
            } else if let Some(n) = warn.filter(|n| pct >= *n) {
                (1, "disk.cushion_warn", "disk.cushion_warn_pct", n)
            } else { continue };
            seen.insert(dev, level);
            let free_gb = avail / crate::BYTES_PER_GIB;
            let detail = format!("disk cushion: {} is {pct}% used, {free_gb} GB free, at or over {setting} {threshold}", path.display());
            let row = json!({"reason":"disk_cushion", "path":path, "used_pct":pct, "free_gb":free_gb,
                "warn_pct":warn, "refuse_pct":refuse, "setting":setting, "detail":detail});
            if level > previous.get(&dev).copied().unwrap_or(0) {
                let mut crossing = row.clone();
                crossing["event"] = json!(event);
                crossing["ts_ms"] = json!(now_ms());
                events.push(crossing);
            }
            // Compare exact fractions, not rounded percentages. All disks still get their crossing.
            if level == 2 && worst.as_ref().is_none_or(|(a, t, _)| (avail as u128) * (*t as u128) < (*a as u128) * (total as u128)) {
                let message = format!("REFUSED BACKPRESSURE: {detail}; running jobs go on (disk.cushion_refuse_pct 100 turns this off)");
                worst = Some((avail, total, FabError::with_details(ErrorCode::Backpressure, message, row)));
            }
        }
        drop(seen);
        for row in events {
            let _ = crate::event_ledger::append_checked(&self.events_path, &row, crate::event_ledger::AppendOptions::default(), Some(&self.fab_home));
        }
        match worst { Some((_, _, err)) => Err(err), None => Ok(()) }
    }

    /// New job.submit only, after receipt replay. The work guard retains its own fail-closed
    /// behavior and 0/empty rollback. Neither rollback switches off the other guard.
    pub fn check_work_disk_cushion(&self, path: &str, warn_pct: u64, refuse_pct: u64) -> Result<(), FabError> {
        let path = path.trim();
        let probe = self.disk_probe.lock().map_err(|_| FabError::internal("storage lock poisoned"))?.clone();
        let work = (!path.is_empty() && (warn_pct > 0 || refuse_pct > 0)).then(|| probe(Path::new(path)));
        let catalog = self.check_catalog_cushion(|p| {
            if p == Path::new(path) {
                if let Some(reading) = &work { return reading.as_ref().ok().copied(); }
            }
            probe(p).ok()
        });
        let Some(reading) = work else {
            if let Ok(mut latched) = self.work_warn_latched.lock() { *latched = false; }
            return catalog;
        };
        let (total_bytes, avail_bytes) = match reading {
            Ok(pair) => pair,
            Err(err) if err.kind() == io::ErrorKind::NotFound => { if let Ok(mut latched) = self.work_warn_latched.lock() { *latched = false; } return catalog; }
            Err(err) if refuse_pct > 0 => return Err(FabError::with_details(ErrorCode::Backpressure, format!("REFUSED BACKPRESSURE: work disk '{path}' probe failed ({err}); set disk.work_refuse_pct=0 or disk.work_path=\"\" to disable"), json!({ "reason": "work_disk_cushion_probe_error", "path": path, "error": err.to_string(), "refuse_pct": refuse_pct, "rollback_setting": "disk.work_refuse_pct" }))),
            Err(_) => return catalog,
        };
        if total_bytes == 0 { return catalog; }
        let used_pct = used_percent(total_bytes, avail_bytes);
        let free_gb = avail_bytes / (1u64 << 30);
        let emit_warn = {
            let mut latched = self.work_warn_latched.lock().map_err(|_| FabError::internal("storage lock poisoned"))?;
            if warn_pct > 0 && used_pct >= warn_pct { let first = !*latched; *latched = true; first } else { *latched = false; false }
        };
        if emit_warn {
            let row = json!({ "event": "disk.work_warn", "ts_ms": now_ms(), "path": path, "used_pct": used_pct, "free_gb": free_gb, "warn_pct": warn_pct, "refuse_pct": refuse_pct, "detail": format!("work disk '{path}' is {used_pct}% used ({free_gb} GB free), at or above disk.work_warn_pct ({warn_pct}%; refuse at {refuse_pct}%)") });
            let _ = crate::event_ledger::append_checked(&self.events_path, &row, crate::event_ledger::AppendOptions::default(), Some(&self.fab_home));
        }
        // If both guards refuse, report the worst catalog volume rather than masking it with /work.
        catalog?;
        if refuse_pct > 0 && used_pct >= refuse_pct {
            return Err(FabError::with_details(ErrorCode::Backpressure, format!("REFUSED BACKPRESSURE: work disk '{path}' is {used_pct}% used ({free_gb} GB free), at or above disk.work_refuse_pct ({refuse_pct}%; set disk.work_refuse_pct=0 or disk.work_path=\"\" to disable)"), json!({ "reason": "work_disk_cushion", "path": path, "used_pct": used_pct, "free_gb": free_gb, "warn_pct": warn_pct, "refuse_pct": refuse_pct, "rollback_setting": "disk.work_refuse_pct" })));
        }
        Ok(())
    }
}
