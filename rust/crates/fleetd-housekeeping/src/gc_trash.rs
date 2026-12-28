//! The trash reap: the one place in the fleet where removal, not a move, is correct (`fleet gc` step `trash-reap`).
//!
//! Every retired thing is moved under the trash root; this pass deletes what sat there past `trash.retention_days` (or,
//! on the alarm path, oldest first past `trash.min_age_h` until free space clears the bar: the greater of measured fill need and
//! the stack disk floor, or `trash.alarm_free_pct` if measurement is unavailable or disabled). AGE IS NEVER
//! GUESSED: a pass directory's stamp, else the entry's mtime; an unknown age keeps. The root is refused when it names
//! nothing, a symlink, a non-directory, `/` or the home directory. Each unit is re-lstat'ed and its identity compared with
//! the scan's before removal; a link is unlinked, never followed; a tree with a device node is kept whole. A pass that
//! cannot write its manifest deletes nothing. Dry is the default, and the only pass that judges by current age: an apply is
//! always bound to a reviewed dry manifest (below), so there is no apply that rescans and deletes.
//!
//! A fenced unit (gc.protected_paths, or a release-owned subtree, `RELEASE_OWNED`) is refused when the pass selects
//! candidates, so the dry preview and its manifest never propose what an apply would refuse, and refused again at
//! delete(). Each root (the configured one, then every registered per-mount trash, or only the roots --root names) writes
//! its own manifest; the report carries each root's manifest and totals (`roots`) and their sum (`roots_totals`) beside
//! the first root's fields.
//!
//! A reviewed dry pass binds its apply: `fleet gc --step trash-reap --apply --manifest PATH --manifest-sha256 HEX`
//! reads that dry manifest once, refuses it unless the very bytes it parses hash to the reviewed HEX, and deletes
//! only the entries it lists that still qualify now (same root, same relative path, same kind and full identity:
//! device, inode, mode, size and nanosecond mtime; still past the bound; not fenced). An entry that no longer
//! qualifies is skipped with its reason; an entry the manifest does not list is never touched, however old it has
//! grown since. A manifest naming a fenced unit is refused whole, a manifest without entry identity (version 1) is
//! refused, and an incomplete process census is UNKNOWN custody, so nothing is deleted. The apply's report and its
//! own manifest carry the approved manifest's path and sha256, so a reviewer's AGREE names exactly what ran. A
//! listed unit must also be unchanged inside, not only at its top: the dry pass reads the wall clock before it
//! reads the trash (`read_at_ns` in its header), and the apply keeps any unit under which a node's ctime is later
//! than that read (`unchanged_inside`), so an in-place edit deep in a tree, which leaves the top directory's
//! identity alone, keeps it; removal reads each node again as it descends, before unlinking it
//! (`delete_unchanged`). Only an absent read time is a legacy manifest; a present one that is not a positive
//! integer refuses the manifest, and one in the future keeps. The resident's own scheduled pass deletes only with
//! `trash.reap_apply` on, and only positively released waste (`released`): never a work gc room, never a unit
//! holding git history unless the disk step's ledger names it a cache it moved; every other entry past the bound is
//! kept with its reason before it can take a slot of the cap, for a reviewed apply. It writes each root's dry
//! manifest, its writer hashing every byte it writes, then applies bound to that manifest (`apply_own_pass`): the
//! file must hash to the writer's digest and carry the same root and read time, and every listed entry is
//! re-qualified; an unlisted one is never touched. The apply stops at the step's CPU budget (`Opts::cpu_until`) as
//! at the per-pass cap. With it off, a scheduled pass only lists. No pass deletes by rescan: an asked apply still
//! needs a reviewed manifest and its sha256.
//!
//! The per-pass cap is shared across the roots a pass runs: each root gets an even share of what is left, rounded up, and
//! what a root does not use carries to the roots after it; each pass of several roots starts one root later than the one
//! before it (`ROTATION_NAME`), so a cap smaller than the roots still reaches every root in turn.
//!
//! The manifest is JSON lines, in this order: the header; on a bound apply, one `skipped` entry row per listed unit that no
//! longer qualifies, with its reason; one entry row per unit acted on (`would-delete` on a dry pass; `delete_intent`, then
//! `deleted` or `failed`, on an apply); one `kept` entry row per unit kept, with its reason; then the totals, whose
//! `kept` counts those rows. An apply binds only the `would-delete` rows; a `kept` row is the reviewer's record and binds
//! nothing.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use fleetd_infra::fs::{DirStack, EntryStat, HeldDirectory};
use serde_json::{json, Map, Value};

use crate::gc_retain::{create_dir_0700, expand_user, mount_settings, mounts, parse_compact, registered, stamp_of, MOUNT_REGISTRY};
use crate::settings::Settings;

pub const DAY: f64 = 86400.0;
pub const HOUR: f64 = 3600.0;
/// Version 2: each entry row carries its unit's identity, which an apply bound to the manifest compares (version 1 did not).
pub const MANIFEST_VERSION: i64 = 2;

/// The pass refused, or one unit may not act; nothing was removed for it.
#[derive(Debug)]
pub enum Why {
    Refused(String),
    Unknown(String),
}

impl std::fmt::Display for Why {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { match self { Why::Refused(s) | Why::Unknown(s) => f.write_str(s) } }
}

/// Top-level trash names another owner holds in custody: the release gc (door.gc_trash) moves each release it collects to <trash>/door-gc/<releases dir>/<name>.<ns>, and only its own custody check may empty it.
pub const RELEASE_OWNED: [&str; 1] = ["door-gc"];

fn under(path: &str, base: &str) -> bool { path == base || path.starts_with(&format!("{}/", base.trim_end_matches('/'))) }
fn real(p: &Path) -> String { crate::prune::lenient_realpath(p).to_string_lossy().into_owned() }
fn abspath(p: &Path) -> PathBuf { if p.is_absolute() { normalize(p) } else { normalize(&std::env::current_dir().unwrap_or_default().join(p)) } }

/// os.path.normpath of an absolute path.
pub(crate) fn normalize(p: &Path) -> PathBuf {
    let mut out: Vec<String> = Vec::new();
    for part in p.to_string_lossy().split('/') {
        match part {
            "" | "." => {}
            ".." => {
                out.pop();
            }
            x => out.push(x.to_string()),
        }
    }
    PathBuf::from(format!("/{}", out.join("/")))
}

fn home_real() -> String { real(&expand_user("~")) }

/// (the configured path, its realpath) of the trash root, or the refusal.
pub fn root_of(settings: &Settings) -> Result<(PathBuf, String), String> {
    let raw = settings.text("trash.root").trim().to_string();
    if raw.is_empty() {
        return Err("trash.root names no trash root".into());
    }
    let configured = abspath(&expand_user(&raw));
    if fs::symlink_metadata(&configured).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(format!("trash.root is a symlink ({} -> {}); refusing to reap through it", configured.display(), real(&configured)));
    }
    if !configured.is_dir() {
        return Err(format!("trash.root ({}) is not a directory", configured.display()));
    }
    let root = real(&configured);
    if root == "/" {
        return Err("trash.root resolves to /; refusing to reap a filesystem root".into());
    }
    if root == home_real() {
        return Err("trash.root resolves to the home directory; refusing to reap it".into());
    }
    Ok((configured, root))
}

fn is_stamp(name: &str) -> bool {
    let b = name.as_bytes();
    b.len() == 16 && b[..8].iter().all(u8::is_ascii_digit) && b[8] == b'T' && b[9..15].iter().all(u8::is_ascii_digit) && b[15] == b'Z'
}

/// The stamp a pass directory's name carries in `container`: the name itself, or, in the disk step's two folders, the part
/// before `-<n>` (it gives each entry it moves a folder of its own, gc_disk.rs).
fn pass_stamp<'a>(container: &str, name: &'a str) -> Option<&'a str> {
    if is_stamp(name) { return Some(name); }
    let (stamp, n) = name.split_once('-')?;
    let ours = [crate::gc_disk::ESTATE_SUBDIR, crate::gc_disk::CACHE_SUBDIR].contains(&container);
    (ours && is_stamp(stamp) && !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())).then_some(stamp)
}

/// The UTC instant a pass-directory name carries, or None.
pub fn stamp_time(name: &str) -> Option<f64> { is_stamp(name).then(|| parse_compact(&name[..15])).flatten() }

pub fn kind_of(md: &fs::Metadata) -> &'static str {
    let t = md.file_type();
    use std::os::unix::fs::FileTypeExt;
    if t.is_symlink() { "symlink" } else if t.is_dir() { "directory" } else if t.is_file() { "regular file" }
    else if t.is_fifo() { "fifo" } else if t.is_socket() { "socket" }
    else if t.is_char_device() || t.is_block_device() { "device" } else { "unknown" }
}

/// (device, inode, mode, size, mtime in ns) of one entry, read without following a link.
pub type Ident = (u64, u64, u32, u64, i128);

fn identity(md: &fs::Metadata) -> Ident { (md.dev(), md.ino(), md.mode(), md.size(), md.mtime() as i128 * 1_000_000_000 + md.mtime_nsec() as i128) }
/// An identity as a manifest row writes it: [dev, ino, mode, size, mtime_ns].
pub(crate) fn ident_json(id: &Ident) -> Value { json!([id.0, id.1, id.2, id.3, id.4 as i64]) }
pub(crate) fn ident_of(v: &Value) -> Option<Ident> {
    let a = v.as_array().filter(|a| a.len() == 5)?;
    Some((a[0].as_u64()?, a[1].as_u64()?, u32::try_from(a[2].as_u64()?).ok()?, a[3].as_u64()?, a[4].as_i64()? as i128))
}
fn mtime_f(md: &fs::Metadata) -> f64 { md.mtime() as f64 + md.mtime_nsec() as f64 / 1e9 }
/// When a directory last entered the place it sits, at the latest: a rename into the trash keeps the directory's own mtime
/// and sets only its ctime, and no utime call can set a ctime back, so the later of the two never predates the move.
fn moved_in_f(md: &fs::Metadata) -> f64 { mtime_f(md).max(md.ctime() as f64 + md.ctime_nsec() as f64 / 1e9) }

/// (age in seconds, basis), or (None, why).
pub fn age_of(name: &str, mtime: f64, now: f64) -> (Option<f64>, String) {
    if let Some(t) = stamp_time(name) {
        return (Some(now - t), "stamp".into());
    }
    if mtime > 0.0 {
        return (Some(now - mtime), "mtime".into());
    }
    (None, "its mtime is not set".into())
}

/// Effective age for one scanned unit, respecting any mixed-container timestamp floor so a stamp-named
/// subdirectory inside a recently trashed non-pass directory is never aged backwards by its filename.
fn unit_age(u: &Unit, now: f64) -> (Option<f64>, String) {
    let stamp = u.rel.split_once('/').and_then(|(container, name)| pass_stamp(container, name));
    let (age, basis) = age_of(stamp.unwrap_or(&u.name), u.mtime, now);
    let Some(floor) = u.floor_time else { return (age, basis); };
    if floor <= 0.0 { return (None, "its container's trash time is not set".into()); }
    match age {
        Some(a) if now - floor < a => (Some(now - floor), "container ctime".into()),
        other => (other, basis),
    }
}

#[derive(Clone, Debug)]
pub struct Unit {
    pub path: PathBuf,
    pub name: String,
    pub rel: String,
    pub parent: PathBuf,
    pub parent_real: String,
    pub kind: &'static str,
    pub identity: Ident,
    pub mtime: f64,
    pub floor_time: Option<f64>,
    pub age: Option<f64>,
    pub basis: String,
}

#[derive(Clone, Debug)]
pub struct Keep {
    pub rel: String,
    pub reason: String,
}

fn err_name(e: &std::io::Error) -> String { crate::py_exc_name(e) }

pub(crate) fn unit(path: PathBuf, name: &str, parent: &Path, rel: String) -> std::io::Result<Unit> {
    let md = fs::symlink_metadata(&path)?;
    Ok(Unit { path, name: name.into(), rel, parent: parent.to_path_buf(), parent_real: real(parent), kind: kind_of(&md),
              identity: identity(&md), mtime: mtime_f(&md), floor_time: None, age: None, basis: String::new() })
}

fn sorted_names(dir: &Path) -> std::io::Result<Vec<String>> {
    let mut names: Vec<String> = fs::read_dir(dir)?.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    names.sort();
    Ok(names)
}

/// (units, keeps) of one root, no writes. Err when the root itself cannot be listed.
pub fn scan(root: &Path) -> std::io::Result<(Vec<Unit>, Vec<Keep>)> {
    let (mut units, mut keeps) = (Vec::new(), Vec::new());
    for name in sorted_names(root)? {
        if name == MOUNT_REGISTRY {
            continue;
        }
        let path = root.join(&name);
        let md = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(e) => {
                keeps.push(Keep { rel: name, reason: format!("its name cannot be read ({})", err_name(&e)) });
                continue;
            }
        };
        if md.is_dir() {
            let children = match sorted_names(&path) {
                Ok(c) => c,
                Err(e) => {
                    keeps.push(Keep { rel: name, reason: format!("its directory cannot be read ({})", err_name(&e)) });
                    continue;
                }
            };
            let child_meta: Vec<_> = children.into_iter().map(|c| (fs::symlink_metadata(path.join(&c)), c)).collect();
            let is_stamp_dir = |(m, c): &(std::io::Result<fs::Metadata>, String)| pass_stamp(&name, c).is_some() && m.as_ref().is_ok_and(|cm| cm.is_dir());
            if child_meta.iter().any(is_stamp_dir) {
                // Clamp stamp children of a mixed container by when it entered the trash (its ctime: a rename keeps the old mtime).
                let floor = (!child_meta.iter().all(is_stamp_dir)).then(|| moved_in_f(&md));
                for (cm, child) in child_meta {
                    let rel = format!("{name}/{child}");
                    match cm {
                        Ok(cm) if pass_stamp(&name, &child).is_some() && cm.is_dir() => match unit(path.join(&child), &child, &path, rel.clone()) {
                            Ok(mut u) => { u.floor_time = floor; units.push(u); }
                            Err(e) => keeps.push(Keep { rel, reason: format!("its name cannot be read ({})", err_name(&e)) }),
                        },
                        Ok(_) => keeps.push(Keep { rel, reason: format!("non-stamp sibling inside pass directory {name}; kept") }),
                        Err(e) => keeps.push(Keep { rel, reason: format!("its name cannot be read ({})", err_name(&e)) }),
                    }
                }
                continue;
            }
        }
        match unit(path, &name, root, name.clone()) {
            Ok(u) => units.push(u),
            Err(e) => keeps.push(Keep { rel: name, reason: format!("its name cannot be read ({})", err_name(&e)) }),
        }
    }
    Ok((units, keeps))
}

fn euid() -> u32 {
    fleetd_infra::peer::effective_uid()
}

fn clearable_stat(st: &EntryStat) -> bool { st.uid == euid() || euid() == 0 || st.mode & 0o003 == 0o003 }
fn blocks_stat(st: &EntryStat) -> u64 { let a = st.blocks.saturating_mul(512); if a == 0 { st.size } else { a } }
fn identity_stat(st: &EntryStat) -> Ident { (st.dev, st.ino, st.mode, st.size, st.mtime as i128 * 1_000_000_000 + st.mtime_nsec as i128) }

fn check_mount(root_mount: &mut Option<(u64, Option<u64>)>, here: &Path, here_dev: u64, here_mnt: Option<u64>) -> Result<u64, Why> {
    match *root_mount {
        None if EntryStat::same_mount(here_dev, here_mnt, here_dev, here_mnt) => { *root_mount = Some((here_dev, here_mnt)); Ok(here_dev) }
        Some((d, m)) if EntryStat::same_mount(d, m, here_dev, here_mnt) => Ok(d),
        _ => Err(Why::Unknown(format!("{} is on another filesystem (or mount identity unknown); kept", here.display()))),
    }
}

/// Cap open directory fds during deep iterative walks so trees deeper than RLIMIT_NOFILE never hit EMFILE.
const MAX_OPEN_DIRS: usize = 64;

/// Read move-time `(bytes, nodes)` from a directory unit's manifest (`collect.json` or `.trash-size.json`)
/// without following symlinks, avoiding an O(trash) recursive walk on normal dry passes.
fn manifest_size(unit_path: &Path, kind: &str) -> Option<(u64, u64)> {
    if kind != "directory" {
        return None;
    }
    const MAX_BYTES: u64 = 64 << 10;
    for name in ["collect.json", crate::gc_retain::SIZE_MANIFEST_NAME] {
        let p = unit_path.join(name);
        let Ok((raw, _)) = fleetd_infra::fs::read_no_follow(&p, MAX_BYTES, false) else { continue };
        let Ok(doc) = serde_json::from_slice::<Value>(&raw) else { continue };
        if let Some(bytes) = doc.get("bytes").and_then(Value::as_u64) {
            let nodes = doc.get("nodes").and_then(Value::as_u64).unwrap_or(1);
            return Some((bytes, nodes));
        }
    }
    None
}

/// (allocated bytes, nodes) of one unit, never following a link; Unknown keeps the unit whole.
pub fn measure(path: &Path) -> Result<(u64, u64), Why> {
    measure_with_mount(path, |_, st| (st.dev(), st.mnt_id()))
}

fn measure_with_mount(path: &Path, mount_of: impl FnMut(&Path, &EntryStat) -> (u64, Option<u64>)) -> Result<(u64, u64), Why> {
    walk(path, mount_of).map(|w| (w.size, w.nodes))
}

/// What one descriptor walk of a unit read: its allocated bytes and nodes, and its newest ctime (ns; a node whose ctime
/// cannot be read counts as newer than any bound) and the node that has it.
struct Walk {
    size: u64,
    nodes: u64,
    newest: i128,
    newest_at: PathBuf,
}

fn walk(path: &Path, mount_of: impl FnMut(&Path, &EntryStat) -> (u64, Option<u64>)) -> Result<Walk, Why> {
    walk_checked(path, mount_of, |_, _| Ok(()))
}

fn walk_checked(path: &Path, mut mount_of: impl FnMut(&Path, &EntryStat) -> (u64, Option<u64>),
                check: impl Fn(&Path, &str) -> Result<(), Why>) -> Result<Walk, Why> {
    let read_err = |p: &Path, e: std::io::Error| Why::Unknown(format!("{} cannot be read ({})", p.display(), err_name(&e)));
    let (root_parent, unit_name, parent_path) = HeldDirectory::open_parent_of(path).map_err(|e| read_err(path, e))?;
    let parent_st = root_parent.stat().map_err(|e| read_err(&parent_path, e))?;
    // Seed from the holding directory, not the unit itself, so a unit that is a mount point hits the boundary.
    let (mut root_mount, mut size, mut nodes) = (Some(mount_of(&parent_path, &parent_st)), 0u64, 0u64);
    let (mut newest, mut newest_at) = (i128::MIN, path.to_path_buf());
    let mut stack = DirStack::new(root_parent, MAX_OPEN_DIRS).map_err(|e| read_err(&parent_path, e))?;
    let mut pending = Some((unit_name, path.to_path_buf(), parent_path));
    loop {
        let (name, here, pdisp, from_root) = match pending.take() {
            Some((n, h, p)) => (n, h, p, true),
            None => match stack.next_entry() {
                Some((n, h, p)) => (n, h, p, false),
                None if stack.is_empty() => break,
                None => { stack.pop_dir().map_err(|e| Why::Unknown(format!("directory cannot be read ({})", err_name(&e))))?; continue; }
            },
        };
        let st = stack.active_dir().stat_child(&name).map_err(|e| read_err(&here, e))?;
        let (here_dev, here_mnt) = mount_of(&here, &st);
        check_mount(&mut root_mount, &here, here_dev, here_mnt)?;
        let kind = st.kind();
        if matches!(kind, "device" | "unknown") {
            return Err(Why::Unknown(format!("{} holds a {kind} ({})", pdisp.display(), here.display())));
        }
        check(&here, kind)?;
        size = size.saturating_add(blocks_stat(&st));
        nodes = nodes.saturating_add(1);
        let c = st.ctime_ns().unwrap_or(i128::MAX);
        if c > newest {
            (newest, newest_at) = (c, here.clone());
        }
        if kind == "directory" {
            let list_err = |e: std::io::Error| Why::Unknown(format!("{} cannot be listed ({})", here.display(), err_name(&e)));
            let dir = (if from_root { stack.root_parent().open_dir_child(&name) } else { stack.open_child_dir(|d| d.open_dir_child(&name)) }).map_err(list_err)?;
            let ost = dir.stat().map_err(|e| read_err(&here, e))?;
            if !ost.matches_mount(st.dev, st.mnt_id) || ost.ino != st.ino {
                return Err(Why::Unknown(format!("{} changed during measure; kept", here.display())));
            }
            let children = dir.list_names().map_err(list_err)?;
            if !children.is_empty() && !clearable_stat(&st) {
                return Err(Why::Unknown(format!("{} is read-only and owned by uid {}, not this user; its entries cannot be removed", here.display(), st.uid)));
            }
            stack.push(name, here, st, dir, children);
        }
    }
    Ok(Walk { size, nodes, newest, newest_at })
}

pub fn percent(total: u64, free: u64) -> Option<f64> {
    (total > 0).then(|| 100.0 * free as f64 / total as f64)
}

type MountFn<'a> = &'a mut dyn FnMut(&Path, &EntryStat) -> (u64, Option<u64>);

#[allow(clippy::too_many_arguments)]
fn delete_tree_at(
    root_parent: HeldDirectory, unit_name: &OsStr, unit_display: &Path, mut root_mount: Option<(u64, Option<u64>)>,
    expected_ident: Option<Ident>, root_anchor: Option<(u64, u64, Option<u64>)>, max_open: usize, changed_after: Option<i128>,
    after_list: &mut dyn FnMut(&Path), mount_of: MountFn<'_>,
) -> Result<u64, Why> {
    let io_err = |op: &str, p: &Path, e: std::io::Error| Why::Unknown(format!("{} cannot be {op} ({})", p.display(), err_name(&e)));
    let no_custody = |p: &Path, e: std::io::Error| Why::Refused(format!("{} moved outside custody ({e})", p.display()));
    let unlink_err = |p: &Path, e: std::io::Error| if e.kind() == std::io::ErrorKind::PermissionDenied || e.to_string().contains("custody") { no_custody(p, e) } else { io_err("removed", p, e) };
    let uid = euid();
    let mut stack = DirStack::new(root_parent, max_open).map_err(|e| io_err("read", unit_display, e))?.with_write_custody(uid);
    if let Some((adev, aino, amnt)) = root_anchor { stack = stack.with_root_anchor(adev, aino, amnt); }
    let (mut freed, mut pending) = (0u64, Some((unit_name.to_os_string(), unit_display.to_path_buf(), expected_ident)));
    loop {
        let (name, here, want_id, from_root) = match pending.take() {
            Some((n, h, w)) => (n, h, w, true),
            None => match stack.next_entry() {
                Some((n, h, _)) => (n, h, None, false),
                None if stack.is_empty() => break,
                None => {
                    let (n, disp, dev, ino, mnt_id) = stack.pop_dir().map_err(|e| Why::Refused(format!("directory custody broken ({e})")))?;
                    stack.unlink_verified(&n, dev, ino, mnt_id, true).map_err(|e| unlink_err(&disp, e))?;
                    continue;
                }
            },
        };
        let st = stack.active_dir().stat_child(&name).map_err(|e| io_err("read", &here, e))?;
        let (here_dev, here_mnt) = mount_of(&here, &st);
        let dev = check_mount(&mut root_mount, &here, here_dev, here_mnt)?;
        if want_id.is_some_and(|w| identity_stat(&st) != w) { return Err(Why::Refused("it changed since the scan".into())); }
        // A bound apply reads every node again as it descends, before that node or anything under it is unlinked: one
        // changed after the dry pass's read (or whose ctime cannot be read) stops the unit there, and stays.
        if let Some(bound) = changed_after {
            if st.ctime_ns().is_none_or(|c| c > bound) {
                return Err(Why::Refused(format!("{} changed after the dry pass read it", here.display())));
            }
        }
        freed = freed.saturating_add(blocks_stat(&st));
        match st.kind() {
            "symlink" | "regular file" | "fifo" | "socket" => {
                stack.unlink_verified(&name, dev, st.ino, here_mnt, false).map_err(|e| unlink_err(&here, e))?;
            }
            "directory" => {
                stack.verify_custody().map_err(|e| no_custody(&here, e))?;
                if !st.has_write_custody(uid) { return Err(Why::Refused(format!("{} lacks write custody", here.display()))); }
                let dir = (if from_root { stack.root_parent().open_dir_child_restore_mode(&name, dev, st.ino, here_mnt, uid) }
                           else { stack.open_child_dir(|d| d.open_dir_child_restore_mode(&name, dev, st.ino, here_mnt, uid)) })
                    .map_err(|e| if e.kind() == std::io::ErrorKind::PermissionDenied { no_custody(&here, e) } else { io_err("opened", &here, e) })?;
                let mut children = dir.list_names().map_err(|e| io_err("listed", &here, e))?;
                children.reverse();
                after_list(&here);
                stack.push(name, here, st, dir, children);
            }
            other => return Err(Why::Unknown(format!("{} is a {other}; kept", here.display()))),
        }
    }
    Ok(freed)
}

/// Why the reap may never act on this unit, or None: a release-owned subtree, or a gc.protected_paths fence.
pub fn fenced(unit: &Unit, fences: &[PathBuf]) -> Option<String> {
    let top = unit.rel.split('/').next().unwrap_or_default();
    if RELEASE_OWNED.contains(&top) {
        return Some(format!("RELEASE-OWNED {} (the release gc's door.gc_trash custody; the trash reap never reaps it)", unit.path.display()));
    }
    crate::prune::is_protected(&unit.path, fences).then(|| format!("PROTECTED {} (gc.protected_paths)", unit.path.display()))
}

/// Remove one scanned unit via strict `root_fd`-first no-follow descent and fd-pinned traversal. -> bytes freed.
pub fn delete(unit: &Unit, root: &str, fences: &[PathBuf]) -> Result<u64, Why> {
    delete_unchanged(unit, root, fences, None)
}

/// `delete`, refusing at the first node (read on descent, before it is unlinked) whose ctime is later than
/// `changed_after`, the read time of the dry pass a reviewer approved.
pub fn delete_unchanged(unit: &Unit, root: &str, fences: &[PathBuf], changed_after: Option<i128>) -> Result<u64, Why> {
    delete_with_hooks(unit, root, fences, changed_after, &mut |_| {}, &mut |_, st| (st.dev(), st.mnt_id()))
}

fn delete_with_hooks(
    unit: &Unit, root: &str, fences: &[PathBuf], changed_after: Option<i128>,
    after_list: &mut dyn FnMut(&Path), mount_of: MountFn<'_>,
) -> Result<u64, Why> {
    let (name, root_path, uid) = (&unit.name, Path::new(root), euid());
    let parts = fleetd_infra::fs::plain_rel_components(root_path, &unit.path, 2)
        .map_err(|e| Why::Refused(format!("its path is not a plain unit inside {root} ({e})")))?;
    if unit.path.parent() != Some(unit.parent.as_path()) || parts.last().copied() != Some(OsStr::new(name))
        || parts.iter().map(|p| p.to_string_lossy()).collect::<Vec<_>>().join("/") != unit.rel
    {
        return Err(Why::Refused(format!("its path is not a reapable scanned unit inside {root}")));
    }
    if let Some(said) = fenced(unit, fences) { return Err(Why::Refused(said)); }
    let root_dir = HeldDirectory::open(root_path).map_err(|e| Why::Unknown(format!("trash root {root} cannot be opened ({})", err_name(&e))))?;
    let root_st = root_dir.verify_write_custody(uid).map_err(|e| Why::Refused(format!("trash root {root} lacks write custody ({})", err_name(&e))))?;
    let sub_parent = root_dir.open_subpath_custody(&parts[..parts.len() - 1], root_st.dev, root_st.mnt_id, Some(uid))
        .map_err(|e| Why::Refused(format!("its parent cannot be reached inside {root} ({})", err_name(&e))))?;
    let st = sub_parent.as_ref().unwrap_or(&root_dir).stat_child(OsStr::new(name))
        .map_err(|e| Why::Unknown(format!("it cannot be read now ({})", err_name(&e))))?;
    let (u_dev, u_mnt) = mount_of(&unit.path, &st);
    if !EntryStat::same_mount(root_st.dev, root_st.mnt_id, u_dev, u_mnt) {
        return Err(Why::Refused(format!("{} is on another filesystem than its parent (a mount point); kept", unit.path.display())));
    }
    if identity_stat(&st) != unit.identity { return Err(Why::Refused("it changed since the scan".into())); }
    let (parent_dir, _hold_root, anchor) = match sub_parent {
        Some(sub) => (sub, Some(root_dir), Some((root_st.dev, root_st.ino, root_st.mnt_id))),
        None => (root_dir, None, None),
    };
    delete_tree_at(parent_dir, OsStr::new(name), &unit.path, Some((root_st.dev, root_st.mnt_id)), Some(unit.identity), anchor, MAX_OPEN_DIRS, changed_after, after_list, mount_of)
}

/// How long a pass waits after reading the clock (`read_at_ns`) before it reads the trash: a filesystem may stamp a ctime
/// with the kernel's coarse clock, at most one tick (10 ms) behind the wall clock, so a change after the read still carries
/// a ctime later than `read_at_ns`.
const READ_TICK: std::time::Duration = std::time::Duration::from_millis(20);

pub(crate) fn wall_ns() -> i128 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as i128).unwrap_or(0)
}


/// A bound apply's proof, before anything is removed, that a listed unit is, inside as well as at its top, what its dry
/// pass read: the descriptor walk that sizes a unit (`walk`: no link followed, every node on the unit's own mount) finds
/// no node whose ctime is later than the pass's read, and that read is not in the future. Removal checks every node again
/// on descent (`delete_unchanged`). A manifest whose header has no read time (written before it carried one) proves only
/// its identity rows. Err is why the unit keeps.
fn unchanged_inside(u: &Unit, a: &Approved) -> Result<(), String> {
    let Some(read_ns) = a.read_at_ns else { return Ok(()) };
    if read_ns > wall_ns() {
        return Err("its dry pass's read time is in the future, so nothing proves it unchanged".into());
    }
    unchanged_since(&u.path, read_ns)
}

/// Err names the first node found under `path`, itself included, that changed after `read_ns`, or why that cannot be told.
pub(crate) fn unchanged_since(path: &Path, read_ns: i128) -> Result<(), String> {
    let got = walk(path, |_, st| (st.dev(), st.mnt_id())).map_err(|e| e.to_string())?;
    if got.newest > read_ns {
        return Err(format!("{} changed after the dry pass read it", got.newest_at.display()));
    }
    Ok(())
}

/// One entry a reviewed dry manifest lists: its kind and full identity when the dry pass read it.
#[derive(Clone, Debug, PartialEq)]
pub struct Listed {
    pub kind: String,
    pub identity: Ident,
}

/// A reviewed dry-run manifest, read once: its path, the sha256 of the very bytes parsed, its one root (a realpath, compared
/// exactly against the registered roots when the pass runs) and the entries it lists, by path relative to that root.
#[derive(Clone, Debug, PartialEq)]
pub struct Approved {
    pub path: PathBuf,
    pub sha256: String,
    pub root: String,
    pub entries: BTreeMap<String, Listed>,
    /// When its dry pass started reading (ns since the epoch, wall clock), from its header; None for a manifest written
    /// before the header carried it.
    pub read_at_ns: Option<i128>,
}

impl Approved {
    pub fn json(&self) -> Value { json!({"manifest": self.path.to_string_lossy(), "sha256": self.sha256, "root": self.root, "entries": self.entries.len()}) }
}

/// A relative unit path as a scan names one: a top-level name, or a pass directory one level under it.
fn plain_rel(rel: &str) -> bool { let p: Vec<&str> = rel.split('/').collect(); p.len() <= 2 && p.iter().all(|x| !x.is_empty() && *x != "." && *x != "..") }

/// Why a manifest binds nothing: `code` is the verb's error word, `said` the sentence.
#[derive(Clone, Debug, PartialEq)]
pub struct Refusal {
    pub code: &'static str,
    pub said: String,
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str(&self.said) }
}

/// The setting that arms the resident's scheduled pass to apply its own dry manifest (`apply_own_pass`); off, it only lists.
pub const REAP_APPLY: &str = "trash.reap_apply";

/// How long one git read of a release receipt's pins may take.
const RECEIPT_GIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// What an apply with no reviewed manifest is told.
pub const APPLY_NEEDS_MANIFEST: &str = "an apply deletes only a reviewed dry pass's entries: name its manifest with --manifest PATH --manifest-sha256 HEX";

/// The largest manifest an apply reads; a bigger file refuses rather than being read in part.
pub const MANIFEST_MAX_BYTES: u64 = 256 << 20;

/// Read a dry-run manifest once, through a no-follow fail-closed read, and parse those same bytes (`parse_manifest`).
pub fn load_manifest(path: &Path, expected_sha256: &str) -> Result<Approved, Refusal> {
    let path = abspath(&expand_user(&path.to_string_lossy()));
    let (bytes, _) = fleetd_infra::fs::read_no_follow(&path, MANIFEST_MAX_BYTES, false)
        .map_err(|e| Refusal { code: "manifest_refused",
                               said: format!("the manifest {} cannot be read ({})", path.display(), err_name(&e)) })?;
    parse_manifest(&path, &bytes, expected_sha256)
}

/// Only a whole dry pass can supply a subset. Use the header the row parser actually accepted.
fn whole_pass(path: &Path, bytes: &[u8], sha256: &str) -> Result<(Approved, Value), Refusal> {
    let (pass, header) = parse_document(path, bytes, sha256)?;
    if header.get("subset_of").is_some() {
        return Err(Refusal { code: "subset_refused", said: format!("{} is itself a subset; take one from the whole pass", path.display()) });
    }
    Ok((pass, header))
}

fn entry_lines(text: &str) -> impl Iterator<Item = (Value, &str)> {
    text.lines().filter_map(|l| Some((serde_json::from_str::<Value>(l).ok()?, l)))
        .filter(|(row, _)| row["kind"] == "entry" && row["verdict"] == "would-delete")
}

/// A subset binds only while the pass it was taken from still hashes to what its header says, is a finished pass over the
/// same root, and holds every row of it word for word.
fn in_source(path: &Path, bytes: &[u8], approved: &Approved, source: &str, sha256: &str) -> Result<(), Refusal> {
    let refuse = |why: String| Refusal { code: "manifest_subset_refused", said: format!("the subset {}: {why}", path.display()) };
    let (whole, _) = fleetd_infra::fs::read_no_follow(Path::new(source), MANIFEST_MAX_BYTES, false)
        .map_err(|e| refuse(format!("the pass it was taken from, {source}, cannot be read ({})", err_name(&e))))?;
    let (pass, _) = whole_pass(Path::new(source), &whole, sha256).map_err(|e| refuse(e.said))?;
    if pass.root != approved.root {
        return Err(refuse(format!("its root is {}, its pass's {}", approved.root, pass.root)));
    }
    if pass.read_at_ns != approved.read_at_ns {
        return Err(refuse("subset read time differs from source pass".into()));
    }
    let (Ok(mine), Ok(theirs)) = (std::str::from_utf8(bytes), std::str::from_utf8(&whole)) else { return Err(refuse("not UTF-8".into())) };
    let held: BTreeSet<&str> = entry_lines(theirs).map(|(_, l)| l).collect();
    match entry_lines(mine).find(|(_, l)| !held.contains(l)) {
        Some((row, _)) => Err(refuse(format!("its row of {} is not in {source} word for word", row["path"]))),
        None => Ok(()),
    }
}

/// What [`write_subset`] wrote.
#[derive(Debug)]
pub struct Subset { pub path: PathBuf, pub sha256: String, pub entries: usize, pub bytes: u64 }

/// Some entries of a finished dry pass as a manifest of their own, so a reviewer agrees to part of a pass and no hand writes
/// its header or its totals: `only` names the units, one path a line, as the pass's rows do. Each row is the pass's own,
/// word for word; the header names the pass and its sha256, and an apply checks every row against it again (`load_manifest`).
// writes: ~/.trash, and by the disk step's plan (disk.auto_apply) the folders its classes name; named trash.reap_apply
pub fn write_subset(settings: &Settings, global_dir: &Path, now: f64, source: &Path, sha256: &str, only: &str) -> Result<Subset, Refusal> {
    let refuse = |said: String| Refusal { code: "subset_refused", said };
    let source = abspath(&expand_user(&source.to_string_lossy()));
    let (bytes, _) = fleetd_infra::fs::read_no_follow(&source, MANIFEST_MAX_BYTES, false)
        .map_err(|e| refuse(format!("the manifest {} cannot be read ({})", source.display(), err_name(&e))))?;
    let (pass, mut header) = whole_pass(&source, &bytes, sha256)?;
    let mut wanted = BTreeSet::new();
    // A space at either end is part of the file name. Strip line endings only.
    for path in only.lines().filter(|l| !l.is_empty()) {
        if !wanted.insert(path) { return Err(refuse(format!("{path} is named twice"))); }
        if !pass.entries.contains_key(path) { return Err(refuse(format!("{path} is no entry of {}", source.display()))); }
    }
    if wanted.is_empty() { return Err(refuse("no entry is named".into())); }
    let text = std::str::from_utf8(&bytes).map_err(|_| refuse("not UTF-8".into()))?;
    let (mut size, mut picked) = (0u64, Vec::new());
    for (row, line) in entry_lines(text).filter(|(row, _)| row["path"].as_str().is_some_and(|p| wanted.contains(p))) {
        let bytes = row["bytes"].as_u64().ok_or_else(|| refuse(format!("the pass does not say the size of {}", row["path"])))?;
        size = size.saturating_add(bytes);
        picked.push(line);
    }
    let write = || -> std::io::Result<Subset> {
        let path = manifest_path(settings, global_dir, now)?;
        header["pass_name"] = json!(path.file_name().map(|n| n.to_string_lossy().into_owned()));
        header["subset_of"] = json!(source.to_string_lossy());
        header["source_sha256"] = json!(pass.sha256);
        header["source_entries"] = json!(pass.entries.len());
        header["subset_at"] = json!(now);
        let mut out = Vec::new();
        write_manifest_row(&mut out, header)?;
        for line in picked { writeln!(out, "{line}")?; }
        write_manifest_row(&mut out, json!({"kind": "totals", "dry": true, "would": wanted.len(), "would_bytes": size}))?;
        let mut file = fleetd_infra::fs::open_no_follow(&path, OpenOptions::new().write(true).create_new(true).mode(0o600), false)?;
        file.write_all(&out)?;
        file.sync_data()?;
        Ok(Subset { path, sha256: fleetd_infra::crypto::sha256_hex(&out), entries: wanted.len(), bytes: size })
    };
    write().map_err(|e| refuse(format!("the subset cannot be written ({})", err_name(&e))))
}

/// The approved set a dry manifest's bytes list, or why it binds nothing. First the bytes must hash to the reviewed
/// `expected_sha256`; then they must be one finished dry pass of this version (a header, entry rows that each carry their
/// identity, a totals row that counts them), over one root, naming no release-owned unit. Any row that fails refuses the
/// whole manifest.
pub fn parse_manifest(path: &Path, bytes: &[u8], expected_sha256: &str) -> Result<Approved, Refusal> {
    let (approved, header) = parse_document(path, bytes, expected_sha256)?;
    if let Some(source) = header.get("subset_of") {
        let (Some(source), Some(sha)) = (source.as_str().filter(|s| !s.is_empty()), header["source_sha256"].as_str()) else {
            return Err(Refusal { code: "manifest_subset_refused", said: "subset needs its source path and sha256".into() });
        };
        in_source(path, bytes, &approved, source, sha)?;
    }
    Ok(approved)
}

/// The sha256 of `bytes` when it is the reviewed one, else the refusal.
pub(crate) fn reviewed_digest(path: &Path, bytes: &[u8], expected_sha256: &str) -> Result<String, Refusal> {
    let sha256 = fleetd_infra::crypto::sha256_hex(bytes);
    let want = expected_sha256.trim().to_ascii_lowercase();
    if want.len() != 64 || !want.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(Refusal { code: "manifest_sha256_malformed", said: format!("--manifest-sha256 {expected_sha256:?} is not a sha256 (64 hex digits)") });
    }
    if want != sha256 {
        return Err(Refusal { code: "manifest_digest_mismatch",
                             said: format!("the manifest {} hashes to sha256 {sha256}, not the reviewed {want}", path.display()) });
    }
    Ok(sha256)
}

fn parse_document(path: &Path, bytes: &[u8], expected_sha256: &str) -> Result<(Approved, Value), Refusal> {
    let sha256 = reviewed_digest(path, bytes, expected_sha256)?;
    parse_rows(path, bytes, sha256).map_err(|said| Refusal { code: "manifest_refused", said })
}

fn parse_rows(path: &Path, bytes: &[u8], sha256: String) -> Result<(Approved, Value), String> {
    let mut header = Value::Null;
    let at = |n: usize, why: String| format!("the manifest {} line {n}: {why}", path.display());
    let text = std::str::from_utf8(bytes).map_err(|_| format!("the manifest {} is not UTF-8", path.display()))?;
    let (mut root, mut entries, mut totals): (Option<String>, BTreeMap<String, Listed>, Option<u64>) = (None, BTreeMap::new(), None);
    for (i, line) in text.lines().enumerate() {
        let n = i + 1;
        if line.trim().is_empty() {
            continue;
        }
        let row: Value = serde_json::from_str(line).map_err(|_| at(n, "not a JSON row".into()))?;
        if row["v"].as_i64() != Some(MANIFEST_VERSION) {
            return Err(at(n, format!("version {} carries no entry identity (an apply reads only version {MANIFEST_VERSION}); run a fresh dry pass and review that one", row["v"])));
        }
        if totals.is_some() {
            return Err(at(n, "a row after the totals row".into()));
        }
        let kind = row["kind"].as_str().unwrap_or_default();
        if root.is_none() && kind != "header" {
            return Err(at(n, "the first row is not the header".into()));
        }
        match kind {
            "header" => {
                if root.is_some() {
                    return Err(at(n, "a second header".into()));
                }
                if row["dry"] != json!(true) {
                    return Err(at(n, "not a dry pass's manifest; only a reviewed dry pass binds an apply".into()));
                }
                let r = row["root"].as_str().unwrap_or_default();
                if r.is_empty() || !r.starts_with('/') || normalize(Path::new(r)).to_string_lossy() != r {
                    return Err(at(n, format!("its root {:?} is not a canonical absolute path", row["root"])));
                }
                root = Some(r.to_string());
                header = row;
            }
            "entry" => {
                let r = root.as_deref().unwrap_or_default();
                if row["verdict"] == "kept" {
                    continue;
                }
                if row["verdict"] != "would-delete" {
                    return Err(at(n, format!("verdict {} is not a dry pass's would-delete or kept", row["verdict"])));
                }
                let rel = row["path"].as_str().unwrap_or_default().to_string();
                if !plain_rel(&rel) {
                    return Err(at(n, format!("path {:?} is not a unit of the root", row["path"])));
                }
                let top = rel.split('/').next().unwrap_or_default();
                if RELEASE_OWNED.contains(&top) {
                    return Err(at(n, format!("it names RELEASE-OWNED {rel} (the release gc's door.gc_trash custody); the trash reap never reaps it")));
                }
                if row["abs"].as_str() != Some(format!("{}/{rel}", r.trim_end_matches('/')).as_str()) {
                    return Err(at(n, format!("abs {} is not {rel} under the header's root {r}", row["abs"])));
                }
                let Some(identity) = ident_of(&row["identity"]) else {
                    return Err(at(n, format!("{rel} carries no identity [dev, ino, mode, size, mtime_ns]")));
                };
                let Some(kind) = row["entry_kind"].as_str().map(str::to_string) else {
                    return Err(at(n, format!("{rel} carries no entry_kind")));
                };
                if entries.insert(rel.clone(), Listed { kind, identity }).is_some() {
                    return Err(at(n, format!("{rel} is listed twice")));
                }
            }
            "totals" => {
                let would = row["would"].as_u64().ok_or_else(|| at(n, "the totals row counts no would".into()))?;
                if would != entries.len() as u64 {
                    return Err(at(n, format!("the totals say {would} would go, the rows list {}", entries.len())));
                }
                totals = Some(would);
            }
            other => return Err(at(n, format!("unknown row kind {other:?}"))),
        }
    }
    let Some(root) = root else {
        return Err(format!("the manifest {} has no header", path.display()));
    };
    if totals.is_none() {
        return Err(format!("the manifest {} has no totals row: its dry pass did not finish", path.display()));
    }
    // Only an absent read time is a manifest from before the header carried one; a present one must be a positive integer.
    let read_at_ns = header.get("read_at_ns")
        .map(|v| v.as_i64().filter(|n| *n > 0).map(i128::from)
            .ok_or_else(|| format!("the manifest {} carries an invalid read_at_ns ({v})", path.display())))
        .transpose()?;
    Ok((Approved { path: path.to_path_buf(), sha256, root, entries, read_at_ns }, header))
}

pub fn human(size: u64) -> String {
    for (unit, step) in [("GB", 1u64 << 30), ("MB", 1 << 20), ("kB", 1 << 10)] {
        if size >= step {
            return format!("{:.1} {unit}", size as f64 / step as f64);
        }
    }
    format!("{size} B")
}

fn rand_hex4() -> String { fleetd_infra::crypto::random_bytes::<4>().map(|b| fleetd_infra::crypto::hex_encode(&b)).unwrap_or_else(|_| "00000000".into()) }

/// The trash reap's own record dir: `trash.manifest_dir`, default <fleet global>/.state/trash-reap/. Its pass manifests
/// and its fill history (`crate::disk_fill::STATE_NAME`) live there.
pub fn manifest_dir(settings: &Settings, global_dir: &Path) -> PathBuf {
    let raw = settings.text("trash.manifest_dir").trim().to_string();
    if raw.is_empty() { global_dir.join(".state").join("trash-reap") } else { expand_user(&raw) }
}

/// One file per pass under `trash.manifest_dir` (default <fleet global>/.state/trash-reap/).
pub fn manifest_path(settings: &Settings, global_dir: &Path, now: f64) -> std::io::Result<PathBuf> {
    pass_file(&manifest_dir(settings, global_dir), now)
}

/// A fresh pass record's name in `base` (made 0700): the pass's UTC stamp, then random digits.
pub(crate) fn pass_file(base: &Path, now: f64) -> std::io::Result<PathBuf> {
    create_dir_0700(base)?;
    Ok(base.join(format!("{}-{}.jsonl", stamp_of(now), rand_hex4())))
}

/// Append-only JSONL, flushed per row, keys sorted as json.dumps(sort_keys=True) writes them.
pub struct Manifest {
    file: fs::File,
    /// Every byte this writer wrote, hashed as it wrote them, so the finished file's sha256 is the writer's own
    /// (`sha256`), never a read-back.
    hash: fleetd_infra::crypto::Sha256Running,
}

fn manifest_line(fields: Value) -> String {
    let mut m: Map<String, Value> = match fields { Value::Object(m) => m, _ => Map::new() };
    m.insert("v".into(), json!(MANIFEST_VERSION));
    format!("{}\n", fleetd_infra::pyjson::dumps_value(&Value::Object(m), None, true))
}

fn write_manifest_row<W: Write>(w: &mut W, fields: Value) -> std::io::Result<()> {
    w.write_all(manifest_line(fields).as_bytes())?;
    w.flush()
}

impl Manifest {
    // writes: ~/.trash, and by the disk step's plan (disk.auto_apply) the folders its classes name; named trash.reap_apply
    pub fn open(path: &Path) -> std::io::Result<Manifest> {
        let file = fleetd_infra::fs::open_no_follow(
            path,
            OpenOptions::new().append(true).create(true),
            true,
        )?;
        if !file.metadata()?.is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "manifest target must be a regular file",
            ));
        }
        Ok(Manifest { file, hash: fleetd_infra::crypto::Sha256Running::new() })
    }

    pub fn row(&mut self, fields: Value) -> std::io::Result<()> {
        let line = manifest_line(fields);
        self.file.write_all(line.as_bytes())?;
        self.file.flush()?;
        self.hash.update(line.as_bytes());
        Ok(())
    }

    /// Write, flush, and `sync_data()` (`fdatasync`) so the row is durable on disk before any mutation.
    pub fn row_durable(&mut self, fields: Value) -> std::io::Result<()> {
        self.row(fields)?;
        self.file.sync_data()
    }

    /// The sha256 of every byte this writer wrote.
    pub fn sha256(&self) -> String { self.hash.hexdigest() }
}

/// The record, in [`manifest_dir`], of where the next pass of several roots starts sharing the cap.
pub const ROTATION_NAME: &str = "root-rotation";

/// The root index (of `n`) this pass starts at, and why the record for the next pass could not be advanced, if it could
/// not. The record is read without following a link (an unreadable one starts at 0) and replaced atomically, 0600, by a
/// rename that never writes through a link at its name.
// writes: ~/.trash, and by the disk step's plan (disk.auto_apply) the folders its classes name; named trash.reap_apply
fn next_start(settings: &Settings, global_dir: &Path, n: usize) -> (usize, Option<String>) {
    let dir = manifest_dir(settings, global_dir);
    let path = dir.join(ROTATION_NAME);
    let at = fleetd_infra::fs::read_no_follow(&path, 64, false).ok()
        .and_then(|(raw, _)| String::from_utf8(raw).ok()).and_then(|s| s.trim().parse::<u64>().ok()).unwrap_or(0);
    let saved = create_dir_0700(&dir).and_then(|_| crate::atomic_write_bytes(&path, format!("{}\n", at.wrapping_add(1)).as_bytes()));
    let said = saved.err().map(|e| format!("trash-reap: the root rotation {} cannot be saved ({}); the next pass starts at the same root", path.display(), err_name(&e)));
    ((at % n as u64) as usize, said)
}

/// The per-mount trashes registered under the configured root, each passing the root's own refusals.
fn mount_roots(settings: &Settings, root: &str, table: &[(String, String)]) -> Vec<String> {
    let (mount_dir, _) = mount_settings(settings);
    let home = home_real();
    registered(Path::new(root), mount_dir.as_deref(), table).into_iter().filter_map(|p| {
        let r = real(&p);
        let link = fs::symlink_metadata(&p).is_ok_and(|m| m.file_type().is_symlink());
        (r != "/" && r != home && r != root && !link && p.is_dir()).then_some(r)
    }).collect()
}

pub fn witness(settings: &Settings) -> Value {
    let root = match root_of(settings) {
        Ok((_, root)) => root,
        Err(e) => return json!(["refused", e]),
    };
    let mut parts: Vec<Value> = Vec::new();
    match fs::read_dir(&root) {
        Ok(rd) => {
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                match fs::symlink_metadata(e.path()) {
                    Ok(md) => parts.push(json!([name, md.mode(), identity(&md).4 as i64, md.size()])),
                    Err(_) => parts.push(json!([name, "unreadable"])),
                }
            }
        }
        Err(e) => return json!(["unreadable", err_name(&e)]),
    }
    for extra in mount_roots(settings, &root, &mounts().unwrap_or_default()) {
        let names = sorted_names(Path::new(&extra)).map(|n| json!(n)).unwrap_or_else(|e| json!(["unreadable", err_name(&e)]));
        parts.push(json!([extra, names]));
    }
    parts.sort_by(|a, b| a[0].as_str().cmp(&b[0].as_str()));
    match fleetd_infra::fs::statvfs(Path::new(&root)) {
        Ok(space) => {
            let got = percent(space.total, space.avail);
            let low = got.is_some_and(|g| g < settings.number("trash.alarm_free_pct"));
            parts.push(json!(["free_pct", if low { json!(got.unwrap_or(0.0) as i64) } else { json!("over-bar") }]));
        }
        Err(_) => parts.push(json!(["free_pct", null])),
    }
    Value::Array(parts)
}

#[derive(Debug, Default)]
pub struct Report {
    pub lines: Vec<String>,
    pub acts: Vec<(String, String)>,
    pub would: Vec<(String, String)>,
    pub errors: usize,
    pub mode: Option<String>,
    pub manifest: Option<String>,
    pub totals: Map<String, Value>,
    pub refused: Option<String>,
    pub due: Option<f64>,
    pub roots: Vec<Value>,
    pub roots_totals: Map<String, Value>,
    /// The approved manifest this pass was bound to (path, sha256, root, entries), or None.
    pub approved: Option<Value>,
    /// The sha256 of the manifest this pass wrote, as its writer hashed it, when the manifest is whole.
    pub manifest_sha256: Option<String>,
}

/// The process census the reap keeps a held unit by: (held paths, complete).
pub type Census = (BTreeSet<String>, bool);

/// How one pass runs beyond dry/apply: `early` takes the oldest-first alarm path now; `roots`, when not empty, runs only
/// the named roots (each must be the configured root or a registered per-mount trash); `mounts` replaces the mount table
/// read from /proc/self/mountinfo; `manifest`, a reviewed dry pass's manifest read once at admission, binds the pass to its
/// one root and to the entries it lists (it is never taken with `roots`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Opts {
    pub early: bool,
    pub roots: Vec<PathBuf>,
    pub mounts: Option<Vec<(String, String)>>,
    pub manifest: Option<Approved>,
    /// The fill history (`crate::disk_fill`) this pass samples each root's filesystem into and measures the alarm bar
    /// from; None judges by `trash.alarm_free_pct` alone. The gc loop's own step sets `disk-fill.json` in [`manifest_dir`].
    pub fill_state: Option<PathBuf>,
    /// When true (the rare audit walk behind `trash.size_audit_every_s`), dry passes walk every candidate tree on disk
    /// instead of reading move-time manifest sizes.
    pub audit: bool,
    /// The thread CPU time (s) past which an apply deletes no further entry: it stops before the next one, says so in its
    /// manifest (`stopped`), and the rest wait for the next pass. None stops only at the per-pass cap. The gc loop's armed
    /// pass sets it from `gcloop.step_cpu_budget_s`.
    pub cpu_until: Option<f64>,
    /// An unattended pass (`trash.reap_apply`): only entries `released` names are listed or deleted; every other entry past
    /// the bound is kept with its reason, before it can take a slot of the per-pass cap, and waits for a reviewed apply.
    pub released_only: bool,
    /// The reviewed plan an asked `disk` apply is bound to (crate::gc_plan). The trash reap never reads it.
    pub disk_plan: Option<crate::gc_plan::Plan>,
}

/// A request's root names, resolved once, before the request is admitted: each name's realpath must be the configured
/// root or a registered per-mount trash. -> the canonical names the request stores and its pass compares exactly.
pub fn resolve(settings: &Settings, opts: &Opts) -> Result<Vec<PathBuf>, String> {
    let named: Vec<PathBuf> = opts.roots.iter().map(|n| PathBuf::from(real(&abspath(&expand_user(&n.to_string_lossy()))))).collect();
    for (given, canonical) in opts.roots.iter().zip(&named) {
        if let Err(e) = select(settings, &Opts { roots: vec![canonical.clone()], ..opts.clone() }) {
            return Err(e.replacen(&format!("--root {}", canonical.display()), &format!("--root {}", given.display()), 1));
        }
    }
    Ok(select(settings, &Opts { roots: named, ..opts.clone() })?.into_iter().map(|(_, r)| PathBuf::from(r)).collect())
}

/// (configured path, realpath) of every root this pass runs, in order: the configured root, then each registered per-mount trash; with `opts.roots` named, only those.
pub fn select(settings: &Settings, opts: &Opts) -> Result<Vec<(PathBuf, String)>, String> {
    let (configured, root) = root_of(settings)?;
    let table = opts.mounts.clone().unwrap_or_else(|| mounts().unwrap_or_default());
    let mut all = vec![(configured, root.clone())];
    all.extend(mount_roots(settings, &root, &table).into_iter().map(|r| (PathBuf::from(&r), r)));
    if opts.roots.is_empty() {
        return Ok(all);
    }
    let mut wanted = BTreeSet::new();
    for named in &opts.roots {
        let r = named.to_string_lossy().into_owned();
        if !all.iter().any(|(_, have)| *have == r) {
            let known: Vec<&str> = all.iter().map(|(_, have)| have.as_str()).collect();
            return Err(format!("--root {} is not a registered trash root (registered: {})", named.display(), known.join(", ")));
        }
        wanted.insert(r);
    }
    Ok(all.into_iter().filter(|(_, r)| wanted.contains(r)).collect())
}

const SUMMED: [&str; 8] = ["entries", "past", "young", "deleted", "would", "bytes", "would_bytes", "kept"];

/// One reap pass over the selected roots. Dry unless `apply`.
pub fn run(settings: &Settings, apply: bool, now: f64, global_dir: &Path, opts: &Opts, held: Option<Census>) -> Report {
    run_with_proc(settings, apply, now, global_dir, opts, held, Path::new("/proc"))
}

fn run_with_proc(settings: &Settings, apply: bool, now: f64, global_dir: &Path, opts: &Opts, held: Option<Census>, proc_root: &Path) -> Report {
    if apply && opts.manifest.is_none() {
        let e = APPLY_NEEDS_MANIFEST.to_string();
        return Report { lines: vec![format!("trash-reap: REFUSED {e}; nothing deleted")], refused: Some(e), ..Report::default() };
    }
    let bound;
    let opts = match &opts.manifest {
        None => opts,
        Some(a) => {
            if !opts.roots.is_empty() {
                let e = "--manifest binds the one root its dry pass ran; --root is not taken with it".to_string();
                return Report { lines: vec![format!("trash-reap: REFUSED {e}; nothing deleted")], refused: Some(e), approved: Some(a.json()), ..Report::default() };
            }
            bound = Opts { roots: vec![PathBuf::from(&a.root)], ..opts.clone() };
            &bound
        }
    };
    let approved = opts.manifest.as_ref();
    let chosen = match select(settings, opts) {
        Ok(got) => got,
        Err(e) => {
            return Report { lines: vec![format!("trash-reap: REFUSED {e}; nothing deleted")], refused: Some(e), approved: approved.map(Approved::json), ..Report::default() };
        }
    };
    let primary = root_of(settings).map(|(_, r)| r).unwrap_or_default();
    let cap = settings.int("trash.per_pass").max(0) as usize;
    let chosen_roots: Vec<String> = chosen.iter().map(|(_, r)| r.trim_end_matches('/').to_string()).collect();
    let mut census: Option<Result<Census, String>> = held.map(Ok);
    let mut rep = Report { approved: approved.map(Approved::json), ..Report::default() };
    if let Some(a) = approved {
        rep.lines.push(format!("trash-reap: bound to the approved manifest {} (sha256 {}; {} entr{} under {}); only those entries that still qualify are deleted",
                               a.path.display(), a.sha256, a.entries.len(), entries(a.entries.len()), a.root));
    }
    let mut sum: Map<String, Value> = SUMMED.iter().map(|k| (k.to_string(), json!(0))).collect();
    // The clock is read before any root is, and the trash only after one tick of it has passed (READ_TICK): a later
    // change inside a unit then carries a ctime after `read_at_ns`, which a bound apply reads (`unchanged_inside`).
    let read_at_ns = wall_ns();
    std::thread::sleep(READ_TICK);
    // The cap is shared in a rotated order: each pass of several roots starts one root later than the pass before it
    // (`ROTATION_NAME`), each root taking an even share of what is left, rounded up, and what one does not use carrying to
    // the roots after it, so a cap smaller than the roots never leaves the same ones unread pass after pass. The
    // configured root always runs (its fields lead the report), with a share of 0 once the cap is spent.
    let n = chosen.len();
    let start = if n > 1 {
        let (start, said) = next_start(settings, global_dir, n);
        if let Some(said) = said {
            rep.errors += 1;
            rep.lines.push(said);
        }
        start
    } else {
        0
    };
    let mut done: Vec<Option<Report>> = (0..n).map(|_| None).collect();
    let mut used = 0usize;
    for k in 0..n {
        let i = (start + k) % n;
        let (configured, root) = &chosen[i];
        let left = cap.saturating_sub(used);
        if i > 0 && left == 0 {
            continue;
        }
        let share = left.div_ceil(n - k);
        let got = run_root(settings, apply, now, configured, root, share, global_dir, opts.early, opts.audit, opts.fill_state.as_deref(), &mut census, approved, proc_root, &chosen_roots, read_at_ns, opts.cpu_until, opts.released_only);
        used += got.acts.len() + got.would.len();
        done[i] = Some(got);
    }
    for (i, ((configured, root), got)) in chosen.iter().zip(done).enumerate() {
        let Some(got) = got else {
            rep.lines.push(format!("trash-reap: the per-pass cap is spent; per-mount trash {root} waits for the next pass"));
            rep.roots.push(json!({"root": root, "skipped": "the per-pass cap is spent"}));
            continue;
        };
        let name = |r: String| if *root == primary { r } else { format!("{root}/{r}") };
        rep.lines.extend(got.lines);
        rep.acts.extend(got.acts.into_iter().map(|(v, r)| (v, name(r))));
        rep.would.extend(got.would.into_iter().map(|(v, r)| (v, name(r))));
        rep.errors += got.errors;
        if let Some(d) = got.due {
            rep.due = Some(rep.due.map_or(d, |x| x.min(d)));
        }
        for k in SUMMED {
            let add = got.totals.get(k).and_then(Value::as_u64).unwrap_or(0);
            sum[k] = json!(sum[k].as_u64().unwrap_or(0) + add);
        }
        rep.roots.push(json!({"root": root, "configured": configured.to_string_lossy(), "manifest": got.manifest.clone(),
                              "manifest_sha256": got.manifest_sha256.clone(), "read_at_ns": read_at_ns as i64, "mode": got.mode.clone(), "totals": got.totals.clone(), "errors": got.errors, "refused": got.refused.clone()}));
        if i == 0 {
            (rep.manifest, rep.mode, rep.totals, rep.refused) = (got.manifest, got.mode, got.totals, got.refused);
        } else if rep.refused.is_none() {
            rep.refused = got.refused;
        }
    }
    sum.insert("roots".into(), json!(rep.roots.len()));
    rep.roots_totals = sum;
    rep
}

pub fn released(settings: &Settings, u: &Unit, global_dir: &Path) -> Result<(), String> {
    let receipt = if u.kind == "directory" && ["collect.json", "worktree", "admin"].iter().any(|n| fs::symlink_metadata(u.path.join(n)).is_ok()) {
        Some(fleetd_tasks::trash_release::verify(global_dir, &u.path, RECEIPT_GIT_TIMEOUT)
            .map_err(|e| format!("a work gc room with no valid release receipt ({e}), so a reviewed apply judges it"))?)
    } else { None };
    // Asked only when git metadata is met: the ledger is read once per such unit.
    let cache = std::cell::OnceCell::new();
    let moved = || cache.get_or_init(|| {
        u.rel.starts_with(&format!("{}/", crate::gc_disk::CACHE_SUBDIR)).then(|| crate::gc_disk::cache_moved(settings, global_dir, &u.path)).flatten()
    }).as_ref();
    let check = |p: &Path, kind: &str| {
        let name = p.file_name().unwrap_or_default();
        let history = name == ".git" || (kind != "directory" && (name == "HEAD" || name == "packed-refs"));
        if history {
            let outer = receipt.is_some() && kind == "regular file" && matches!(
                p.strip_prefix(&u.path).ok().and_then(Path::to_str), Some("worktree/.git" | "admin/HEAD" | "admin/logs/HEAD")
            );
            if !outer && !moved().is_some_and(|(entry, _)| p.starts_with(entry)) {
                return Err(Why::Refused(format!("{} is git metadata: its work is not proven recoverable; a reviewer's to judge", p.display())));
            }
        }
        Ok(())
    };
    let got = walk_checked(&u.path, |_, st| (st.dev(), st.mnt_id()), check).map_err(|e| e.to_string())?;
    if receipt.is_some_and(|read_at| got.newest > read_at) {
        return Err(format!("{} changed after its release receipt was read", got.newest_at.display()));
    }
    if cache.get().is_some_and(|c| c.as_ref().is_some_and(|(_, done)| got.newest > *done)) {
        return Err(format!("{} changed after the disk step moved it here; a reviewer's to judge", got.newest_at.display()));
    }
    Ok(())
}

/// The resident's armed pass (`REAP_APPLY` on): each root's dry manifest its `released_only` dry pass just wrote
/// (`dry_roots`, that pass's `Report::roots`) is applied bound to the bytes its writer hashed: the file is read once
/// through the no-follow read an approved manifest takes and must hash to the digest the writer carried in the root's
/// report (`manifest_sha256`), name that same root and carry that same read time (`read_at_ns`), else the root is
/// refused, said and counted. The apply re-qualifies each listed entry (identity, still past the bound, unchanged inside
/// since the dry read, released, held by no process, not fenced) and never touches an entry the manifest does not list.
/// A root that listed nothing, was refused or was skipped is not applied. -> one report per root applied or refused.
pub fn apply_own_pass(settings: &Settings, now: f64, global_dir: &Path, opts: &Opts, dry_roots: &[Value]) -> Vec<Report> {
    let mut out = Vec::new();
    for root in dry_roots {
        let Some(path) = root["manifest"].as_str() else { continue };
        if root["totals"]["would"].as_u64().unwrap_or(0) == 0 || !root["refused"].is_null() {
            continue;
        }
        let (path, name) = (PathBuf::from(path), root["root"].as_str().unwrap_or_default());
        let bound = (|| {
            let sha = root["manifest_sha256"].as_str()
                .ok_or_else(|| format!("the dry pass under {name} carried no digest of the manifest it wrote"))?;
            let read_at = root["read_at_ns"].as_i64().ok_or_else(|| format!("the dry pass under {name} carried no read time"))?;
            let (bytes, _) = fleetd_infra::fs::read_no_follow(&path, MANIFEST_MAX_BYTES, false)
                .map_err(|e| format!("this pass's own manifest {} cannot be read ({})", path.display(), err_name(&e)))?;
            let a = parse_manifest(&path, &bytes, sha).map_err(|r| r.said)?;
            if a.root != name {
                return Err(format!("this pass's own manifest {} names root {}, not {name}", path.display(), a.root));
            }
            if a.read_at_ns != Some(read_at as i128) {
                return Err(format!("this pass's own manifest {} carries another read time than its dry pass", path.display()));
            }
            Ok(a)
        })();
        out.push(match bound {
            Ok(a) => run(settings, true, now, global_dir, &Opts { manifest: Some(a), roots: Vec::new(), released_only: true, ..opts.clone() }, None),
            Err(e) => Report { lines: vec![format!("trash-reap: REFUSED {e}; nothing deleted under {name}")], errors: 1, refused: Some(e), ..Report::default() },
        });
    }
    out
}

fn g(x: f64) -> String { crate::py_g(x) }
fn pct_text(p: Option<f64>) -> String { p.map(|v| format!("{v:.1}%")).unwrap_or_else(|| "UNKNOWN".into()) }
fn age_text(u: &Unit) -> String { match u.age { None => "age UNKNOWN".into(), Some(a) => format!("age {:.1} d by {}", a / DAY, u.basis) } }
fn entries(n: usize) -> &'static str { if n == 1 { "y" } else { "ies" } }

fn record_row(manifest: &mut Option<Manifest>, rep: &mut Report, row: Value, durable: bool, clear_path: bool, tail: &str) -> bool {
    let Some(m) = manifest.as_mut() else {
        if durable { rep.errors += 1; rep.lines.push(format!("  trash-reap: no open manifest for durable write; {tail}")); return false; }
        return true;
    };
    let res = if durable { m.row_durable(row) } else { m.row(row) };
    if let Err(e) = res {
        rep.errors += 1;
        rep.lines.push(format!("  trash-reap: the manifest cannot be written ({}: {}); {tail}", err_name(&e), crate::py_os_error(&e, None)));
        *manifest = None;
        if clear_path { rep.manifest = None; }
        return false;
    }
    true
}

/// Persist durable pre-delete intent (`delete_intent` + `sync_data`) before calling `delete()`; returns `None` on manifest failure.
/// `measured` is the unit's (allocated bytes, nodes), as `measure` reads them.
fn apply_unit(manifest: &mut Option<Manifest>, rep: &mut Report, u: &Unit, root: &str, fences: &[PathBuf], measured: (u64, u64), changed_after: Option<i128>) -> Option<Result<u64, Why>> {
    let (size, nodes) = measured;
    let intent = json!({"kind": "entry", "verdict": "delete_intent", "path": u.rel, "abs": u.path.to_string_lossy(), "entry_kind": u.kind,
        "identity": ident_json(&u.identity), "bytes": size, "nodes": nodes, "age_s": u.age, "age_basis": u.basis});
    if !record_row(manifest, rep, intent, true, false, "stopping pass before delete") { return None; }
    Some(delete_unchanged(u, root, fences, changed_after))
}

struct MeasuredBar {
    stack_bytes: u64,
    need: u64,
}

impl MeasuredBar {
    fn new(total: u64, stack_pct: f64, fill_bytes: u64) -> Self {
        let stack_bytes = (total as f64 * stack_pct / 100.0).ceil() as u64;
        Self { stack_bytes, need: fill_bytes.max(stack_bytes) }
    }

    fn cleared(&self, avail: u64) -> bool { avail >= self.need }
}

#[allow(clippy::too_many_arguments)]
fn run_root(settings: &Settings, apply: bool, now: f64, configured: &Path, root: &str, cap: usize, global_dir: &Path,
            early: bool, audit: bool, fill_state: Option<&Path>, census: &mut Option<Result<Census, String>>, approved: Option<&Approved>, proc_root: &Path, census_roots: &[String],
            read_at_ns: i128, cpu_until: Option<f64>, released_only: bool) -> Report {
    let mut rep = Report::default();
    let retention = settings.number("trash.retention_days") * DAY;
    let floor = settings.number("trash.min_age_h") * HOUR;
    let bar = settings.number("trash.alarm_free_pct");
    let fences = crate::gc_retain::fences(settings);
    let (mut total, mut free, mut free_pct) = (None, None, None);
    match fleetd_infra::fs::statvfs(Path::new(root)) {
        Ok(space) => {
            total = Some(space.total);
            free = Some(space.avail);
            free_pct = percent(space.total, space.avail);
        }
        Err(e) => rep.lines.push(format!("  UNKNOWN free space for {root} ({}); the alarm bar cannot be judged", err_name(&e))),
    }
    // The trash percent is a fallback, not a floor on the measured bar.
    let stack_pct = settings.number("stack.hub.disk_free_min_pct");
    let runway_h = settings.number("disk.fill.runway_h");
    let (fill, unmeasured) = match (fill_state, total, free) {
        (Some(state), Some(t), Some(f)) => crate::disk_fill::record(settings, state, root, now, f, t),
        (Some(_), _, _) => (None, Some("no free-space reading".to_string())),
        (None, _, _) => (None, Some("no fill history is kept for this pass".to_string())),
    };
    let measured = fill.as_ref().zip(total).filter(|_| runway_h > 0.0)
        .map(|(f, t)| MeasuredBar::new(t, stack_pct, f.need(runway_h)));
    let need = measured.as_ref().map(|m| m.need);
    let cleared = |avail: u64| match &measured {
        Some(m) => m.cleared(avail),
        None => percent(total.unwrap_or(0), avail).unwrap_or(0.0) >= bar,
    };
    let alarm = early || match &measured {
        Some(m) => free.is_some_and(|f| !m.cleared(f)),
        None => free_pct.is_some_and(|p| p < bar),
    };
    let mode = if alarm { "alarm" } else { "scheduled" };
    let bar_text = match (&fill, &measured) {
        (Some(f), Some(m)) => format!("the bar is {} free: the greater of {} for {} h of the measured fill ({} written over {:.1} h, {}/h; largest step {}; disk.fill.runway_h) and {} (stack.hub.disk_free_min_pct {}%)",
                                      human(m.need), human(f.need(runway_h)), g(runway_h), human(f.filled), f.span_s / HOUR,
                                      human(f.rate_per_h() as u64), human(f.burst), human(m.stack_bytes), g(stack_pct)),
        (Some(f), None) => format!("measured fill {}/h, but disk.fill.runway_h is 0; the bar is trash.alarm_free_pct {}%", human(f.rate_per_h() as u64), g(bar)),
        (None, _) => format!("fill UNMEASURED ({}); trash.alarm_free_pct {}% stands in", unmeasured.as_deref().unwrap_or("no reading"), g(bar)),
    };
    rep.mode = Some(mode.into());
    let bound = if alarm { floor } else { retention.max(floor) };
    // Old scratch waits longer than the rest, on the alarm path too: it was somebody's, and nobody has read it.
    /// Days fleet-estate scratch trash stays before reaping.
    const FLEET_ESTATE_TRASH_DAYS: f64 = 14.0;
    let scratch = FLEET_ESTATE_TRASH_DAYS * DAY;
    let outputs = settings.number("trash.job_outputs_days") * DAY;
    if alarm && free_pct.is_none() {
        rep.errors += 1;
        rep.lines.push(format!("trash-reap: the alarm pass needs a free-space reading for {root} and has none; nothing deleted, never reaped blind to the floor"));
        return rep;
    }
    let (units, mut keeps) = match scan(Path::new(root)) {
        Ok(got) => got,
        Err(e) => {
            let said = format!("{root} is unreadable ({})", err_name(&e));
            rep.errors += 1;
            rep.lines.push(format!("trash-reap: {said}; nothing deleted"));
            rep.refused = Some(said);
            return rep;
        }
    };
    let (mut past, mut young, mut due): (Vec<Unit>, usize, Option<f64>) = (Vec::new(), 0, None);
    // Bound to an approved manifest: an unlisted unit is never touched, and a listed one is skipped with its reason unless
    // it is still the very entry the dry pass read and still past the bound now.
    let (mut skipped, mut unlisted, mut seen): (Vec<Keep>, usize, BTreeSet<String>) = (Vec::new(), 0, BTreeSet::new());
    for mut u in units.iter().cloned() {
        let listed = match approved {
            None => None,
            Some(a) => match a.entries.get(&u.rel) {
                None => {
                    unlisted += 1;
                    continue;
                }
                Some(l) => {
                    seen.insert(u.rel.clone());
                    Some(l)
                }
            },
        };
        if let Some(said) = fenced(&u, &fences) {
            if listed.is_some() {
                let said = format!("the approved manifest lists {}, which is fenced: {said}", u.rel);
                rep.errors += 1;
                rep.lines.push(format!("trash-reap: REFUSED {said}; nothing deleted"));
                rep.refused = Some(said);
                return rep;
            }
            keeps.push(Keep { rel: u.rel.clone(), reason: said });
            continue;
        }
        if let Some(l) = listed {
            if u.kind != l.kind {
                skipped.push(Keep { rel: u.rel.clone(), reason: format!("it is a {} now; the dry pass read a {}", u.kind, l.kind) });
                continue;
            }
            if u.identity != l.identity {
                skipped.push(Keep { rel: u.rel.clone(), reason: "its identity (device, inode, mode, size, mtime) changed since the dry pass".into() });
                continue;
            }
        }
        let own = if u.rel.split('/').next() != Some(crate::gc_disk::ESTATE_SUBDIR) { 0.0 } else if u.kind != "directory" { scratch } else {
            // The job outputs a released room alone held (fleetd-tasks trash_release). A folder that cannot tell keeps, at any age.
            match fs::symlink_metadata(u.path.join(fleetd_tasks::trash_release::OUTPUTS_RECORD)) {
                Ok(_) => outputs,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => scratch,
                Err(e) => {
                    let keep = Keep { rel: u.rel.clone(), reason: format!("whether it holds job outputs cannot be read ({})", err_name(&e)) };
                    if listed.is_some() { skipped.push(keep) } else { keeps.push(keep) }
                    continue;
                }
            }
        };
        let bound = bound.max(own);
        let (age, basis) = unit_age(&u, now);
        u.age = age;
        u.basis = basis.clone();
        match age {
            None if listed.is_some() => skipped.push(Keep { rel: u.rel.clone(), reason: basis }),
            None => keeps.push(Keep { rel: u.rel.clone(), reason: basis }),
            Some(a) if a >= bound => {
                if let Err(reason) = if released_only { released(settings, &u, global_dir) } else { Ok(()) } {
                    let keep = Keep { rel: u.rel.clone(), reason };
                    if listed.is_some() { skipped.push(keep) } else { keeps.push(keep) }
                    continue;
                }
                past.push(u)
            }
            Some(a) => {
                young += 1;
                let crossing = now + (bound - a);
                due = Some(due.map_or(crossing, |d: f64| d.min(crossing)));
                if listed.is_some() {
                    skipped.push(Keep { rel: u.rel.clone(), reason: format!("it is no longer past the bound ({:.1} h old, the bound is {:.1} h)", a / HOUR, bound / HOUR) });
                }
            }
        }
    }
    if let Some(a) = approved {
        for rel in a.entries.keys().filter(|r| !seen.contains(*r)) {
            skipped.push(Keep { rel: rel.clone(), reason: "it is no longer a unit of the root (gone, or moved)".into() });
        }
    }
    rep.due = due;
    past.sort_by(|a, b| b.age.partial_cmp(&a.age).unwrap_or(std::cmp::Ordering::Equal));
    rep.lines.push(format!("trash-reap: {mode}; root {}; free {}; retention {} d / floor {} h; {} entries, {} past the bound",
                           configured.display(), pct_text(free_pct), g(retention / DAY), g(floor / HOUR), units.len(), past.len()));
    rep.lines.push(format!("  {bar_text}"));
    if census.is_none() && !past.is_empty() {
        *census = Some(crate::gc_disk::held_paths(proc_root, census_roots));
    }
    if !past.is_empty() {
        if let Some(Err(e)) = census.as_ref() {
            let said = format!("process census failed ({e})");
            rep.errors += 1;
            rep.lines.push(format!("trash-reap: {said}; nothing deleted"));
            rep.refused = Some(said);
            return rep;
        }
    }
    let mut manifest = None;
    let opened = manifest_path(settings, global_dir, now).and_then(|path| {
        let mut m = Manifest::open(&path)?;
        let mut header = json!({"kind": "header", "at": now, "pass_name": path.file_name().map(|n| n.to_string_lossy().into_owned()),
                     "dry": !apply, "mode": mode, "root": root, "configured": configured.to_string_lossy(), "free_pct": free_pct,
                     "read_at_ns": read_at_ns as i64,
                     "need_free": need, "fill": fill.as_ref().map(|f| f.json(runway_h)),
                     "settings": {"retention_days": retention / DAY, "min_age_h": floor / HOUR, "alarm_free_pct": bar, "fill_runway_h": runway_h, "stack_disk_free_min_pct": stack_pct,
                                  "per_pass": cap, "root": configured.to_string_lossy()}});
        if let Some(a) = approved { header["approved"] = a.json(); }
        m.row(header)?;
        for k in &skipped { m.row(json!({"kind": "entry", "verdict": "skipped", "path": k.rel, "reason": k.reason}))?; }
        if apply {
            m.file.sync_data()?;
            if let Some(dir) = path.parent() { fleetd_infra::fs::sync_dir(dir)?; }
        }
        Ok((path, m))
    });
    match opened {
        Ok((path, m)) => { rep.manifest = Some(path.to_string_lossy().into_owned()); manifest = Some(m); }
        Err(e) => {
            let said = format!("trash-reap: the manifest cannot be written ({}: {})", err_name(&e), crate::py_os_error(&e, None));
            if apply { rep.errors += 1; rep.lines.push(format!("{said}; nothing deleted")); return rep; }
            rep.lines.push(format!("{said}; the report stands, nothing was deleted (dry)"));
        }
    }
    let (held, complete) = match census.as_ref() {
        Some(Ok(c)) => c.clone(),
        Some(Err(_)) | None => (BTreeSet::new(), true),
    };
    let mut projected = free.unwrap_or(0);
    let (mut deleted, mut would, mut freed_total) = (0usize, 0usize, 0u64);
    let (mut manifest_sized, mut walked) = (0usize, 0usize);
    let (mut oldest, mut newest): (Option<f64>, Option<f64>) = (None, None);
    let mut stopped: Option<&str> = None;
    let blind = approved.is_some() && !complete && !past.is_empty();
    if blind {
        rep.errors += 1;
        stopped = Some("UNKNOWN custody: the process census is incomplete");
        rep.lines.push("  UNKNOWN custody: the process census is incomplete (a process of this user cannot be read); bound to a manifest, nothing is deleted on a census that cannot prove no process holds an entry".into());
    } else if !complete && !past.is_empty() {
        rep.lines.push("  the process census is incomplete (a process of this user cannot be read); a holder it cannot prove is not named, and no candidate is kept on this reading alone".into());
    }
    let n_past = past.len();
    let todo: &[Unit] = if blind { &[] } else { &past };
    for u in todo {
        if cpu_until.is_some_and(|until| apply && crate::gc_loop::thread_time() >= until) {
            stopped = Some("the CPU budget is spent");
            let left = n_past - deleted - would;
            rep.lines.push(format!("  the CPU budget is spent; {left} older entr{} wait for the next pass", entries(left)));
            break;
        }
        if deleted + would >= cap {
            stopped = Some("the per-pass cap is reached");
            let left = n_past - deleted - would;
            rep.lines.push(format!("  the per-pass cap ({cap}) is reached; {left} older entr{} wait for the next pass", entries(left)));
            break;
        }
        let ((size, nodes), from_manifest) = if !apply && !audit {
            if let Some(m) = manifest_size(&u.path, u.kind) {
                manifest_sized += 1;
                (m, true)
            } else {
                walked += 1;
                match measure(&u.path) {
                    Ok(m) => (m, false),
                    Err(e) => {
                        keeps.push(Keep { rel: u.rel.clone(), reason: e.to_string() });
                        rep.lines.push(format!("  KEPT {} ({}): {e}", u.rel, age_text(u)));
                        continue;
                    }
                }
            }
        } else {
            walked += 1;
            match measure(&u.path) {
                Ok(m) => (m, false),
                Err(e) => {
                    keeps.push(Keep { rel: u.rel.clone(), reason: e.to_string() });
                    rep.lines.push(format!("  KEPT {} ({}): {e}", u.rel, age_text(u)));
                    continue;
                }
            }
        };
        let upath = u.path.to_string_lossy();
        if held.iter().any(|h| under(h, &upath)) {
            keeps.push(Keep { rel: u.rel.clone(), reason: "a process holds something inside it".into() });
            rep.lines.push(format!("  KEPT {} ({}): a process holds something inside it", u.rel, age_text(u)));
            continue;
        }
        if let Some(Err(why)) = approved.map(|a| unchanged_inside(u, a)) {
            rep.lines.push(format!("  KEPT {} ({}): {why}", u.rel, age_text(u)));
            keeps.push(Keep { rel: u.rel.clone(), reason: why });
            continue;
        }
        if alarm && cleared(projected) {
            stopped = Some("free space is at or over the bar");
            let left = n_past - deleted - would;
            rep.lines.push(format!("  free space is {} ({:.1}%), at or over the bar; the {left} older entr{} stay",
                                   human(projected), percent(total.unwrap_or(0), projected).unwrap_or(0.0), entries(left)));
            break;
        }
        let age = u.age.unwrap_or(0.0);
        oldest = Some(oldest.map_or(age, |o| o.max(age)));
        newest = Some(newest.map_or(age, |n| n.min(age)));
        if !apply {
            would += 1;
            projected += size;
            rep.would.push(("trash".into(), u.rel.clone()));
            rep.lines.push(format!("  [DRY] would delete {} ({}, {})", u.rel, human(size), age_text(u)));
            record_row(&mut manifest, &mut rep, json!({"kind": "entry", "verdict": "would-delete", "path": u.rel, "abs": upath, "entry_kind": u.kind,
                         "identity": ident_json(&u.identity), "bytes": size, "nodes": nodes, "size_source": if from_manifest { "manifest" } else { "walk" },
                         "age_s": u.age, "age_basis": u.basis}), false, true, "manifest incomplete");
            continue;
        }
        let Some(del_res) = apply_unit(&mut manifest, &mut rep, u, root, &fences, (size, nodes), approved.and_then(|a| a.read_at_ns)) else {
            stopped = Some("the manifest cannot be written");
            break;
        };
        let row = match del_res {
            Err(e) => {
                rep.errors += 1;
                rep.lines.push(format!("  FAILED {} ({}): {e}", u.rel, age_text(u)));
                json!({"kind": "entry", "verdict": "failed", "path": u.rel, "abs": upath, "entry_kind": u.kind,
                       "bytes": size, "age_s": u.age, "age_basis": u.basis, "reason": e.to_string()})
            }
            Ok(freed) => {
                deleted += 1;
                freed_total += freed;
                projected += freed;
                rep.acts.push(("trash".into(), u.rel.clone()));
                rep.lines.push(format!("  DELETED {} ({}, {})", u.rel, human(freed), age_text(u)));
                json!({"kind": "entry", "verdict": "deleted", "path": u.rel, "abs": upath, "entry_kind": u.kind,
                       "identity": ident_json(&u.identity), "bytes": freed, "nodes": nodes, "age_s": u.age, "age_basis": u.basis})
            }
        };
        if !record_row(&mut manifest, &mut rep, row, true, false, "stopping pass") {
            stopped = Some("the manifest cannot be written");
            break;
        }
    }
    for k in &keeps {
        rep.lines.push(format!("  KEPT {}: {}", k.rel, k.reason));
        if manifest.is_none() { continue; }
        let row = json!({"kind": "entry", "verdict": "kept", "path": k.rel, "reason": k.reason});
        if !record_row(&mut manifest, &mut rep, row, apply, !apply, "manifest incomplete") && apply {
            stopped = Some("the manifest cannot be written");
        }
    }
    for k in &skipped {
        rep.lines.push(format!("  SKIPPED {}: {}", k.rel, k.reason));
    }
    let would_bytes = if apply { 0 } else { projected - free.unwrap_or(0) };
    let projected_pct = total.and_then(|t| percent(t, projected));
    let mut totals = json!({"entries": units.len(), "past": n_past, "young": young, "deleted": deleted, "would": would,
        "bytes": if apply { freed_total } else { 0 }, "would_bytes": would_bytes, "oldest_age_s": oldest, "newest_age_s": newest,
        "kept": keeps.len(), "mode": mode, "free_pct": free_pct, "projected_free_pct": projected_pct,
        "need_free": need, "fill": fill.as_ref().map(|f| f.json(runway_h)),
        "manifest_sized": manifest_sized, "walked": walked, "audited": audit});
    if let Some(a) = approved {
        totals["listed"] = json!(a.entries.len());
        totals["skipped"] = json!(skipped.len());
        totals["unlisted"] = json!(unlisted);
        totals["approved_sha256"] = json!(a.sha256);
        rep.lines.push(format!("  bound to {} (sha256 {}): {} listed, {} skipped, {} unlisted entr{} untouched",
                               a.path.display(), a.sha256, a.entries.len(), skipped.len(), unlisted, entries(unlisted)));
    }
    if let Some(s) = stopped {
        totals["stopped"] = json!(s);
        rep.lines.push(format!("  stopped: {s}"));
    }
    let verdict = if apply { format!("{deleted} deleted, {}", human(freed_total)) } else { format!("{would} would go, {}", human(would_bytes)) };
    rep.lines.push(format!("trash-reap: {mode}; {} entr{} scanned, {n_past} past the bound, {verdict}; {} kept with a reason; free {} -> {}",
                           units.len(), entries(units.len()), keeps.len(), pct_text(free_pct), pct_text(projected_pct)));
    let mut row = totals.clone();
    row["kind"] = json!("totals");
    row["dry"] = json!(!apply);
    if manifest.is_some() { record_row(&mut manifest, &mut rep, row, apply, !apply, "manifest incomplete"); }
    rep.manifest_sha256 = manifest.as_ref().map(Manifest::sha256);
    rep.totals = totals.as_object().cloned().unwrap_or_default();
    rep
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    fn measure_with_dev(path: &Path, mut dev_of: impl FnMut(&Path, &EntryStat) -> u64) -> Result<(u64, u64), Why> {
        measure_with_mount(path, |p, st| (dev_of(p, st), st.mnt_id()))
    }

    fn delete_tree(path: &Path, root_dev: Option<u64>) -> Result<u64, Why> {
        delete_tree_with_hook(path, root_dev, MAX_OPEN_DIRS, &mut |_| {})
    }

    fn delete_tree_with_hook(path: &Path, root_dev: Option<u64>, max_open: usize, after_list: &mut dyn FnMut(&Path)) -> Result<u64, Why> {
        let (root_parent, unit_name, _) = HeldDirectory::open_parent_of(path)
            .map_err(|e| Why::Unknown(format!("{} cannot be read ({})", path.display(), err_name(&e))))?;
        let root_mnt = root_parent.stat().ok().and_then(|s| s.mnt_id());
        let root_mount = root_dev.map(|d| (d, root_mnt));
        delete_tree_at(root_parent, &unit_name, path, root_mount, None, None, max_open, None, after_list, &mut |_, st| (st.dev(), st.mnt_id()))
    }

    fn delete_with_hook(unit: &Unit, root: &str, fences: &[PathBuf], after_list: &mut dyn FnMut(&Path)) -> Result<u64, Why> {
        delete_with_hooks(unit, root, fences, None, after_list, &mut |_, st| (st.dev(), st.mnt_id()))
    }

    struct TmpDir(PathBuf);

    impl TmpDir {
        fn new(tag: &str) -> Self {
            let p = std::env::temp_dir().join(format!("fleetd-gctrash-hardening-{tag}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).unwrap();
            Self(fs::canonicalize(&p).unwrap())
        }
    }

    impl Drop for TmpDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn test_settings(trash: &Path, manifests: &Path) -> Settings {
        let mut doc = Map::new();
        doc.insert("trash.root".into(), json!(trash.to_string_lossy()));
        doc.insert("trash.manifest_dir".into(), json!(manifests.to_string_lossy()));
        doc.insert("trash.retention_days".into(), json!(7.0));
        doc.insert("trash.alarm_free_pct".into(), json!(0.0));
        Settings::with(doc)
    }

    fn bind_manifest(path: &str) -> Opts {
        let sha = fleetd_infra::crypto::sha256_hex(&fs::read(path).unwrap());
        let approved = load_manifest(Path::new(path), &sha).unwrap();
        Opts { manifest: Some(approved), ..Opts::default() }
    }

    // danger: stuck: a walk that recurses overflows its stack on a deep tree and ends the whole front. The cost grows with the
    // square of the depth and more, so the stack is small, not the tree deep: a frame a level would need under 400 bytes.
    #[test]
    fn red_green_deep_delete_tree() {
        let tmp = TmpDir::new("deep");
        let deep_root = tmp.0.join("deep");
        fs::create_dir_all(&deep_root).unwrap();
        let mut cur = deep_root.clone();
        for _ in 0..250 {
            cur.push("a");
            fs::create_dir(&cur).unwrap();
        }
        fs::write(cur.join("leaf.bin"), b"payload").unwrap();

        let target = deep_root.clone();
        let handle = std::thread::Builder::new()
            .name("deep-delete-tooth".into())
            .stack_size(96 * 1024)
            .spawn(move || delete_tree(&target, None))
            .unwrap();
        let freed = handle.join().expect("iterative delete_tree must not stack-overflow").expect("deep tree deletes cleanly");
        assert!(freed > 0);
        assert!(!deep_root.exists());

        // Also verify owned read-only (0o500 fchmod and 0o000 O_PATH+/proc/self/fd) subdirs delete cleanly
        // and a symlink to an outside read-only dir does not alter target mode.
        let outside = tmp.0.join("outside-ro");
        fs::create_dir_all(&outside).unwrap();
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o500)).unwrap();
        let unit_dir = tmp.0.join("ro-unit");
        let inner_ro = unit_dir.join("inner-ro");
        let inner_zero = unit_dir.join("inner-000");
        fs::create_dir_all(&inner_ro).unwrap();
        fs::create_dir_all(&inner_zero).unwrap();
        fs::write(inner_ro.join("f.txt"), b"x").unwrap();
        fs::write(inner_zero.join("z.txt"), b"z").unwrap();
        symlink(&outside, unit_dir.join("link-to-outside")).unwrap();
        fs::set_permissions(&inner_ro, fs::Permissions::from_mode(0o500)).unwrap();
        fs::set_permissions(&inner_zero, fs::Permissions::from_mode(0o000)).unwrap();

        let res = delete_tree(&unit_dir, None);
        let outside_mode = fs::symlink_metadata(&outside).unwrap().mode() & 0o777;
        // Also prove open_dir_child_restore_mode refuses a symlink directly without altering the target's mode.
        let direct_link = tmp.0.join("direct-link-to-outside");
        symlink(&outside, &direct_link).unwrap();
        let outside_md = fs::symlink_metadata(&outside).unwrap();
        let tmp_dir = HeldDirectory::open(&tmp.0).unwrap();
        let direct_err = tmp_dir.open_dir_child_restore_mode(OsStr::new("direct-link-to-outside"), outside_md.dev(), outside_md.ino(), None, euid());
        let outside_mode_after = fs::symlink_metadata(&outside).unwrap().mode() & 0o777;
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o755)).unwrap();
        res.expect("owned read-only (0o500 and 0o000) subdirs and symlink inside unit must delete");
        assert!(direct_err.is_err(), "open_dir_child_restore_mode must refuse symlinks");
        assert!(!unit_dir.exists());
        assert!(outside.exists());
        assert_eq!(outside_mode, 0o500, "symlink target permissions must not be changed");
        assert_eq!(outside_mode_after, 0o500, "direct symlink chmod must never touch target");
    }

    #[test]
    fn red_green_measure_root_dev_boundary() {
        let tmp = TmpDir::new("measure-dev");
        let unit_dir = tmp.0.join("unit");
        let child_mount = unit_dir.join("bind-mnt");
        fs::create_dir_all(&child_mount).unwrap();
        fs::write(unit_dir.join("local.txt"), b"ok").unwrap();
        fs::write(child_mount.join("live.txt"), b"do-not-walk").unwrap();

        let mut visited = Vec::new();
        let err = measure_with_dev(&unit_dir, |p, md| {
            visited.push(p.to_path_buf());
            if p == child_mount {
                md.dev().wrapping_add(1)
            } else {
                md.dev()
            }
        })
        .expect_err("measure must refuse a child on another device");
        assert!(err.to_string().contains("another filesystem"), "unexpected error: {err}");
        assert!(
            !visited.iter().any(|p| p == &child_mount.join("live.txt")),
            "measure must never descend across a mount boundary: {visited:?}"
        );
    }

    #[test]
    fn red_green_unit_that_is_a_mount_point_is_kept() {
        let tmp = TmpDir::new("unit-mount");
        let unit_dir = tmp.0.join("unit");
        fs::create_dir_all(unit_dir.join("inner")).unwrap();
        fs::write(unit_dir.join("inner/live.txt"), b"another filesystem's data").unwrap();
        // The unit and everything under it report one device, its parent another: the unit is a mount point.
        let err = measure_with_dev(&unit_dir, |p, md| if p.starts_with(&unit_dir) { md.dev().wrapping_add(1) } else { md.dev() })
            .expect_err("a unit that is itself a mount point must be kept, never measured as deletable");
        assert!(err.to_string().contains("another filesystem"), "unexpected error: {err}");
        assert!(unit_dir.join("inner/live.txt").exists());
    }

    #[test]
    fn red_green_proc_unreadable_fails_closed_and_scopes_roots() {
        let tmp = TmpDir::new("proc-fail-closed");
        let trash = tmp.0.join("trash");
        let old_unit = trash.join("gcloop/20250101T000000Z");
        fs::create_dir_all(&old_unit).unwrap();
        fs::write(old_unit.join("old.bin"), b"keep-when-proc-unreadable").unwrap();
        let settings = test_settings(&trash, &tmp.0.join("manifests"));
        let now = stamp_time("20250201T000000Z").unwrap();

        // Part A: unreadable /proc must fail closed and refuse deletions even with a reviewed manifest.
        let dry = run(&settings, false, now, &tmp.0, &Opts::default(), Some((BTreeSet::new(), true)));
        assert_eq!(dry.errors, 0, "{:#?}", dry.lines);
        let bound = bind_manifest(dry.manifest.as_deref().expect("dry pass writes manifest"));
        let missing_proc = tmp.0.join("no-such-proc");
        let rep = run_with_proc(&settings, true, now, &tmp.0, &bound, None, &missing_proc);
        assert!(rep.errors > 0, "unreadable /proc must record an error: {:#?}", rep.lines);
        assert!(
            rep.refused.as_deref().is_some_and(|r| r.contains("process census failed")),
            "unreadable /proc must refuse with process census failed: {:#?}",
            rep.refused
        );
        assert!(rep.acts.is_empty(), "unreadable /proc must delete nothing: {:#?}", rep.acts);
        assert!(old_unit.exists(), "expired unit must survive when /proc is unreadable");

        // Part B: readable /proc with an unreadable child of a parent whose cwd is inside trash root
        // must be detected as incomplete (proving chosen roots are passed to held_paths, not &[]).
        let fake_proc = tmp.0.join("fake-proc");
        let me = euid();
        let p100 = fake_proc.join("100");
        let p101 = fake_proc.join("101");
        fs::create_dir_all(p100.join("fd")).unwrap();
        fs::create_dir_all(p101.join("fd")).unwrap();
        fs::write(p100.join("status"), format!("State:\tS (sleeping)\nUid:\t{me}\t{me}\t{me}\t{me}\nPPid:\t1\n")).unwrap();
        symlink(&trash, p100.join("cwd")).unwrap();
        symlink("/", p100.join("root")).unwrap();
        fs::write(p101.join("status"), format!("State:\tS (sleeping)\nUid:\t{me}\t{me}\t{me}\t{me}\nPPid:\t100\n")).unwrap();
        symlink("/", p101.join("cwd")).unwrap();
        symlink("/", p101.join("root")).unwrap();
        fs::set_permissions(p101.join("fd"), fs::Permissions::from_mode(0o000)).unwrap();
        let unreadable = fs::read_dir(p101.join("fd")).is_err();

        let scoped = run_with_proc(&settings, false, now, &tmp.0, &Opts::default(), None, &fake_proc);
        fs::set_permissions(p101.join("fd"), fs::Permissions::from_mode(0o755)).unwrap();
        assert!(unreadable, "test requires non-root so mode 000 fd dir is unreadable");
        assert!(
            scoped.lines.iter().any(|l| l.contains("the process census is incomplete")),
            "held_paths must receive chosen trash roots so unreadable child under trash-root parent marks census incomplete: {:#?}",
            scoped.lines
        );
    }

    #[test]
    fn red_green_scan_non_stamp_sibling() {
        let tmp = TmpDir::new("non-stamp-sibling");
        let trash = tmp.0.join("trash");
        let work_gc = trash.join("work-gc");
        // The container's trash time is its ctime, the wall clock when this test builds it, which no utime can set back:
        // judge eight days later, so the container itself is past 7-day retention and only the stamps decide.
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64() + 8.0 * DAY;
        let old_stamp = work_gc.join(crate::gc_retain::stamp_of(now - 31.0 * DAY));
        let young_stamp = work_gc.join(crate::gc_retain::stamp_of(now - HOUR));
        let (old_rel, young_rel) = (format!("work-gc/{}", crate::gc_retain::stamp_of(now - 31.0 * DAY)), format!("work-gc/{}", crate::gc_retain::stamp_of(now - HOUR)));
        let stray = work_gc.join("stray-note.txt");
        fs::create_dir_all(&old_stamp).unwrap();
        fs::create_dir_all(&young_stamp).unwrap();
        fs::write(old_stamp.join("expired.bin"), b"old").unwrap();
        fs::write(young_stamp.join("fresh.bin"), b"young").unwrap();
        fs::write(&stray, b"stray").unwrap();

        // Backdate work-gc container mtime to 30 days before `now` so collapsing it would wipe young_stamp!
        let old_mtime = UNIX_EPOCH + Duration::from_secs((now - 30.0 * DAY) as u64);
        fs::File::open(&work_gc).unwrap().set_modified(old_mtime).unwrap();

        let (units, keeps) = scan(&trash).unwrap();
        assert!(!units.iter().any(|u| u.rel == "work-gc"), "container dir with stamp children must not collapse into one unit: {units:?}");
        assert!(units.iter().any(|u| u.rel == old_rel), "old stamp dir must be scanned individually: {units:?}");
        assert!(units.iter().any(|u| u.rel == young_rel), "young stamp dir must be scanned individually: {units:?}");
        assert!(keeps.iter().any(|k| k.rel == "work-gc/stray-note.txt"), "stray non-stamp sibling must be recorded as Keep: {keeps:?}");

        let settings = test_settings(&trash, &tmp.0.join("manifests"));
        let dry = run(&settings, false, now, &tmp.0, &Opts::default(), Some((BTreeSet::new(), true)));
        assert_eq!(dry.errors, 0, "{:#?}", dry.lines);
        assert_eq!(dry.would, vec![("trash".to_string(), old_rel.clone())]);
        let bound = bind_manifest(dry.manifest.as_deref().expect("dry pass writes manifest"));
        let applied = run(&settings, true, now, &tmp.0, &bound, Some((BTreeSet::new(), true)));
        assert_eq!(applied.errors, 0, "{:#?}", applied.lines);
        assert!(!old_stamp.exists(), "expired stamp dir should be reaped");
        assert!(young_stamp.join("fresh.bin").exists(), "young stamp dir must survive despite stray sibling and old container mtime");
        assert!(stray.exists(), "stray non-stamp sibling must survive as Keep");
        let _ = SystemTime::now();
    }

    #[test]
    fn red_green_manifest_rows_each_keep_with_its_reason() {
        let tmp = TmpDir::new("kept-rows");
        let trash = tmp.0.join("trash");
        // A stray sibling makes gcloop a mixed container, whose stamps age from no earlier than its ctime (the wall clock now):
        // judge forty days on, so both stamps are past the 7-day bound and only the census decides.
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64() + 40.0 * DAY;
        let (old_rel, held_rel) = (format!("gcloop/{}", stamp_of(now - 31.0 * DAY)), format!("gcloop/{}", stamp_of(now - 30.0 * DAY)));
        let old_unit = trash.join(&old_rel);
        let held_unit = trash.join(&held_rel);
        fs::create_dir_all(&old_unit).unwrap();
        fs::create_dir_all(&held_unit).unwrap();
        fs::write(old_unit.join("old.bin"), b"old").unwrap();
        fs::write(held_unit.join("open.log"), b"held").unwrap();
        fs::write(trash.join("gcloop/stray-note.txt"), b"stray").unwrap();
        let settings = test_settings(&trash, &tmp.0.join("manifests"));
        let held: BTreeSet<String> = [held_unit.join("open.log").to_string_lossy().into_owned()].into();
        let rows = |path: &str| -> Vec<Value> {
            fs::read_to_string(path).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect()
        };
        let kept_rows = |rows: &[Value]| -> Vec<(String, String)> {
            rows.iter().filter(|r| r["kind"] == "entry" && r["verdict"] == "kept")
                .map(|r| (r["path"].as_str().unwrap().to_string(), r["reason"].as_str().unwrap().to_string())).collect()
        };

        let dry = run(&settings, false, now, &tmp.0, &Opts::default(), Some((held.clone(), true)));
        assert_eq!(dry.errors, 0, "{:#?}", dry.lines);
        let path = dry.manifest.clone().expect("dry pass writes manifest");
        let got = rows(&path);
        let kept = kept_rows(&got);
        assert!(kept.contains(&(held_rel.clone(), "a process holds something inside it".into())), "{got:#?}");
        assert_eq!(dry.would, vec![("trash".to_string(), old_rel.clone())], "{:#?}", dry.lines);
        assert!(kept.iter().any(|(p, r)| p == "gcloop/stray-note.txt" && r.contains("non-stamp sibling")), "{got:#?}");
        let totals = got.last().unwrap();
        assert_eq!(totals["kind"], "totals");
        assert_eq!(totals["kept"], json!(kept.len()), "totals.kept counts the kept rows: {got:#?}");
        assert_eq!(dry.totals["kept"], json!(kept.len()));
        let last_act = got.iter().rposition(|r| r["verdict"] == "would-delete").unwrap();
        let first_kept = got.iter().position(|r| r["verdict"] == "kept").unwrap();
        assert!(last_act < first_kept, "kept rows follow the acted-on rows, before the totals: {got:#?}");

        // A kept row is a record, never a binding: the reviewed dry manifest still binds its apply.
        let bound = bind_manifest(&path);
        let applied = run(&settings, true, now, &tmp.0, &bound, Some((held, true)));
        assert_eq!(applied.errors, 0, "{:#?}", applied.lines);
        assert!(!old_unit.exists(), "the listed expired unit is reaped");
        assert!(held_unit.join("open.log").exists(), "the held unit survives");
        let got = rows(applied.manifest.as_deref().expect("apply writes manifest"));
        assert_eq!(got.last().unwrap()["kept"], json!(kept_rows(&got).len()), "{got:#?}");
    }

    #[test]
    fn red_green_mixed_container_does_not_age_backwards() {
        let tmp = TmpDir::new("mixed-container-age");
        let trash = tmp.0.join("trash");
        let now = stamp_time("20250201T000000Z").unwrap();
        let recent_mtime = UNIX_EPOCH + Duration::from_secs((now - HOUR) as u64);

        // Non-pass directory trashed 1 hour ago that happens to hold a non-stamp sibling AND a 2020 stamp-named child.
        let project = trash.join("some-project");
        let old_named_child = project.join("20200101T000000Z");
        fs::create_dir_all(&old_named_child).unwrap();
        fs::write(old_named_child.join("archived.bin"), b"trashed-today").unwrap();
        fs::write(project.join("README.md"), b"docs").unwrap();
        fs::File::open(&project).unwrap().set_modified(recent_mtime).unwrap();

        // Pure pass container (ONLY stamp-named subdirs) whose container mtime was bumped 1 hour ago
        // when a fresh pass dir was created: its old pass dir must STILL age by its own stamp.
        let pure_pass = trash.join("gcloop");
        let pure_old = pure_pass.join("20250101T000000Z");
        let pure_young = pure_pass.join("20250131T230000Z");
        fs::create_dir_all(&pure_old).unwrap();
        fs::create_dir_all(&pure_young).unwrap();
        fs::write(pure_old.join("old.bin"), b"old").unwrap();
        fs::write(pure_young.join("young.bin"), b"young").unwrap();
        fs::File::open(&pure_pass).unwrap().set_modified(recent_mtime).unwrap();

        let settings = test_settings(&trash, &tmp.0.join("manifests"));
        let dry_today = run(&settings, false, now, &tmp.0, &Opts::default(), Some((BTreeSet::new(), true)));
        assert_eq!(dry_today.errors, 0, "{:#?}", dry_today.lines);
        assert!(
            !dry_today.would.iter().any(|(_, rel)| rel == "some-project/20200101T000000Z"),
            "stamp-named child inside a non-pass directory trashed 1h ago must NOT be aged backwards by its filename: {:#?}",
            dry_today.lines
        );
        assert!(
            dry_today.would.iter().any(|(_, rel)| rel == "gcloop/20250101T000000Z"),
            "pure pass container's expired stamp dir must still be proposed despite fresh container mtime: {:#?}",
            dry_today.lines
        );
        assert!(
            !dry_today.would.iter().any(|(_, rel)| rel == "gcloop/20250131T230000Z"),
            "pure pass container's young stamp dir must stay: {:#?}",
            dry_today.lines
        );

        // Eight days after the container entered the trash (its ctime: the wall clock when this test built it, since no
        // utime call can set a ctime back), once it is past 7-day retention, the split stamp child becomes eligible.
        let later = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64() + 8.0 * DAY;
        let dry_later = run(&settings, false, later, &tmp.0, &Opts::default(), Some((BTreeSet::new(), true)));
        assert_eq!(dry_later.errors, 0, "{:#?}", dry_later.lines);
        assert!(
            dry_later.would.iter().any(|(_, rel)| rel == "some-project/20200101T000000Z"),
            "once the mixed container ages past retention, its stamp-named child should become eligible: {:#?}",
            dry_later.lines
        );
    }
    #[test]
    fn red_green_mixed_container_renamed_in_with_an_old_mtime_ages_from_its_move() {
        // A rename keeps a directory's own mtime and sets only its ctime, so a project last written 30 days ago and moved
        // into the trash now carries a 30-day-old mtime: aged by it, its stamp-named child would go on the first pass.
        let tmp = TmpDir::new("mixed-container-rename");
        let trash = tmp.0.join("trash");
        fs::create_dir_all(&trash).unwrap();
        let src = tmp.0.join("src").join("some-project");
        fs::create_dir_all(src.join("20200101T000000Z")).unwrap();
        fs::write(src.join("20200101T000000Z").join("archived.bin"), b"trashed-today").unwrap();
        fs::write(src.join("README.md"), b"docs").unwrap();
        fs::File::open(&src).unwrap().set_modified(SystemTime::now() - Duration::from_secs(30 * 86400)).unwrap();
        fs::rename(&src, trash.join("some-project")).unwrap();
        let moved = fs::symlink_metadata(trash.join("some-project")).unwrap();
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64();
        assert!(now - mtime_f(&moved) > 29.0 * DAY, "the rename kept the old mtime (the condition under test)");

        let settings = test_settings(&trash, &tmp.0.join("manifests"));
        let dry = run(&settings, false, now, &tmp.0, &Opts::default(), Some((BTreeSet::new(), true)));
        assert_eq!(dry.errors, 0, "{:#?}", dry.lines);
        assert!(
            !dry.would.iter().any(|(_, rel)| rel == "some-project/20200101T000000Z"),
            "a mixed container moved into the trash just now must not age its stamp child by its pre-move mtime: {:#?}",
            dry.lines
        );
        let later = run(&settings, false, now + 8.0 * DAY, &tmp.0, &Opts::default(), Some((BTreeSet::new(), true)));
        assert!(later.would.iter().any(|(_, rel)| rel == "some-project/20200101T000000Z"), "{:#?}", later.lines);
    }

    #[test]
    fn red_green_a_symlinked_manifest_is_refused() {
        let tmp = TmpDir::new("manifest-link");
        let trash = tmp.0.join("trash");
        fs::create_dir_all(trash.join("20200101T000000Z")).unwrap();
        let settings = test_settings(&trash, &tmp.0.join("manifests"));
        let dry = run(&settings, false, stamp_time("20250201T000000Z").unwrap(), &tmp.0, &Opts::default(), Some((BTreeSet::new(), true)));
        let real_manifest = PathBuf::from(dry.manifest.expect("dry pass writes manifest"));
        let bytes = fs::read(&real_manifest).unwrap();
        let sha = fleetd_infra::crypto::sha256_hex(&bytes);
        assert!(load_manifest(&real_manifest, &sha).is_ok(), "the manifest itself binds");
        let link = tmp.0.join("link.jsonl");
        symlink(&real_manifest, &link).unwrap();
        match load_manifest(&link, &sha) {
            Err(r) => assert_eq!(r.code, "manifest_refused", "{}", r.said),
            Ok(_) => panic!("a manifest read through a symlink must be refused before it is parsed"),
        }
    }

    #[test]
    fn red_green_tooth_a_mid_walk_open_fd_escape_refuses_before_unlink() {
        let tmp = TmpDir::new("tooth-a-open-escape");
        let outside = tmp.0.join("outside");
        fs::create_dir_all(&outside).unwrap();

        // Case A1: child dir moved OUT of unit while its dir fd is STILL OPEN (not evicted) must refuse with Why::Refused.
        let unit = tmp.0.join("unit");
        let sub = unit.join("sub");
        let escaped_sub = outside.join("escaped-sub");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("secret.txt"), b"must-not-unlink-outside-custody").unwrap();
        let (sub_t, esc_t) = (sub.clone(), escaped_sub.clone());
        let mut moved = false;
        let res = delete_tree_with_hook(&unit, None, MAX_OPEN_DIRS, &mut |dir| {
            if !moved && dir == sub_t {
                moved = true;
                fs::rename(&sub_t, &esc_t).unwrap();
            }
        });
        assert!(moved, "hook must fire after listing sub");
        assert!(matches!(res, Err(Why::Refused(_))), "moving open child dir out of custody must return Why::Refused: {res:?}");
        assert_eq!(fs::read(escaped_sub.join("secret.txt")).unwrap(), b"must-not-unlink-outside-custody");

        // Case A2: open ancestor `a` moved OUT of unit while grandchild `b` is active (all fds open, none evicted).
        let unit_a2 = tmp.0.join("unit-a2");
        let a = unit_a2.join("a");
        let b = a.join("b");
        let escaped_a = outside.join("escaped-a");
        fs::create_dir_all(&b).unwrap();
        fs::write(b.join("keep.txt"), b"ancestor-escaped").unwrap();
        let (a_t, b_t, esc_a_t) = (a.clone(), b.clone(), escaped_a.clone());
        let mut moved_a2 = false;
        let res_a2 = delete_tree_with_hook(&unit_a2, None, MAX_OPEN_DIRS, &mut |dir| {
            if !moved_a2 && dir == b_t {
                moved_a2 = true;
                fs::rename(&a_t, &esc_a_t).unwrap();
            }
        });
        assert!(moved_a2, "hook must fire after listing grandchild b");
        assert!(matches!(res_a2, Err(Why::Refused(_))), "moving open ancestor out of custody must refuse: {res_a2:?}");
        assert_eq!(fs::read(escaped_a.join("b/keep.txt")).unwrap(), b"ancestor-escaped");

        // Case A3: sub swapped to symlink -> outside-victim after listing must never touch outside-victim or displaced.
        let victim = tmp.0.join("outside-victim");
        fs::create_dir_all(&victim).unwrap();
        fs::write(victim.join("secret.txt"), b"must-survive").unwrap();
        let unit2 = tmp.0.join("unit2");
        let sub2 = unit2.join("sub");
        let displaced = tmp.0.join("displaced");
        fs::create_dir_all(&sub2).unwrap();
        fs::write(sub2.join("secret.txt"), b"trash").unwrap();
        let (s2, v2, d2) = (sub2.clone(), victim.clone(), displaced.clone());
        let mut swapped = false;
        let res2 = delete_tree_with_hook(&unit2, None, MAX_OPEN_DIRS, &mut |dir| {
            if !swapped && dir == s2 {
                swapped = true;
                fs::rename(&s2, &d2).unwrap();
                symlink(&v2, &s2).unwrap();
            }
        });
        assert!(swapped, "hook must fire after listing sub2");
        assert!(res2.is_err(), "swapped dir entry must fail closed: {res2:?}");
        assert_eq!(fs::read(victim.join("secret.txt")).unwrap(), b"must-survive");
        assert_eq!(fs::read(displaced.join("secret.txt")).unwrap(), b"trash");

        // Case A4: bounded max_open=3 eviction deletes deep tree cleanly AND catches evicted-ancestor escape.
        let unit_ok = tmp.0.join("unit-evict-ok");
        let mut ok_deep = unit_ok.clone();
        for i in 0..10 { ok_deep.push(format!("d{i}")); }
        fs::create_dir_all(&ok_deep).unwrap();
        fs::write(ok_deep.join("leaf.txt"), b"ok").unwrap();
        delete_tree_with_hook(&unit_ok, None, 3, &mut |_| {}).expect("bounded max_open=3 walk must delete cleanly");
        assert!(!unit_ok.exists());

        let unit_c = tmp.0.join("unit-c");
        let mut deep = unit_c.clone();
        let mut d5 = PathBuf::new();
        for i in 0..8 {
            deep.push(format!("d{i}"));
            if i == 5 { d5 = deep.clone(); }
        }
        fs::create_dir_all(&deep).unwrap();
        fs::write(deep.join("leaf.txt"), b"leaf").unwrap();
        let escape_host = tmp.0.join("escape-host");
        fs::create_dir_all(&escape_host).unwrap();
        fs::write(escape_host.join("innocent.txt"), b"keep").unwrap();
        let moved_d5 = escape_host.join("d5");
        let (deep_t, d5_t, moved_t) = (deep.clone(), d5.clone(), moved_d5.clone());
        let evict_err = delete_tree_with_hook(&unit_c, None, 3, &mut |dir| {
            if dir == deep_t { fs::rename(&d5_t, &moved_t).unwrap(); }
        });
        assert!(matches!(evict_err, Err(Why::Refused(_))), "moving evicted-parent subtree must refuse: {evict_err:?}");
        assert_eq!(fs::read(escape_host.join("innocent.txt")).unwrap(), b"keep");

        // Case A5: 2-level pass container moved out of trash root mid-walk is caught by root_anchor before unlinking.
        let trash = tmp.0.join("trash-anchor");
        let pass_dir = trash.join("gcloop");
        let pass_unit = pass_dir.join("20250101T000000Z");
        fs::create_dir_all(&pass_unit).unwrap();
        fs::write(pass_unit.join("keep.bin"), b"pass-escaped").unwrap();
        let (units, _) = super::scan(&trash).unwrap();
        let u = units.iter().find(|x| x.rel == "gcloop/20250101T000000Z").unwrap().clone();
        let escaped_pass = outside.join("escaped-gcloop");
        let (pd, ep, pu) = (pass_dir.clone(), escaped_pass.clone(), pass_unit.clone());
        let mut moved_pass = false;
        let anchor_err = delete_with_hook(&u, trash.to_str().unwrap(), &[], &mut |dir| {
            if !moved_pass && dir == pu {
                moved_pass = true;
                fs::rename(&pd, &ep).unwrap();
            }
        });
        assert!(moved_pass, "hook must fire on pass unit");
        assert!(matches!(anchor_err, Err(Why::Refused(_))), "moving 2-level pass dir out of root must refuse via root_anchor: {anchor_err:?}");
        assert_eq!(fs::read(escaped_pass.join("20250101T000000Z/keep.bin")).unwrap(), b"pass-escaped");
    }

    #[test]
    fn red_green_tooth_b_intermediate_symlink_between_root_and_parent_refused() {
        let tmp = TmpDir::new("tooth-b-intermediate-link");
        let trash = tmp.0.join("trash");
        let door_victim = trash.join("door-gc/20250101T000000Z");
        fs::create_dir_all(&door_victim).unwrap();
        fs::write(door_victim.join("release.bin"), b"release-owned-must-survive").unwrap();

        let alias = trash.join("alias");
        symlink(trash.join("door-gc"), &alias).unwrap();
        let aliased_unit_path = alias.join("20250101T000000Z");
        let u = unit(aliased_unit_path, "20250101T000000Z", &alias, "alias/20250101T000000Z".into()).unwrap();

        let res = delete(&u, trash.to_str().unwrap(), &[]);
        assert!(res.is_err(), "delete must refuse symlinked intermediate component between root and unit.parent: {res:?}");
        assert!(
            door_victim.join("release.bin").exists(),
            "delete must NEVER follow a symlinked intermediate component to delete another subtree under root"
        );

        // Also test swapping a real intermediate component to a symlink pointing outside `trash` before delete().
        let pass = trash.join("gcloop");
        let pass_unit = pass.join("20250101T000000Z");
        let outside = tmp.0.join("outside-target");
        fs::create_dir_all(&pass_unit).unwrap();
        fs::write(pass_unit.join("ok.bin"), b"trash").unwrap();
        fs::create_dir_all(outside.join("20250101T000000Z")).unwrap();
        fs::write(outside.join("20250101T000000Z/live.bin"), b"outside-live").unwrap();
        let u2 = unit(pass_unit.clone(), "20250101T000000Z", &pass, "gcloop/20250101T000000Z".into()).unwrap();
        let parked = tmp.0.join("parked-gcloop");
        fs::rename(&pass, &parked).unwrap();
        symlink(&outside, &pass).unwrap();
        let res2 = delete(&u2, trash.to_str().unwrap(), &[]);
        assert!(res2.is_err(), "delete must refuse swapped intermediate symlink to outside: {res2:?}");
        assert!(outside.join("20250101T000000Z/live.bin").exists(), "outside target must survive untouched");
    }

    #[test]
    fn red_green_manifest_write_flush_error() {
        let tmp = TmpDir::new("manifest-write-err");
        let p = tmp.0.join("ro-manifest.jsonl");
        fs::write(&p, b"").unwrap();
        // Read-only File returns EBADF on write(2); Manifest::row MUST propagate the io::Error.
        let mut m = Manifest { file: fs::File::open(&p).unwrap(), hash: fleetd_infra::crypto::Sha256Running::new() };
        let write_err = m.row(json!({"kind": "header"}));
        assert!(write_err.is_err(), "Manifest::row must propagate write errors instead of silently succeeding");

        // Writer whose write() succeeds and flush() fails MUST also propagate the io::Error.
        struct FlushFailWriter;
        impl Write for FlushFailWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> { Ok(buf.len()) }
            fn flush(&mut self) -> std::io::Result<()> { Err(std::io::Error::other("flush failed (ENOSPC)")) }
        }
        let mut w = FlushFailWriter;
        let flush_err = write_manifest_row(&mut w, json!({"kind": "totals", "would": 0}));
        assert!(flush_err.is_err(), "write_manifest_row must propagate flush errors");
    }

    #[test]
    fn red_green_same_dev_bind_mount_mnt_id_refused() {
        let tmp = TmpDir::new("same-dev-bind-mnt-id");
        let unit_dir = tmp.0.join("unit");
        let child_bind = unit_dir.join("bind-mnt");
        fs::create_dir_all(&child_bind).unwrap();
        fs::write(unit_dir.join("local.txt"), b"ok").unwrap();
        fs::write(child_bind.join("live.txt"), b"do-not-walk").unwrap();

        // 1. Live Linux statx(STATX_MNT_ID) populates mnt_id and matches fs::symlink_metadata fields identically.
        let held = HeldDirectory::open(&unit_dir).unwrap();
        let dir_st = held.stat().unwrap();
        let child_st = held.stat_child(OsStr::new("local.txt")).unwrap();
        let child_md = fs::symlink_metadata(unit_dir.join("local.txt")).unwrap();
        assert_eq!(identity_stat(&child_st), identity(&child_md), "statx EntryStat identity must match Metadata");
        #[cfg(target_os = "linux")]
        {
            assert!(dir_st.mnt_id().is_some(), "Linux statx(STATX_MNT_ID) must populate mnt_id");
            assert_eq!(dir_st.mnt_id(), child_st.mnt_id(), "same-mount child must share parent mnt_id");
        }
        // 2. EntryStat::matches_mount rejects same st_dev with a different mount ID (same-dev bind mount).
        let fake_bind_mnt = child_st.mnt_id().unwrap_or(100).wrapping_add(1);
        let mut bind_st = child_st;
        bind_st.mnt_id = Some(fake_bind_mnt);
        assert!(
            !bind_st.matches_mount(child_st.dev(), Some(child_st.mnt_id().unwrap_or(100))),
            "same st_dev with different mnt_id must NOT match mount"
        );

        // 3. measure_with_mount refuses a child with IDENTICAL st_dev but DIFFERENT mnt_id without descending.
        let mut visited = Vec::new();
        let err = measure_with_mount(&unit_dir, |p, st| {
            visited.push(p.to_path_buf());
            let base_mnt = st.mnt_id().unwrap_or(100);
            if p == child_bind {
                (st.dev(), Some(base_mnt.wrapping_add(1)))
            } else {
                (st.dev(), Some(base_mnt))
            }
        })
        .expect_err("measure must refuse a same-dev bind mount with a different mnt_id");
        assert!(err.to_string().contains("another filesystem"), "unexpected error: {err}");
        assert!(
            !visited.iter().any(|p| p == &child_bind.join("live.txt")),
            "measure must never descend into a same-dev bind mount: {visited:?}"
        );
    }

    #[test]
    fn red_green_codex_f1_missing_mnt_id_fails_closed() {
        let tmp = TmpDir::new("codex-f1-mnt-none");
        let unit_dir = tmp.0.join("unit");
        fs::create_dir_all(&unit_dir).unwrap();
        fs::write(unit_dir.join("local.txt"), b"ok").unwrap();
        let held = HeldDirectory::open(&unit_dir).unwrap();
        let st = held.stat().unwrap();
        #[cfg(target_os = "linux")]
        {
            assert!(st.mnt_id().is_some(), "Linux statx(STATX_MNT_ID) must populate mnt_id");
            assert!(
                !st.matches_mount(st.dev(), None),
                "EntryStat::matches_mount must fail closed when expected_mnt_id is None on Linux"
            );
            let mut missing = st;
            missing.mnt_id = None;
            assert!(
                !missing.matches_mount(st.dev(), st.mnt_id()),
                "EntryStat::matches_mount must fail closed when self.mnt_id is None on Linux"
            );
            assert!(
                !missing.matches_mount(st.dev(), None),
                "EntryStat::matches_mount must fail closed when both mnt_ids are None on Linux"
            );
            let mut rm_none = Some((st.dev(), None));
            assert!(
                check_mount(&mut rm_none, &unit_dir, st.dev(), st.mnt_id()).is_err(),
                "check_mount must fail closed when root mnt_id is None on Linux"
            );
            let mut rm_some = Some((st.dev(), st.mnt_id()));
            assert!(
                check_mount(&mut rm_some, &unit_dir, st.dev(), None).is_err(),
                "check_mount must fail closed when child mnt_id is None on Linux"
            );
            let mut rm_uninit = None;
            assert!(
                check_mount(&mut rm_uninit, &unit_dir, st.dev(), None).is_err(),
                "check_mount must fail closed when initial mnt_id is None on Linux"
            );
        }
    }

    #[test]
    fn red_green_codex_f2_delete_refuses_mount_boundary_and_missing_mnt_id() {
        // Optional child entrypoint when spawned inside `unshare -Ur -m` with a live kernel bind mount.
        if let Ok(bind_trash) = std::env::var("FLEETD_GCTRASH_BIND_TRASH") {
            let trash = PathBuf::from(&bind_trash);
            let (units, _) = scan(&trash).unwrap();
            let u = units.iter().find(|x| x.rel == "20250101T000000Z").expect("bound trash unit");
            let res = delete(u, trash.to_str().unwrap(), &[]);
            assert!(res.is_err(), "delete() must refuse across a real kernel bind mount: {res:?}");
            return;
        }

        let tmp = TmpDir::new("codex-f2-del-mnt");
        let tmp_dir = HeldDirectory::open(&tmp.0).unwrap();
        let tmp_st = tmp_dir.stat().unwrap();

        // (a) Direct delete_tree_at with missing mnt_id (None) MUST refuse and unlink nothing on Linux.
        let unit_none = tmp.0.join("unit-none");
        fs::create_dir_all(&unit_none).unwrap();
        fs::write(unit_none.join("secret.txt"), b"keep-when-mnt-none").unwrap();
        let rp1 = HeldDirectory::open(&tmp.0).unwrap();
        let res_none = delete_tree_at(
            rp1,
            OsStr::new("unit-none"),
            &unit_none,
            Some((tmp_st.dev(), None)),
            None,
            None,
            MAX_OPEN_DIRS,
            None,
            &mut |_| {},
            &mut |_, st| (st.dev(), st.mnt_id()),
        );
        #[cfg(target_os = "linux")]
        {
            assert!(res_none.is_err(), "delete_tree_at must refuse missing root mnt_id (None) on Linux: {res_none:?}");
            assert_eq!(
                fs::read(unit_none.join("secret.txt")).unwrap(),
                b"keep-when-mnt-none",
                "missing mnt_id must unlink nothing"
            );
        }

        // (b) Direct delete_tree_at with same st_dev + real distinct mnt_id from another live Linux mount (/proc).
        let unit_bind = tmp.0.join("unit-bind");
        fs::create_dir_all(&unit_bind).unwrap();
        fs::write(unit_bind.join("secret.txt"), b"keep-across-mount").unwrap();
        #[cfg(target_os = "linux")]
        {
            let proc_st = HeldDirectory::open(Path::new("/proc")).unwrap().stat().unwrap();
            assert!(proc_st.mnt_id().is_some(), "/proc statx must report a real mnt_id");
            assert_ne!(proc_st.mnt_id(), tmp_st.mnt_id(), "/proc must have a distinct mount ID from temp dir");
            let rp2 = HeldDirectory::open(&tmp.0).unwrap();
            let res_bind = delete_tree_at(
                rp2,
                OsStr::new("unit-bind"),
                &unit_bind,
                Some((tmp_st.dev(), proc_st.mnt_id())),
                None,
                None,
                MAX_OPEN_DIRS,
                None,
                &mut |_| {},
                &mut |_, st| (st.dev(), st.mnt_id()),
            );
            assert!(res_bind.is_err(), "delete_tree_at must refuse same-dev mismatched mnt_id: {res_bind:?}");
            assert_eq!(
                fs::read(unit_bind.join("secret.txt")).unwrap(),
                b"keep-across-mount",
                "mismatched mnt_id must unlink nothing"
            );

            // (c) Direct delete() descent hitting an INTERIOR same-dev bind mount (different mnt_id) AND
            // an interior missing mnt_id (None) MUST refuse before descending and preserve the mounted file!
            let trash_int = tmp.0.join("trash-interior-bind");
            let u_dir = trash_int.join("20250101T000000Z");
            let bind_sub = u_dir.join("bind-mnt");
            fs::create_dir_all(&bind_sub).unwrap();
            fs::write(bind_sub.join("protected.txt"), b"mounted-data-must-survive").unwrap();
            let (units, _) = scan(&trash_int).unwrap();
            let u = units.iter().find(|x| x.rel == "20250101T000000Z").unwrap().clone();
            let bind_sub_t = bind_sub.clone();
            let proc_mnt = proc_st.mnt_id();
            let res_int = delete_with_hooks(&u, trash_int.to_str().unwrap(), &[], None, &mut |_| {}, &mut |p, st| {
                if p == bind_sub_t { (st.dev(), proc_mnt) } else { (st.dev(), st.mnt_id()) }
            });
            assert!(res_int.is_err(), "delete() must refuse interior same-dev bind mount: {res_int:?}");
            assert_eq!(
                fs::read(bind_sub.join("protected.txt")).unwrap(),
                b"mounted-data-must-survive",
                "delete() must never unlink inside an interior bind mount"
            );
            let bind_sub_n = bind_sub.clone();
            let res_int_none = delete_with_hooks(&u, trash_int.to_str().unwrap(), &[], None, &mut |_| {}, &mut |p, st| {
                if p == bind_sub_n { (st.dev(), None) } else { (st.dev(), st.mnt_id()) }
            });
            assert!(res_int_none.is_err(), "delete() must fail closed on interior missing mnt_id: {res_int_none:?}");
            assert_eq!(
                fs::read(bind_sub.join("protected.txt")).unwrap(),
                b"mounted-data-must-survive",
                "delete() must never unlink when interior mnt_id is None"
            );

            // (d) Live kernel same-device `unshare -Ur -m` + `mount --bind` delete() test when userns is permitted.
            if std::process::Command::new("unshare").args(["-Ur", "-m", "true"]).status().is_ok_and(|s| s.success()) {
                let ns_trash = tmp.0.join("ns-trash");
                let ns_unit = ns_trash.join("20250101T000000Z");
                let ns_dst = ns_unit.join("bind-mnt");
                let ns_src = tmp.0.join("ns-src");
                fs::create_dir_all(&ns_dst).unwrap();
                fs::create_dir_all(&ns_src).unwrap();
                fs::write(ns_src.join("live-secret.txt"), b"kernel-bind-mount-secret").unwrap();
                let exe = std::env::current_exe().unwrap();
                let out = std::process::Command::new("unshare")
                    .args(["-Ur", "-m", "sh", "-c", "mount --bind \"$1\" \"$2\" && exec \"$3\" --exact gc_trash::tests::red_green_codex_f2_delete_refuses_mount_boundary_and_missing_mnt_id", "--"])
                    .arg(&ns_src)
                    .arg(&ns_dst)
                    .arg(&exe)
                    .env("FLEETD_GCTRASH_BIND_TRASH", &ns_trash)
                    .output()
                    .unwrap();
                assert!(
                    out.status.success(),
                    "live kernel bind-mount delete() child failed: stdout={} stderr={}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                );
                assert_eq!(
                    fs::read(ns_src.join("live-secret.txt")).unwrap(),
                    b"kernel-bind-mount-secret",
                    "target file inside real bind mount must survive intact"
                );
            }
        }
    }

    #[test]
    fn red_green_codex_f3_durable_pre_delete_intent_and_write_custody() {
        let tmp = TmpDir::new("codex-f3-intent-custody");

        // Part A1: world-writable trash root MUST fail write custody before unlink.
        let trash_ww = tmp.0.join("trash-ww");
        let unit_ww = trash_ww.join("20250101T000000Z");
        fs::create_dir_all(&unit_ww).unwrap();
        fs::write(unit_ww.join("keep.txt"), b"root-world-writable").unwrap();
        let (units, _) = scan(&trash_ww).unwrap();
        let u = units.iter().find(|x| x.rel == "20250101T000000Z").unwrap().clone();
        fs::set_permissions(&trash_ww, fs::Permissions::from_mode(0o777)).unwrap();
        let res_root = delete(&u, trash_ww.to_str().unwrap(), &[]);
        fs::set_permissions(&trash_ww, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(matches!(res_root, Err(Why::Refused(_))), "world-writable trash root must refuse: {res_root:?}");
        assert_eq!(fs::read(unit_ww.join("keep.txt")).unwrap(), b"root-world-writable");

        // Part A2: world-writable pass container (sub_parent) MUST fail write custody before unlink.
        let trash_sub = tmp.0.join("trash-sub-ww");
        let pass_dir = trash_sub.join("gcloop");
        let pass_unit = pass_dir.join("20250101T000000Z");
        fs::create_dir_all(&pass_unit).unwrap();
        fs::write(pass_unit.join("keep.txt"), b"sub-world-writable").unwrap();
        let (units2, _) = scan(&trash_sub).unwrap();
        let u2 = units2.iter().find(|x| x.rel == "gcloop/20250101T000000Z").unwrap().clone();
        fs::set_permissions(&pass_dir, fs::Permissions::from_mode(0o777)).unwrap();
        let res_sub = delete(&u2, trash_sub.to_str().unwrap(), &[]);
        fs::set_permissions(&pass_dir, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(matches!(res_sub, Err(Why::Refused(_))), "world-writable pass container must refuse: {res_sub:?}");
        assert_eq!(fs::read(pass_unit.join("keep.txt")).unwrap(), b"sub-world-writable");

        // Part A3: pre-existing AND mid-walk world-writable interior dir MUST fail custody before unlink.
        let trash_int = tmp.0.join("trash-int-ww");
        let int_unit = trash_int.join("20250101T000000Z");
        let int_sub = int_unit.join("world");
        fs::create_dir_all(&int_sub).unwrap();
        fs::write(int_sub.join("keep.txt"), b"pre-existing-world-writable").unwrap();
        let (units_int, _) = scan(&trash_int).unwrap();
        let u_int = units_int.iter().find(|x| x.rel == "20250101T000000Z").unwrap().clone();
        fs::set_permissions(&int_sub, fs::Permissions::from_mode(0o777)).unwrap();
        let res_int = delete(&u_int, trash_int.to_str().unwrap(), &[]);
        fs::set_permissions(&int_sub, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(matches!(res_int, Err(Why::Refused(_))), "pre-existing world-writable interior dir must refuse: {res_int:?}");
        assert_eq!(fs::read(int_sub.join("keep.txt")).unwrap(), b"pre-existing-world-writable");

        let trash_mid = tmp.0.join("trash-mid-ww");
        let mid_unit = trash_mid.join("20250101T000000Z");
        let mid_sub = mid_unit.join("sub");
        fs::create_dir_all(&mid_sub).unwrap();
        fs::write(mid_sub.join("keep.txt"), b"mid-world-writable").unwrap();
        let (units3, _) = scan(&trash_mid).unwrap();
        let u3 = units3.iter().find(|x| x.rel == "20250101T000000Z").unwrap().clone();
        let mid_sub_t = mid_sub.clone();
        let mut flipped = false;
        let res_mid = delete_with_hook(&u3, trash_mid.to_str().unwrap(), &[], &mut |dir| {
            if !flipped && dir == mid_sub_t {
                flipped = true;
                fs::set_permissions(&mid_sub_t, fs::Permissions::from_mode(0o777)).unwrap();
            }
        });
        fs::set_permissions(&mid_sub, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(flipped, "hook must fire on mid_sub");
        assert!(matches!(res_mid, Err(Why::Refused(_))), "mid-walk world-writable dir must refuse before unlink: {res_mid:?}");
        assert_eq!(fs::read(mid_sub.join("keep.txt")).unwrap(), b"mid-world-writable");

        // Part B1: apply pass MUST write durable pre-delete `delete_intent` row BEFORE `deleted` row.
        let trash = tmp.0.join("trash-intent");
        let old_unit = trash.join("gcloop/20250101T000000Z");
        fs::create_dir_all(&old_unit).unwrap();
        fs::write(old_unit.join("old.bin"), b"payload").unwrap();
        let settings = test_settings(&trash, &tmp.0.join("manifests"));
        let now = stamp_time("20250201T000000Z").unwrap();
        let dry = run(&settings, false, now, &tmp.0, &Opts::default(), Some((BTreeSet::new(), true)));
        assert_eq!(dry.errors, 0, "{:#?}", dry.lines);
        let bound = bind_manifest(dry.manifest.as_deref().unwrap());
        let applied = run(&settings, true, now, &tmp.0, &bound, Some((BTreeSet::new(), true)));
        assert_eq!(applied.errors, 0, "{:#?}", applied.lines);
        assert!(!old_unit.exists());
        let rows: Vec<Value> = fs::read_to_string(applied.manifest.as_deref().unwrap())
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let intent_idx = rows
            .iter()
            .position(|r| r["kind"] == "entry" && r["verdict"] == "delete_intent" && r["path"] == "gcloop/20250101T000000Z");
        let deleted_idx = rows
            .iter()
            .position(|r| r["kind"] == "entry" && r["verdict"] == "deleted" && r["path"] == "gcloop/20250101T000000Z");
        assert!(intent_idx.is_some(), "apply manifest MUST record a pre-delete delete_intent row: {rows:#?}");
        assert!(deleted_idx.is_some(), "apply manifest MUST record a post-delete deleted row: {rows:#?}");
        assert!(
            intent_idx.unwrap() < deleted_idx.unwrap(),
            "delete_intent row must precede deleted row in manifest: {rows:#?}"
        );

        // Part B2: pre-delete durability fail-closed!
        // On /dev/null, write() and flush() SUCCEED, while sync_data() (fdatasync) FAILS with EINVAL on Linux:
        // apply_unit MUST fail closed BEFORE calling delete() so ZERO files are unlinked!
        let trash_sync = tmp.0.join("trash-sync-fail");
        let sync_unit = trash_sync.join("20250101T000000Z");
        fs::create_dir_all(&sync_unit).unwrap();
        fs::write(sync_unit.join("precious.bin"), b"must-survive-fsync-fail").unwrap();
        let (sync_units, _) = scan(&trash_sync).unwrap();
        let u_sync = sync_units.iter().find(|x| x.rel == "20250101T000000Z").unwrap().clone();
        #[cfg(target_os = "linux")]
        {
            let devnull = OpenOptions::new().write(true).open("/dev/null").unwrap();
            let mut m_null = Some(Manifest { file: devnull, hash: fleetd_infra::crypto::Sha256Running::new() });
            let mut rep_null = Report::default();
            let res_null = apply_unit(&mut m_null, &mut rep_null, &u_sync, trash_sync.to_str().unwrap(), &[], (4096, 2), None);
            assert!(res_null.is_none(), "sync_data failure on /dev/null must abort BEFORE delete()");
            assert!(rep_null.errors > 0 && m_null.is_none(), "failed durable intent must record error and close manifest");
            assert_eq!(
                fs::read(sync_unit.join("precious.bin")).unwrap(),
                b"must-survive-fsync-fail",
                "failed pre-delete sync_data MUST leave every file untouched"
            );
        }
        // Read-only fd (EBADF on write) AND None manifest must also abort before delete().
        let ro_path = tmp.0.join("ro-intent.jsonl");
        fs::write(&ro_path, b"").unwrap();
        let mut m_ro = Some(Manifest { file: fs::File::open(&ro_path).unwrap(), hash: fleetd_infra::crypto::Sha256Running::new() });
        let mut rep_ro = Report::default();
        assert!(apply_unit(&mut m_ro, &mut rep_ro, &u_sync, trash_sync.to_str().unwrap(), &[], (4096, 2), None).is_none());
        assert!(rep_ro.errors > 0 && sync_unit.join("precious.bin").exists());
        let mut m_none: Option<Manifest> = None;
        let mut rep_none = Report::default();
        assert!(apply_unit(&mut m_none, &mut rep_none, &u_sync, trash_sync.to_str().unwrap(), &[], (4096, 2), None).is_none());
        assert!(rep_none.errors > 0 && sync_unit.join("precious.bin").exists());
    }

    #[test]
    fn a_child_changed_after_its_directory_is_listed_survives_a_bound_delete() {
        let tmp = TmpDir::new("ctime-descent");
        let trash = tmp.0.join("trash");
        for stamp in ["20250101T000000Z", "20250102T000000Z"] {
            fs::create_dir_all(trash.join(stamp).join("sub")).unwrap();
            fs::write(trash.join(stamp).join("a.txt"), b"a").unwrap();
            fs::write(trash.join(stamp).join("sub/b.txt"), b"b").unwrap();
        }
        // The bound is the newest ctime the two units carry as built, read from their own nodes rather than the clock.
        let bound = ["20250101T000000Z", "20250102T000000Z"].iter()
            .map(|s| walk(&trash.join(s), |_, st| (st.dev(), st.mnt_id())).unwrap().newest).max().unwrap();
        let ctime_ns = |p: &Path| {
            let m = fs::symlink_metadata(p).unwrap();
            std::os::unix::fs::MetadataExt::ctime(&m) as i128 * 1_000_000_000 + std::os::unix::fs::MetadataExt::ctime_nsec(&m) as i128
        };
        let (units, _) = scan(&trash).unwrap();
        let unit = |rel: &str| units.iter().find(|x| x.rel == rel).unwrap().clone();
        let changed = trash.join("20250101T000000Z/sub/b.txt");
        let (target, sub) = (changed.clone(), trash.join("20250101T000000Z/sub"));
        let res = delete_with_hooks(&unit("20250101T000000Z"), trash.to_str().unwrap(), &[], Some(bound), &mut |p| {
            if p == sub {
                // The edit is stamped past the bound: rewritten until its ctime is later than the bound (the event), so a
                // coarse filesystem clock still on the bound's tick cannot hide it.
                fs::write(&target, b"changed").unwrap();
                while ctime_ns(&target) <= bound { fs::write(&target, b"changed").unwrap(); }
            }
        }, &mut |_, st| (st.dev(), st.mnt_id()));
        assert!(matches!(&res, Err(Why::Refused(w)) if w.contains("changed after the dry pass read it")), "{res:?}");
        assert_eq!(fs::read(&changed).unwrap(), b"changed", "the changed child survives");
        assert!(delete_unchanged(&unit("20250102T000000Z"), trash.to_str().unwrap(), &[], Some(bound)).is_ok());
        assert!(!trash.join("20250102T000000Z").exists(), "an unchanged unit goes whole");
    }
}
