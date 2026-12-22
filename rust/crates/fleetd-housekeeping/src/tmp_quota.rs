
use crate::prune::{expand_tilde, fences as protected_fences, is_protected};
use crate::settings::Settings;
use crate::{atomic_write_bytes, CommandOutput};
use fleetd_infra::child;
use fleetd_infra::crypto::random_bytes;
use fleetd_infra::time::UtcTimestamp;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::cell::RefCell;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

pub const TMP_QUOTA_USAGE: &str = "usage: fleet tmp-quota run|check  (run: probe, remedy, page once per episode; check: probe only; exit 1 while RED)";

/// State filename under `<fleet_global>`.
pub const TMP_QUOTA_STATE_NAME: &str = "tmp-quota.json";

const GIB: f64 = 1_073_741_824.0;
const MIB: f64 = 1_048_576.0;
const EXDEV_ERRNO: i32 = 18;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TmpQuotaConfig {
    pub paths: Vec<String>,
    pub max_pct: f64,
    pub max_inode_pct: f64,
    pub write_probe_bytes: usize,
    pub remedy_paths: Vec<String>,
    pub stale_s: f64,
    pub trash_dir: String,
    pub keep_prefixes: Vec<String>,
    pub walk_max_entries: u64,
    pub remedy_max_bytes: f64,
    pub page_after_remedies: i64,
    pub protected_paths: Vec<String>,
    /// `tmp_quota.read_timeout_s`: the bound on each df or quota child one path's reading runs.
    pub read_timeout_s: f64,
    /// `stack.hub.disk_paths`: filesystems owned by the hub disk check (their blocks are exempt here).
    #[serde(default)]
    pub disk_paths: Vec<String>,
    /// `stack.hub.disk_free_min_pct`: hub disk check bar named in the exempted detail line.
    #[serde(default)]
    pub disk_free_min_pct: f64,
    /// Optional directory containing `df` / `quota` binaries for in-process callers (never read from settings.json).
    #[serde(skip)]
    pub bin_dir: Option<PathBuf>,
}

impl Default for TmpQuotaConfig {
    fn default() -> Self {
        Self::from_settings(&Settings::default())
    }
}

impl TmpQuotaConfig {
    pub fn from_settings(s: &Settings) -> Self {
        Self {
            paths: s.words("tmp_quota.paths"),
            max_pct: s.number("tmp_quota.max_pct"),
            max_inode_pct: s.number("tmp_quota.max_inode_pct"),
            write_probe_bytes: s.int("tmp_quota.write_probe_bytes").max(0) as usize,
            remedy_paths: s.words("tmp_quota.remedy_paths"),
            stale_s: s.number("tmp_quota.stale_s"),
            trash_dir: s.text("tmp_quota.trash_dir"),
            keep_prefixes: s.words("tmp_quota.keep_prefixes"),
            walk_max_entries: s.int("tmp_quota.walk_max_entries").max(0) as u64,
            remedy_max_bytes: s.number("tmp_quota.remedy_max_bytes"),
            page_after_remedies: s.int("tmp_quota.page_after_remedies"),
            protected_paths: s.words("gc.protected_paths"),
            read_timeout_s: s.number("tmp_quota.read_timeout_s"),
            disk_paths: s.words("stack.hub.disk_paths"),
            disk_free_min_pct: s.number("stack.hub.disk_free_min_pct"),
            bin_dir: None,
        }
    }

    /// The per-read bound; a non-positive or non-finite value falls back to the catalog default.
    pub fn read_timeout(&self) -> Duration {
        let s = if self.read_timeout_s.is_finite() && self.read_timeout_s > 0.0 {
            self.read_timeout_s
        } else {
            Settings::default().number("tmp_quota.read_timeout_s")
        };
        fleetd_infra::time::safe_duration_secs(s)
    }
}

/// Reading for one watched path.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PathRow {
    pub status: String,
    pub detail: String,
}

/// Aggregated probe reading across `tmp_quota.paths`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Reading {
    pub status: String,
    pub detail: String,
    pub paths: Vec<(String, PathRow)>,
}

/// Current process effective UID.
pub fn current_uid() -> u32 {
    fleetd_infra::peer::effective_uid()
}

use crate::py_os_error as os_error;

fn trunc_i64(v: f64) -> i64 {
    v.trunc() as i64
}

fn join_str(dir: &str, name: &str) -> String {
    if dir.is_empty() || dir.ends_with('/') {
        format!("{dir}{name}")
    } else {
        format!("{dir}/{name}")
    }
}

// ---------------------------------------------------------------------------
// Probes (zero libc: `df -P`, `quota` under `tmp_quota.read_timeout_s`, and safe `OpenOptions` write probe)
// ---------------------------------------------------------------------------

fn parse_df_pct_from_counts(used: f64, avail_or_total: f64, is_avail: bool) -> f64 {
    let denom = if is_avail {
        used + avail_or_total
    } else {
        avail_or_total
    };
    if denom > 0.0 {
        100.0 * used / denom
    } else {
        0.0
    }
}

thread_local! {
    static BIN_DIR: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
}

/// Run `f` with this thread's `df` / `quota` children resolved from `dir` (when `Some`), restoring
/// the prior binding on return or panic. Sibling threads keep using `PATH` untouched.
pub(crate) fn with_bin_dir<T>(dir: Option<&Path>, f: impl FnOnce() -> T) -> T {
    let Some(dir) = dir else { return f() };
    struct Restore(Option<PathBuf>);
    impl Drop for Restore {
        fn drop(&mut self) {
            BIN_DIR.with(|slot| *slot.borrow_mut() = self.0.take());
        }
    }
    let prev = BIN_DIR.with(|slot| slot.borrow_mut().replace(dir.to_path_buf()));
    let _guard = Restore(prev);
    f()
}

/// One df or quota child, killed with its group at `timeout`; a miss is an error naming the bound, never a partial read.
fn read_child(program: &str, args: &[&str], path: &str, timeout: Duration) -> Result<child::Bounded, String> {
    let mut cmd = BIN_DIR.with(|slot| match slot.borrow().as_deref() {
        Some(dir) => Command::new(dir.join(program)),
        None => Command::new(program),
    });
    let got = child::bounded(cmd.args(args), None, timeout).map_err(|e| os_error(&e, Some(path)))?;
    if !got.finished() {
        return Err(format!(
            "{program} did not answer for '{path}' within {:.1}s (tmp_quota.read_timeout_s)",
            timeout.as_secs_f64()
        ));
    }
    Ok(got)
}

/// Measure `(blocks_used_pct, inodes_used_pct)` for `path` via `df -P`, each df bounded by the catalog's
/// `tmp_quota.read_timeout_s`.
pub fn fs_reading(path: &str) -> Result<(f64, f64), String> {
    fs_reading_within(path, TmpQuotaConfig::default().read_timeout())
}

/// `fs_reading` with each df killed at `timeout`.
pub fn fs_reading_within(path: &str, timeout: Duration) -> Result<(f64, f64), String> {
    if let Err(e) = fs::metadata(path) {
        return Err(os_error(&e, Some(path)));
    }
    let out_b = read_child("df", &["-P", "-B1", "--", path], path, timeout)?;
    if !out_b.ok() {
        let stderr = String::from_utf8_lossy(&out_b.err).trim().to_string();
        return Err(if stderr.is_empty() {
            format!("df failed for '{path}'")
        } else {
            stderr
        });
    }
    let text_b = String::from_utf8_lossy(&out_b.out);
    let line_b = text_b
        .lines()
        .nth(1)
        .ok_or_else(|| format!("df returned no data row for '{path}'"))?;
    let cols_b: Vec<&str> = line_b.split_whitespace().collect();
    if cols_b.len() < 5 {
        return Err(format!("df output malformed for '{path}': {line_b}"));
    }
    let used_b: f64 = cols_b[2]
        .parse()
        .map_err(|_| format!("df blocks used parse failed for '{path}'"))?;
    let avail_b: f64 = cols_b[3]
        .parse()
        .map_err(|_| format!("df blocks avail parse failed for '{path}'"))?;
    let blocks_pct = parse_df_pct_from_counts(used_b, avail_b, true);

    let out_i = read_child("df", &["-P", "-i", "--", path], path, timeout)?;
    let inodes_pct = if out_i.ok() {
        let text_i = String::from_utf8_lossy(&out_i.out);
        if let Some(line_i) = text_i.lines().nth(1) {
            let cols_i: Vec<&str> = line_i.split_whitespace().collect();
            if cols_i.len() >= 4 {
                let total_i: f64 = cols_i[1].parse().unwrap_or(0.0);
                let used_i: f64 = cols_i[2].parse().unwrap_or(0.0);
                parse_df_pct_from_counts(used_i, total_i, false)
            } else {
                0.0
            }
        } else {
            0.0
        }
    } else {
        0.0
    };
    Ok((blocks_pct, inodes_pct))
}

/// Measure `(used_pct, used_bytes, limit_bytes)` for `uid` on `path`'s filesystem via `quota`,
/// returning `None` if no user quota is active or `quota` is not installed.
/// Read filesystem quota with the quota child killed at `timeout`; a miss reads as no quota.
pub fn quota_reading_within(path: &str, uid: u32, timeout: Duration) -> Option<(f64, u64, u64)> {
    quota_reading_within_bin(path, uid, timeout, None)
}

/// [`quota_reading_within`] with an optional explicit directory holding the `quota` binary.
pub fn quota_reading_within_bin(
    path: &str,
    uid: u32,
    timeout: Duration,
    bin_dir: Option<&Path>,
) -> Option<(f64, u64, u64)> {
    let out = with_bin_dir(bin_dir, || {
        read_child("quota", &["-u", &uid.to_string(), "-p", "-w", "-f", path], path, timeout)
    })
    .ok()?;
    if !out.ok() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&out.out);
    // Standard `quota -p -w` table:
    //   Filesystem  blocks  quota  limit  grace  files  quota  limit  grace
    //   /dev/...    12345*  50000  60000  ...
    for line in stdout.lines().skip(2) {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 4 {
            continue;
        }
        let used_kib: u64 = cols[1].trim_end_matches('*').parse().ok()?;
        let soft_kib: u64 = cols[2].parse().ok()?;
        let hard_kib: u64 = cols[3].parse().ok()?;
        let limit_kib = if hard_kib != 0 { hard_kib } else { soft_kib };
        if limit_kib == 0 {
            return None;
        }
        let used_bytes = used_kib.saturating_mul(1024);
        let limit_bytes = limit_kib.saturating_mul(1024);
        let pct = 100.0 * (used_bytes as f64) / (limit_bytes as f64);
        return Some((pct, used_bytes, limit_bytes));
    }
    None
}

fn probe_name() -> String {
    const ALPHA: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789_";
    let mut out = String::from(".tmp-quota-probe-");
    let bytes = random_bytes::<8>().unwrap_or_else(|_| {
        let p = std::process::id().to_le_bytes();
        [p[0], p[1], p[2], p[3], p[0] ^ 0x5a, p[1] ^ 0xa5, p[2], p[3]]
    });
    for b in bytes {
        out.push(ALPHA[(b as usize) % ALPHA.len()] as char);
    }
    out
}

/// Write `size` zero bytes to `<path>/.tmp-quota-probe-<8chars>` (`create_new`, `0600`, `sync_all`)
/// and unlink it. Returns `None` on success, `Some(error)` on refusal/failure.
pub fn write_probe(path: &str, size: usize) -> Option<String> {
    let mut made = None;
    for _ in 0..100 {
        let name = join_str(path, &probe_name());
        match fleetd_infra::fs::open_no_follow(
            Path::new(&name),
            OpenOptions::new().write(true).create_new(true).mode(0o600),
            false,
        ) {
            Ok(fh) => {
                made = Some((fh, name));
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Some(os_error(&e, Some(&name))),
        }
    }
    let Some((mut fh, name)) = made else {
        return Some("No usable temporary file name found".to_string());
    };
    let wrote = fh
        .write_all(&vec![0u8; size])
        .and_then(|_| fh.flush())
        .and_then(|_| fh.sync_all());
    drop(fh);
    let _ = fs::remove_file(&name);
    wrote.err().map(|e| os_error(&e, None))
}

/// The filesystem `path` sits on (`st_dev`): two paths on one device share its blocks.
pub fn device(path: &str) -> Result<u64, String> {
    fs::metadata(path)
        .map(|m| m.dev())
        .map_err(|e| os_error(&e, Some(path)))
}

pub fn disk_owner(
    conf: &TmpQuotaConfig,
    path: &str,
    dev_fn: &dyn Fn(&str) -> Result<u64, String>,
) -> Option<String> {
    let mine = dev_fn(path).ok()?;
    for owner in &conf.disk_paths {
        let expanded = expand_tilde(owner).to_string_lossy().into_owned();
        if dev_fn(&expanded).ok() == Some(mine) {
            return Some(owner.clone());
        }
    }
    None
}

/// Probe every path in `conf.paths` with injectable fs/quota/write/device probes (for deterministic testing).
#[allow(clippy::type_complexity)]
pub fn probe_with_dev(
    conf: &TmpQuotaConfig,
    uid: u32,
    fs_fn: &dyn Fn(&str) -> Result<(f64, f64), String>,
    quota_fn: &dyn Fn(&str, u32) -> Option<(f64, u64, u64)>,
    write_fn: &dyn Fn(&str, usize) -> Option<String>,
    dev_fn: &dyn Fn(&str) -> Result<u64, String>,
) -> Reading {
    let mut paths: Vec<(String, PathRow)> = Vec::new();
    let mut put = |path: &str, row: PathRow| match paths.iter_mut().find(|(p, _)| p == path) {
        Some(slot) => slot.1 = row,
        None => paths.push((path.to_string(), row)),
    };
    for path in &conf.paths {
        let (blocks, inodes) = match fs_fn(path) {
            Ok(r) => r,
            Err(why) => {
                put(
                    path,
                    PathRow {
                        status: "UNKNOWN".into(),
                        detail: format!("{path} does not read: {why}"),
                    },
                );
                continue;
            }
        };
        let q = quota_fn(path, uid);
        let failed = write_fn(path, conf.write_probe_bytes);
        let owner = disk_owner(conf, path, dev_fn);
        let mut over = Vec::new();
        if owner.is_none() && blocks > conf.max_pct {
            over.push(format!(
                "blocks {blocks:.0}% > tmp_quota.max_pct {}",
                trunc_i64(conf.max_pct)
            ));
        }
        if let Some((pct, used, limit)) = q {
            if pct > conf.max_pct {
                over.push(format!(
                    "uid {uid} quota {pct:.0}% ({:.1} of {:.1} GiB) > tmp_quota.max_pct {}",
                    used as f64 / GIB,
                    limit as f64 / GIB,
                    trunc_i64(conf.max_pct)
                ));
            }
        }
        if inodes > conf.max_inode_pct {
            over.push(format!(
                "inodes {inodes:.0}% > tmp_quota.max_inode_pct {}",
                trunc_i64(conf.max_inode_pct)
            ));
        }
        if let Some(why) = failed {
            over.push(format!("write probe refused: {why}"));
        }
        let quota_bit = q
            .map(|(pct, _, _)| format!(", uid quota {pct:.0}%"))
            .unwrap_or_default();
        let said = match owner.as_deref() {
            Some(owner) => {
                let where_fs = if owner == "/" {
                    "root fs".to_string()
                } else {
                    format!("fs of {owner}")
                };
                format!(
                    "on the {where_fs}; blocks {blocks:.0}% owned by the hub disk check (stack.hub.disk_free_min_pct {}), inodes {inodes:.0}%{quota_bit}",
                    crate::py_g(conf.disk_free_min_pct)
                )
            }
            None => format!("blocks {blocks:.0}%, inodes {inodes:.0}%{quota_bit}"),
        };
        if over.is_empty() {
            put(
                path,
                PathRow {
                    status: "GREEN".into(),
                    detail: format!("{path}: {said}"),
                },
            );
        } else {
            put(
                path,
                PathRow {
                    status: "RED".into(),
                    detail: format!("{path}: {}", over.join("; ")),
                },
            );
        }
    }
    let status = if paths.iter().any(|(_, r)| r.status == "RED") {
        "RED"
    } else if paths.is_empty() || paths.iter().any(|(_, r)| r.status == "UNKNOWN") {
        "UNKNOWN"
    } else {
        "GREEN"
    };
    let detail = if paths.is_empty() {
        "tmp_quota.paths names no path".to_string()
    } else {
        paths
            .iter()
            .map(|(_, r)| r.detail.as_str())
            .collect::<Vec<_>>()
            .join("; ")
    };
    Reading {
        status: status.into(),
        detail,
        paths,
    }
}

/// Probe every path in `conf.paths` with injectable fs/quota/write probes (for deterministic testing).
#[allow(clippy::type_complexity)]
pub fn probe_with(
    conf: &TmpQuotaConfig,
    uid: u32,
    fs_fn: &dyn Fn(&str) -> Result<(f64, f64), String>,
    quota_fn: &dyn Fn(&str, u32) -> Option<(f64, u64, u64)>,
    write_fn: &dyn Fn(&str, usize) -> Option<String>,
) -> Reading {
    probe_with_dev(conf, uid, fs_fn, quota_fn, write_fn, &device)
}

/// Probe every path in `conf.paths` using live OS readers.
pub fn probe(conf: &TmpQuotaConfig, uid: u32) -> Reading {
    let t = conf.read_timeout();
    with_bin_dir(conf.bin_dir.as_deref(), || {
        probe_with(conf, uid, &|p| fs_reading_within(p, t), &|p, u| quota_reading_within(p, u, t), &write_probe)
    })
}

fn reading_json(r: &Reading) -> Value {
    let mut paths_map = Map::new();
    for (p, row) in &r.paths {
        paths_map.insert(
            p.clone(),
            json!({
                "detail": row.detail,
                "status": row.status,
            }),
        );
    }
    json!({
        "detail": r.detail,
        "paths": paths_map,
        "status": r.status,
    })
}

// ---------------------------------------------------------------------------
// Remedy: stale entry discovery + move to `<trash_dir>/<YYYYMMDDTHHMMSSZ>/...`
// ---------------------------------------------------------------------------

/// Read `/proc/<pid>/{cwd,root}` for every numeric process directory whose symlinks read.
pub fn held_dirs() -> Vec<String> {
    let mut held = Vec::new();
    let Ok(rd) = fs::read_dir("/proc") else {
        return held;
    };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if name.is_empty() || !name.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        for link in ["cwd", "root"] {
            if let Ok(t) = fs::read_link(format!("/proc/{name}/{link}")) {
                held.push(t.to_string_lossy().to_string());
            }
        }
    }
    held
}

fn ismount(path: &str) -> bool {
    let Ok(st) = fs::symlink_metadata(path) else {
        return false;
    };
    if st.file_type().is_symlink() {
        return false;
    }
    let parent = format!("{}/..", path.trim_end_matches('/'));
    let Ok(pst) = fs::symlink_metadata(&parent) else {
        return false;
    };
    st.dev() != pst.dev() || st.ino() == pst.ino()
}

fn islink(path: &str) -> bool {
    fs::symlink_metadata(path)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
}

fn isdir(path: &str) -> bool {
    fs::metadata(path).map(|m| m.is_dir()).unwrap_or(false)
}

fn meta_stamp(st: &fs::Metadata) -> f64 {
    let m = st.mtime() as f64 + st.mtime_nsec() as f64 * 1e-9;
    let c = st.ctime() as f64 + st.ctime_nsec() as f64 * 1e-9;
    m.max(c)
}

fn walk_entry(path: &str, uid: u32, walk_max: u64) -> Option<(f64, f64)> {
    let st = fs::symlink_metadata(path).ok()?;
    if st.uid() != uid {
        return None;
    }
    let mut newest = meta_stamp(&st);
    let mut size = st.blocks() as f64 * 512.0;
    let mut seen = 1u64;
    if !isdir(path) || islink(path) {
        return Some((newest, size));
    }
    let mut unread = false;
    let mut stack = vec![path.to_string()];
    while let Some(root) = stack.pop() {
        let rd = match fs::read_dir(&root) {
            Ok(rd) => rd,
            Err(_) => {
                unread = true;
                continue;
            }
        };
        let mut dirs = Vec::new();
        for e in rd {
            let Ok(e) = e else {
                unread = true;
                break;
            };
            let full = join_str(&root, &e.file_name().to_string_lossy());
            seen += 1;
            if seen > walk_max {
                return None;
            }
            let inner = fs::symlink_metadata(&full).ok()?;
            if inner.uid() != uid {
                return None;
            }
            newest = newest.max(meta_stamp(&inner));
            size += inner.blocks() as f64 * 512.0;
            if isdir(&full) && !inner.file_type().is_symlink() && !ismount(&full) {
                dirs.push(full);
            }
        }
        stack.extend(dirs.into_iter().rev());
    }
    if unread {
        None
    } else {
        Some((newest, size))
    }
}

/// Discover `[(name, bytes)]` oldest-first that remedy may move out of `path`.
/// Skips `keep_prefixes`, symlinks, mounts, `held_dirs`, and `gc.protected_paths` (fail-closed!).
pub fn stale_entries(
    path: &str,
    conf: &TmpQuotaConfig,
    now: f64,
    uid: u32,
    held: &[String],
) -> Vec<(String, f64)> {
    let Ok(rd) = fs::read_dir(path) else {
        return Vec::new();
    };
    let active_fences = protected_fences(Some(&conf.protected_paths));
    let mut found: Vec<(f64, String, f64)> = Vec::new();
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        let full = join_str(path, &name);
        if conf
            .keep_prefixes
            .iter()
            .any(|k| name.starts_with(k.as_str()))
            || islink(&full)
            || ismount(&full)
        {
            continue;
        }
        if held
            .iter()
            .any(|w| w == &full || w.starts_with(&format!("{full}/")))
        {
            continue;
        }
        if is_protected(Path::new(&full), &active_fences) {
            continue;
        }
        if let Some((newest, size)) = walk_entry(&full, uid, conf.walk_max_entries) {
            if now - newest > conf.stale_s {
                found.push((newest, name, size));
            }
        }
    }
    found.sort_by(|a, b| {
        a.0.partial_cmp(&b.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.partial_cmp(&b.2).unwrap_or(std::cmp::Ordering::Equal))
    });
    found.into_iter().map(|(_, name, size)| (name, size)).collect()
}

fn copy_tree(src: &Path, dst: &Path) -> std::io::Result<()> {
    let st = fs::symlink_metadata(src)?;
    if st.file_type().is_symlink() {
        std::os::unix::fs::symlink(fs::read_link(src)?, dst)?;
    } else if st.is_dir() {
        fs::create_dir(dst)?;
        for e in fs::read_dir(src)? {
            let e = e?;
            copy_tree(&e.path(), &dst.join(e.file_name()))?;
        }
        fs::set_permissions(dst, st.permissions())?;
    } else {
        fs::copy(src, dst)?;
    }
    if !st.file_type().is_symlink() {
        let times = fs::FileTimes::new()
            .set_accessed(st.accessed()?)
            .set_modified(st.modified()?);
        match fleetd_infra::fs::open_no_follow(dst, OpenOptions::new().read(true), true) {
            Ok(f) => {
                let _ = f.set_times(times);
            }
            Err(e) if fleetd_infra::fs::is_symlink_error(&e) => return Err(e),
            Err(_) => {}
        }
    }
    Ok(())
}

fn move_entry(src: &str, dst: &str) -> Result<(), String> {
    match fs::rename(src, dst) {
        Ok(()) => Ok(()),
        Err(e) if e.raw_os_error() == Some(EXDEV_ERRNO) => {
            copy_tree(Path::new(src), Path::new(dst)).map_err(|e| os_error(&e, Some(dst)))?;
            let st = fs::symlink_metadata(src).map_err(|e| os_error(&e, Some(src)))?;
            if st.is_dir() {
                fs::remove_dir_all(src).map_err(|e| os_error(&e, Some(src)))
            } else {
                fs::remove_file(src).map_err(|e| os_error(&e, Some(src)))
            }
        }
        Err(e) => Err(os_error(&e, Some(src))),
    }
}

fn resolved_trash_dir(conf: &TmpQuotaConfig) -> String {
    if conf.trash_dir.is_empty() {
        expand_tilde("~/.trash/tmp-quota")
            .to_string_lossy()
            .into_owned()
    } else {
        expand_tilde(&conf.trash_dir).to_string_lossy().into_owned()
    }
}

fn fmt_stamp_compact(now: f64) -> String {
    if let Some(ts) = UtcTimestamp::from_unix_parts(now as i64, 0) {
        let iso = ts.format_utc_seconds(); // YYYY-MM-DDTHH:MM:SSZ
        return iso.replace(['-', ':'], "");
    }
    format!("{}Z", now as i64)
}

fn fmt_ymdhm(secs: f64) -> String {
    if let Some(ts) = UtcTimestamp::from_unix_parts(secs as i64, 0) {
        let iso = ts.format_utc_seconds();
        if iso.len() >= 16 {
            return format!("{}Z", &iso[..16]);
        }
    }
    format!("{}", secs as i64)
}

/// Move stale entries out of each RED path in `conf.remedy_paths` into `<trash_dir>/<YYYYMMDDTHHMMSSZ>/...`.
pub fn remedy_with_held(
    conf: &TmpQuotaConfig,
    reading: &Reading,
    now: f64,
    uid: u32,
    held: &[String],
) -> String {
    let red: Vec<&String> = conf
        .remedy_paths
        .iter()
        .filter(|p| {
            reading
                .paths
                .iter()
                .any(|(q, row)| q == *p && row.status == "RED")
        })
        .collect();
    if red.is_empty() {
        return "no RED path is in tmp_quota.remedy_paths; moved nothing".to_string();
    }
    let dest = join_str(&resolved_trash_dir(conf), &fmt_stamp_compact(now));
    let mut budget = conf.remedy_max_bytes;
    let mut said = Vec::new();
    for path in red {
        let mut moved = 0.0f64;
        let mut over = 0u64;
        for (name, size) in stale_entries(path, conf, now, uid, held) {
            if size > budget {
                over += 1;
                continue;
            }
            let sanitized = path.trim_matches('/').replace('/', "_");
            let target = join_str(&join_str(&dest, &sanitized), &name);
            let parent = Path::new(&target)
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_default();
            let src = join_str(path, &name);
            let done = fs::create_dir_all(&parent)
                .map_err(|e| os_error(&e, Some(&parent.to_string_lossy())))
                .and_then(|_| move_entry(&src, &target));
            if let Err(why) = done {
                said.push(format!("{path}/{name} did not move: {why}"));
                continue;
            }
            budget -= size;
            moved += size;
            said.push(format!("moved {path}/{name} ({:.1} MiB)", size / MIB));
        }
        if over > 0 {
            said.push(format!(
                "{path}: {over} stale entr(ies) kept past tmp_quota.remedy_max_bytes"
            ));
        } else if moved == 0.0 {
            said.push(format!(
                "{path}: nothing stale past tmp_quota.stale_s {} s to move",
                trunc_i64(conf.stale_s)
            ));
        }
    }
    let into = if isdir(&dest) {
        format!("; into {dest}")
    } else {
        String::new()
    };
    format!("{}{into}", said.join("; "))
}

// ---------------------------------------------------------------------------
// Episode & page-once state (`<fleet_global>/tmp-quota.json`)
// ---------------------------------------------------------------------------

/// The episode record: missing (`NotFound`) is an empty map; a record that cannot be read (permission, I/O, a link at the path) is Err naming why.
fn read_record(path: &Path) -> Result<Map<String, Value>, String> {
    let bytes = match fleetd_infra::fs::read_regular(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Map::new()),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let text = String::from_utf8_lossy(&bytes);
    Ok(match serde_json::from_str::<Value>(&text) {
        Ok(Value::Object(m)) => m,
        _ => Map::new(),
    })
}

fn write_record(path: &Path, doc: &Value) {
    if let Ok(text) = serde_json::to_string_pretty(doc) {
        let _ = atomic_write_bytes(path, text.as_bytes());
    }
}

fn build_record(episode: Option<Map<String, Value>>, reading: &Reading, now: f64) -> Value {
    json!({
        "at": now,
        "episode": episode.map(Value::Object).unwrap_or(Value::Null),
        "last": reading_json(reading),
    })
}

/// Run one tmp-quota pass with injectable probes and pager -> `(rc, lines)`.
#[allow(clippy::too_many_arguments)]
#[allow(clippy::type_complexity)]
pub fn run_pass_with(
    conf: &TmpQuotaConfig,
    fleet_global: &Path,
    now: f64,
    apply: bool,
    uid: u32,
    fs_fn: &dyn Fn(&str) -> Result<(f64, f64), String>,
    quota_fn: &dyn Fn(&str, u32) -> Option<(f64, u64, u64)>,
    write_fn: &dyn Fn(&str, usize) -> Option<String>,
    held: &[String],
    pager: &dyn Fn(&str) -> bool,
) -> (i32, Vec<String>) {
    let state_path = fleet_global.join(TMP_QUOTA_STATE_NAME);
    let rec = match read_record(&state_path) {
        Ok(rec) => rec,
        Err(why) => return (1, vec![format!("tmp quota: the episode record does not read ({why}); nothing done")]),
    };
    let reading = probe_with(conf, uid, fs_fn, quota_fn, write_fn);
    let mut lines = vec![format!("tmp quota: {}: {}", reading.status, reading.detail)];
    if !apply {
        return (if reading.status == "RED" { 1 } else { 0 }, lines);
    }
    let mut episode = match rec.get("episode") {
        Some(Value::Object(m)) if !m.is_empty() => Some(m.clone()),
        _ => None,
    };
    if reading.status != "RED" {
        if let Some(ep) = episode.as_ref() {
            if reading.status == "GREEN" {
                let since = ep.get("since").and_then(Value::as_f64).unwrap_or(now);
                let remedies = ep.get("remedies").and_then(Value::as_i64).unwrap_or(0);
                lines.push(format!(
                    "tmp quota: the episode since {} ended after {remedies} remedy pass(es)",
                    fmt_ymdhm(since)
                ));
                episode = None;
            }
        }
        write_record(&state_path, &build_record(episode, &reading, now));
        return (0, lines);
    }
    let mut ep = episode.unwrap_or_else(|| {
        let mut m = Map::new();
        m.insert("since".into(), json!(now));
        m.insert("remedies".into(), json!(0));
        m.insert("paged".into(), json!(false));
        m
    });
    let did = remedy_with_held(conf, &reading, now, uid, held);
    let remedies = ep.get("remedies").and_then(Value::as_i64).unwrap_or(0) + 1;
    ep.insert("remedies".into(), json!(remedies));
    lines.push(format!("tmp quota: remedy {remedies}: {did}"));
    let already_paged = ep.get("paged").and_then(Value::as_bool).unwrap_or(false);
    if remedies > conf.page_after_remedies && !already_paged {
        let text = format!(
            "Scratch space is still over its bar after {} remedies: {}. Last remedy: {did}",
            remedies - 1,
            reading.detail
        );
        let paged = pager(&text);
        ep.insert("paged".into(), json!(paged));
        lines.push(format!(
            "tmp quota: owner {} once for this episode",
            if paged {
                "pushed"
            } else {
                "NOT pushed (no channel took it); the unit's failure stands"
            }
        ));
    }
    write_record(&state_path, &build_record(Some(ep), &reading, now));
    (1, lines)
}

/// Run one tmp-quota pass using live OS probes.
pub fn run_pass(
    conf: &TmpQuotaConfig,
    fleet_global: &Path,
    now: f64,
    apply: bool,
    uid: u32,
    pager: &dyn Fn(&str) -> bool,
) -> (i32, Vec<String>) {
    let held = held_dirs();
    let t = conf.read_timeout();
    run_pass_with(
        conf,
        fleet_global,
        now,
        apply,
        uid,
        &|p| fs_reading_within(p, t),
        &|p, u| quota_reading_within(p, u, t),
        &write_probe,
        &held,
        pager,
    )
}

pub fn serve_tmp_quota(
    args: &[&str],
    conf: &TmpQuotaConfig,
    fleet_global: &Path,
    now: f64,
    pager: &dyn Fn(&str) -> bool,
) -> CommandOutput {
    if args
        .iter()
        .take_while(|a| **a != "--")
        .any(|a| *a == "--help" || *a == "-h")
    {
        return CommandOutput::ok(TMP_QUOTA_USAGE, json!({ "usage": TMP_QUOTA_USAGE }));
    }
    if args.len() != 1 || (args[0] != "run" && args[0] != "check") {
        return CommandOutput::err(2, TMP_QUOTA_USAGE, json!({ "usage": TMP_QUOTA_USAGE }));
    }
    let apply = args[0] == "run";
    let (rc, lines) = run_pass(conf, fleet_global, now, apply, current_uid(), pager);
    let text = lines.join("\n");
    CommandOutput {
        rc,
        stdout: text,
        stderr: String::new(),
        payload: json!({ "rc": rc, "lines": lines }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unreadable_tmp_quota_record_is_named_and_never_written_over() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("tmp-quota-unreadable-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        // This pass owns the simulated 95% reading even when the temp directory shares a device with / or ~.
        let conf = TmpQuotaConfig { paths: vec![root.to_string_lossy().into_owned()], disk_paths: vec![], ..Default::default() };
        let pager = |_: &str| true;
        // Positive control: no record yet reads as none and a RED pass writes one.
        let (rc, lines) = run_pass_with(&conf, &root, 1_800_000_000.0, true, 1000, &|_| Ok((95.0, 10.0)), &|_, _| None, &|_, _| None, &[], &pager);
        assert_eq!(rc, 1, "{lines:?}");
        let path = root.join(TMP_QUOTA_STATE_NAME);
        let before = fs::read(&path).unwrap();
        assert!(serde_json::from_slice::<Value>(&before).unwrap()["episode"].is_object());
        // A link at the record's path is not followed: named, nothing written over it, rc 1.
        fs::remove_file(&path).unwrap();
        let elsewhere = root.join("elsewhere.json");
        fs::write(&elsewhere, &before).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &path).unwrap();
        let (rc_link, lines_link) = run_pass_with(&conf, &root, 1_800_000_001.0, true, 1000, &|_| Ok((95.0, 10.0)), &|_, _| None, &|_, _| None, &[], &pager);
        assert_eq!(rc_link, 1, "{lines_link:?}");
        assert!(lines_link.iter().any(|l| l.contains("the episode record does not read")), "{lines_link:?}");
        assert!(fs::symlink_metadata(&path).unwrap().file_type().is_symlink(), "the link is left as it was");
        assert_eq!(fs::read(&elsewhere).unwrap(), before, "nothing was written through the link");
        // An unreadable regular file (mode 000) is named too, under a uid that the mode holds off (the test uid here).
        fs::remove_file(&path).unwrap();
        fs::write(&path, &before).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
        let readable = fs::File::open(&path).is_ok();
        if !readable {
            let (rc_perm, lines_perm) = run_pass_with(&conf, &root, 1_800_000_003.0, true, 1000, &|_| Ok((95.0, 10.0)), &|_, _| None, &|_, _| None, &[], &pager);
            assert_eq!(rc_perm, 1, "{lines_perm:?}");
            assert!(lines_perm.iter().any(|l| l.contains("the episode record does not read")), "{lines_perm:?}");
        }
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(fs::read(&path).unwrap(), before, "the record was never written over");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn disk_owner_distinguishes_root_fs_var_tmp_from_separate_tmp_mount() {
        let conf = TmpQuotaConfig {
            paths: vec!["/tmp".into(), "/var/tmp".into()],
            max_pct: 85.0,
            max_inode_pct: 85.0,
            disk_paths: vec!["/".into()],
            disk_free_min_pct: 8.0,
            ..Default::default()
        };
        let dev = |p: &str| match p {
            "/" | "/var/tmp" => Ok(100),
            "/tmp" => Ok(200),
            _ => Err("missing".into()),
        };

        // /var/tmp on root fs at 89% blocks is GREEN; /tmp on its own mount at 20% is GREEN.
        let r = probe_with_dev(
            &conf,
            1000,
            &|p| Ok(if p == "/var/tmp" { (89.0, 10.0) } else { (20.0, 5.0) }),
            &|_, _| None,
            &|_, _| None,
            &dev,
        );
        assert_eq!(r.status, "GREEN", "{r:?}");
        let var_row = &r.paths.iter().find(|(p, _)| p == "/var/tmp").unwrap().1;
        assert_eq!(
            var_row.detail,
            "/var/tmp: on the root fs; blocks 89% owned by the hub disk check (stack.hub.disk_free_min_pct 8), inodes 10%"
        );

        // /tmp on its own mount at 89% blocks is STILL RED.
        let r_tmp_red = probe_with_dev(
            &conf,
            1000,
            &|_| Ok((89.0, 10.0)),
            &|_, _| None,
            &|_, _| None,
            &dev,
        );
        assert_eq!(r_tmp_red.status, "RED", "{r_tmp_red:?}");
        let tmp_row = &r_tmp_red.paths.iter().find(|(p, _)| p == "/tmp").unwrap().1;
        assert_eq!(tmp_row.status, "RED");
        assert!(tmp_row.detail.contains("blocks 89% > tmp_quota.max_pct 85"));
        let var_row2 = &r_tmp_red.paths.iter().find(|(p, _)| p == "/var/tmp").unwrap().1;
        assert_eq!(var_row2.status, "GREEN");
    }
}
