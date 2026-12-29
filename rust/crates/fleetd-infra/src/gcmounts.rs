//! The trash each mount holds: read the mount table, pick where a collected thing moves, and record a trash off the configured one so the reap finds it.
use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// The file in the configured trash that names every per-mount trash.
pub const MOUNT_REGISTRY: &str = ".fleet-mount-trashes";

pub fn create_dir_0700(dir: &Path) -> io::Result<()> { fs::DirBuilder::new().recursive(true).mode(0o700).create(dir) }

/// Whether `path` is `base` or lies below it, by whole components.
pub fn under(path: &str, base: &str) -> bool {
    path == base || path.starts_with(&format!("{}/", base.trim_end_matches('/')))
}

/// Lenient `realpath`: canonicalize the longest existing prefix and append remaining components.
pub fn lenient_realpath(path: &Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(path) { return canon; }
    let normalized = crate::fs::normalize_lexical(path);
    let (mut tail, mut cur) = (Vec::new(), normalized.as_path());
    while let Some(parent) = cur.parent() {
        if let Some(name) = cur.file_name() { tail.push(name.to_os_string()); }
        if let Ok(mut out) = std::fs::canonicalize(parent) {
            for name in tail.iter().rev() { out.push(name); }
            return out;
        }
        cur = parent;
    }
    normalized
}

/// [`lenient_realpath`] as text.
pub fn realpath_text(path: &Path) -> String { lenient_realpath(path).to_string_lossy().into_owned() }

fn unescape_mountinfo(field: &str) -> String {
    let (b, mut out, mut i) = (field.as_bytes(), Vec::new(), 0);
    while i < b.len() {
        if b[i] == b'\\' && i + 4 <= b.len() && b[i + 1..i + 4].iter().all(u8::is_ascii_digit) {
            out.push(u8::from_str_radix(&field[i + 1..i + 4], 8).unwrap_or(b'?'));
            i += 4;
        } else { out.push(b[i]); i += 1; }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `[(mount point, fstype)]` of the mountinfo file at `path`, or None when unreadable or empty.
pub fn mounts_at(path: &Path) -> Option<Vec<(String, String)>> {
    let text = String::from_utf8(crate::fs::read_regular(path).ok()?).ok()?;
    let out: Vec<(String, String)> = text.lines().filter_map(|line| {
        let parts: Vec<&str> = line.split(' ').collect();
        let sep = parts.iter().skip(5).position(|p| *p == "-").map(|i| i + 5)?;
        Some((unescape_mountinfo(parts.get(4)?), parts.get(sep + 1).copied().unwrap_or("").to_owned()))
    }).collect();
    (!out.is_empty()).then_some(out)
}

/// The mount that holds `path`. Of two at one point the later wins: it covers the earlier.
pub fn mount_of(path: &Path, table: &[(String, String)]) -> Option<(String, String)> {
    let real = realpath_text(path);
    table.iter().filter(|(point, _)| under(&real, point)).max_by_key(|(point, _)| point.len()).cloned()
}

fn access_wx(path: &Path) -> bool {
    fs::metadata(path).map(|m| {
        let (uid, mode) = (crate::peer::effective_uid(), m.permissions().mode());
        if uid == 0 { true } else if m.uid() == uid { mode & 0o300 == 0o300 } else { mode & 0o003 == 0o003 }
    }).unwrap_or(false)
}

pub fn trash_base(victim: &Path, configured: &Path, mount_dir: &str, copy_out: &[String], table: &[(String, String)]) -> PathBuf {
    let name = mount_dir.trim();
    if name.is_empty() || name.contains('/') || name == "." || name == ".." || table.is_empty() { return configured.to_path_buf(); }
    let Some(holder) = mount_of(victim.parent().unwrap_or(victim), table) else { return configured.to_path_buf() };
    if copy_out.iter().any(|fs| fs == &holder.1) || mount_of(configured, table).is_some_and(|h| h.0 == holder.0) { return configured.to_path_buf(); }
    let candidate = Path::new(&holder.0).join(name);
    if table.iter().any(|(p, _)| Path::new(p) == candidate) { return configured.to_path_buf(); }
    match fs::symlink_metadata(&candidate) {
        Err(e) if e.kind() == io::ErrorKind::NotFound && access_wx(Path::new(&holder.0)) => candidate,
        Ok(md) if md.is_dir() && md.uid() == crate::peer::effective_uid() && access_wx(&candidate) => candidate,
        _ => configured.to_path_buf(),
    }
}

pub fn register(configured: &Path, base: &Path) -> io::Result<()> {
    create_dir_0700(configured)?;
    let (reg, name) = (configured.join(MOUNT_REGISTRY), base.to_string_lossy().into_owned());
    let existing: BTreeSet<String> = match crate::fs::read_no_follow(&reg, 1 << 20, false) {
        Ok((bytes, _)) => String::from_utf8_lossy(&bytes).lines().map(|l| l.trim().to_owned()).collect(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => BTreeSet::new(),
        Err(e) => return Err(e),
    };
    if existing.contains(&name) { return Ok(()); }
    let mut opts = OpenOptions::new();
    opts.append(true).create(true);
    let mut f = crate::fs::open_no_follow(&reg, &mut opts, true)?;
    if !f.metadata()?.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "mount registry is not a regular file"));
    }
    let line = format!("{name}\n");
    f.write_all(line.as_bytes())
}
