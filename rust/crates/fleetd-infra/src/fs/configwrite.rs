
use super::at::{exchange, fchown, linkat, openat, unlinkat};
use super::{open_child, open_directory, LockGuard};
use crate::crypto::{hex_encode, random_bytes, sha256_hex};
use crate::time::UtcTimestamp;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Read as _, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const MISSING: &str = "missing";
pub const MAX_BYTES: u64 = 1_000_000;
pub const LOCK_WAIT: Duration = Duration::from_secs(10);
const LOCK_POLL: Duration = Duration::from_millis(50);
const LOCK_NAME: &str = ".write.lock";

#[derive(Debug)]
pub struct CwError {
    pub code: &'static str,
    pub message: String,
    /// The new bytes may be public although the write did not finish cleanly.
    pub published: bool,
    /// The backup configwrite made, when it got that far.
    pub backup: Option<PathBuf>,
    /// Files kept under their temporary names when a publication could not be proved.
    pub retained: Vec<PathBuf>,
    /// A raced write was rolled back (the save still reports `conflict`).
    pub rolled_back: bool,
}

impl CwError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            published: false,
            backup: None,
            retained: Vec::new(),
            rolled_back: false,
        }
    }

    pub fn is_conflict(&self) -> bool {
        self.code == "conflict"
    }
}

impl std::fmt::Display for CwError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for CwError {}

/// `configwrite.read`'s answer: `{path, exists, content, revision, newline}`.
#[derive(Debug)]
pub struct Read {
    /// The file read.
    pub path: PathBuf,
    /// Whether the file exists (a missing file reads as empty content and [`MISSING`]).
    pub exists: bool,
    /// The decoded content.
    pub content: String,
    /// The revision a [`write`] must name to replace it.
    pub revision: String,
    /// The file's newline style.
    pub newline: Newline,
}

/// What a successful [`write`] reports: `{ok, path, revision, backup, created}`.
#[derive(Debug)]
pub struct Written {
    /// The file written.
    pub path: PathBuf,
    /// The revision of the bytes now public.
    pub revision: String,
    /// The backup of the displaced bytes, when the file existed.
    pub backup: Option<PathBuf>,
    /// Whether the file was created (it did not exist at the checked revision).
    pub created: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Newline {
    /// No line break at all.
    None,
    /// `\n` only.
    Lf,
    /// `\r\n` only.
    Crlf,
    /// `\r` only.
    Cr,
    /// More than one style present; a file with mixed newlines is read only.
    Mixed,
}

/// `configwrite.expand_path`: expand a configured path against the bound user's home, not the writer process's home.
pub fn expand_path(word: &str, user_home: Option<&Path>) -> PathBuf {
    let home = user_home
        .map(Path::to_path_buf)
        .or_else(|| std::env::var("HOME").ok().map(PathBuf::from));
    match home {
        Some(home) if word == "~" => home,
        Some(home) if word.starts_with("~/") => home.join(&word[2..]),
        _ => PathBuf::from(word),
    }
}

// ---------------------------------------------------------------------------------------------
// The snapshot: one regular leaf, opened without following it
// ---------------------------------------------------------------------------------------------

struct Snapshot {
    data: Vec<u8>,
    dev: u64,
    ino: u64,
    size: u64,
    mtime: i64,
    mtime_nsec: i64,
    /// `stat.S_IMODE(st_mode)`.
    mode: u32,
    uid: u32,
    gid: u32,
    revision: String,
}

impl Snapshot {
    fn same(&self, other: &Snapshot) -> bool {
        self.data == other.data
            && self.dev == other.dev
            && self.ino == other.ino
            && self.size == other.size
            && self.mtime == other.mtime
            && self.mtime_nsec == other.mtime_nsec
            && self.mode == other.mode
            && self.uid == other.uid
            && self.gid == other.gid
    }
}

fn revision_of(md: &fs::Metadata, data: &[u8]) -> String {
    let mtime_ns = i128::from(md.mtime()) * 1_000_000_000 + i128::from(md.mtime_nsec());
    let head = format!(
        "{}:{}:{}:{}:{}:{}:{}:",
        md.dev(),
        md.ino(),
        md.size(),
        mtime_ns,
        md.mode() & 0o7777,
        md.uid(),
        md.gid()
    );
    sha256_hex(&[head.as_bytes(), data].concat())
}

fn snapshot_from(md: &fs::Metadata, data: Vec<u8>) -> Snapshot {
    Snapshot {
        revision: revision_of(md, &data),
        data,
        dev: md.dev(),
        ino: md.ino(),
        size: md.size(),
        mtime: md.mtime(),
        mtime_nsec: md.mtime_nsec(),
        mode: md.mode() & 0o7777,
        uid: md.uid(),
        gid: md.gid(),
    }
}

/// `_snapshot_at(dfd, name)`: `Ok(None)` when there is none.
fn snapshot_at(dfd: &File, name: &OsStr) -> Result<Option<Snapshot>, CwError> {
    let file = match open_child(dfd, name, libc::O_RDONLY | libc::O_NONBLOCK) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) if err.raw_os_error() == Some(libc::ELOOP) => {
            return Err(CwError::new(
                "not-regular",
                "the config entry is not a regular file",
            ))
        }
        Err(_) => {
            return Err(CwError::new(
                "open",
                "the config file could not be opened safely",
            ))
        }
    };
    let opened = file
        .metadata()
        .map_err(|_| CwError::new("open", "the config file could not be inspected"))?;
    if !opened.is_file() {
        return Err(CwError::new(
            "not-regular",
            "the config entry is not a regular file",
        ));
    }
    let mut data = Vec::new();
    let mut limited = (&file).take(MAX_BYTES + 1);
    limited
        .read_to_end(&mut data)
        .map_err(|_| CwError::new("io", "the config file could not be read"))?;
    if data.len() as u64 > MAX_BYTES {
        return Err(CwError::new(
            "too-large",
            "the config file exceeds the editor's size limit",
        ));
    }
    let after = file
        .metadata()
        .map_err(|_| CwError::new("io", "the config file could not be inspected"))?;
    if (
        opened.size(),
        opened.mtime(),
        opened.mtime_nsec(),
        opened.ctime(),
        opened.ctime_nsec(),
    ) != (
        after.size(),
        after.mtime(),
        after.mtime_nsec(),
        after.ctime(),
        after.ctime_nsec(),
    ) {
        return Err(CwError::new(
            "conflict",
            "the config file changed concurrently",
        ));
    }
    Ok(Some(snapshot_from(&after, data)))
}

/// `_open_parent(path)`: the parent held open without following it; a missing parent is `parent`.
fn open_parent(path: &Path) -> Result<File, CwError> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    open_directory(parent).map_err(|err| {
        let message = if err.kind() == io::ErrorKind::NotFound {
            "the config file's folder does not exist"
        } else {
            "the config file's folder could not be opened safely"
        };
        CwError::new("parent", format!("{message} ({err})"))
    })
}


/// The file's encoding tag: `utf-8` or `utf-8-sig` (a leading BOM).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Encoding {
    Utf8,
    Utf8Sig,
}

fn decode(data: &[u8]) -> Result<(String, Encoding), CwError> {
    let (encoding, body) = if data.starts_with(b"\xef\xbb\xbf") {
        (Encoding::Utf8Sig, &data[3..])
    } else {
        (Encoding::Utf8, data)
    };
    let text = std::str::from_utf8(body)
        .map_err(|_| CwError::new("encoding", "the config file is not valid UTF-8"))?;
    Ok((text.to_owned(), encoding))
}

fn newline_style(content: &str) -> Newline {
    let crlf = content.matches("\r\n").count();
    let rest = content.replace("\r\n", "");
    let (lf, cr) = (rest.matches('\n').count(), rest.matches('\r').count());
    if [crlf, lf, cr].into_iter().filter(|n| *n > 0).count() > 1 {
        Newline::Mixed
    } else if crlf > 0 {
        Newline::Crlf
    } else if lf > 0 {
        Newline::Lf
    } else if cr > 0 {
        Newline::Cr
    } else {
        Newline::None
    }
}

fn encode(content: &str, encoding: Encoding, newline: Newline) -> Result<Vec<u8>, CwError> {
    if newline == Newline::Mixed {
        return Err(CwError::new(
            "newline",
            "a file with mixed newline styles is read only",
        ));
    }
    let mut text = content.replace("\r\n", "\n").replace('\r', "\n");
    match newline {
        Newline::Crlf => text = text.replace('\n', "\r\n"),
        Newline::Cr => text = text.replace('\n', "\r"),
        _ => {}
    }
    let mut out = Vec::new();
    if encoding == Encoding::Utf8Sig {
        out.extend_from_slice(b"\xef\xbb\xbf");
    }
    out.extend_from_slice(text.as_bytes());
    Ok(out)
}

fn validate(typ: &str, content: &str) -> Result<(), CwError> {
    match typ {
        "json" => serde_json::from_str::<serde_json::Value>(content)
            .map(|_| ())
            .map_err(|err| {
                CwError::new(
                    "validation",
                    format!(
                        "invalid JSON at line {} column {}; nothing was written",
                        err.line(),
                        err.column()
                    ),
                )
            })?,
        "toml" => toml::from_str::<toml::Table>(content)
            .map(|_| ())
            .map_err(|err| {
                CwError::new(
                    "validation",
                    format!("invalid TOML ({err}); nothing was written"),
                )
            })?,
        _ => {}
    }
    Ok(())
}


fn remove_quiet(dir: &File, name: &OsStr) -> bool {
    match unlinkat(dir, name) {
        Ok(()) => true,
        Err(err) if err.kind() == io::ErrorKind::NotFound => true,
        Err(_) => false,
    }
}

fn io_err(context: &str) -> CwError {
    CwError::new("io", format!("{context}; nothing was written"))
}

fn ensure_backups_dir(backups_dir: &Path) -> Result<(), CwError> {
    let existed = backups_dir.exists();
    fs::create_dir_all(backups_dir)
        .map_err(|err| io_err(&format!("the backups folder cannot be made ({err})")))?;
    if !existed {
        let _ = fs::set_permissions(backups_dir, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

fn backup_stamp(now: UtcTimestamp) -> String {
    let compact: String = now
        .format_utc_seconds()
        .chars()
        .filter(|c| c.is_ascii_digit() || *c == 'T')
        .collect();
    format!("{}-{:09}", compact, now.unix_parts().1)
}

fn backup(
    backups_dir: &Path,
    path: &Path,
    snap: &Snapshot,
    encoding: Encoding,
    newline: Newline,
) -> Result<PathBuf, CwError> {
    ensure_backups_dir(backups_dir)?;
    let dir = open_directory(backups_dir).map_err(|err| {
        io_err(&format!(
            "the backups folder could not be opened safely ({err})"
        ))
    })?;
    let now = UtcTimestamp::now().ok_or_else(|| io_err("the clock did not answer"))?;
    let tag = sha256_hex(path.as_os_str().as_bytes());
    let name = format!("{}__{}", backup_stamp(now), &tag[..20]);
    let orig = path
        .to_str()
        .ok_or_else(|| io_err("the config path is not UTF-8, so no backup can name it"))?;
    let meta = serde_json::json!({
        "orig": orig,
        "at": now.as_unix_f64(),
        "encoding": match encoding { Encoding::Utf8 => "utf-8", Encoding::Utf8Sig => "utf-8-sig" },
        "newline": match newline {
            Newline::None => "none",
            Newline::Lf => "lf",
            Newline::Crlf => "crlf",
            Newline::Cr => "cr",
            Newline::Mixed => "mixed",
        },
    })
    .to_string()
    .into_bytes();
    for (leaf, data) in [
        (name.clone(), snap.data.as_slice()),
        (format!("{name}.orig"), meta.as_slice()),
    ] {
        let leaf_os = OsStr::new(&leaf);
        let mut file = openat(
            &dir,
            leaf_os,
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
            0o600,
        )
        .map_err(|err| io_err(&format!("the backup could not be written ({err})")))?;
        file.write_all(data)
            .and_then(|()| file.sync_all())
            .map_err(|err| io_err(&format!("the backup could not be written ({err})")))?;
    }
    dir.sync_all()
        .map_err(|err| io_err(&format!("the backup's folder could not be synced ({err})")))?;
    Ok(backups_dir.join(name))
}

// ---------------------------------------------------------------------------------------------
// read / write
// ---------------------------------------------------------------------------------------------

/// `configwrite.read(path)`: `{path, exists, content, revision, newline}` or a coded error.
pub fn read(path: &Path) -> Result<Read, CwError> {
    let Some(name) = path.file_name() else {
        return Err(CwError::new("refused", "the config path names no file"));
    };
    let dfd = open_parent(path)?;
    let snap = snapshot_at(&dfd, name)?;
    let Some(snap) = snap else {
        return Ok(Read {
            path: path.to_path_buf(),
            exists: false,
            content: String::new(),
            revision: MISSING.to_owned(),
            newline: Newline::None,
        });
    };
    let (content, _encoding) = decode(&snap.data)?;
    let newline = newline_style(&content);
    Ok(Read {
        path: path.to_path_buf(),
        exists: true,
        content,
        revision: snap.revision,
        newline,
    })
}

/// Read-only stat-cached variant of [`read`] backed by [`crate::filecache::read_bounded`].
/// Serves unchanged settled regular files with zero disk reads (`revision` is empty; writers that
/// save back must call [`read`]). Missing, symlinked, oversized, or unreadable paths preserve
/// [`read`]'s exact coded errors.
pub fn read_cached(path: &Path) -> Result<Read, CwError> {
    if path.file_name().is_none() {
        return read(path);
    }
    let _ = open_parent(path)?;
    match crate::filecache::read_bounded(path, MAX_BYTES) {
        Ok(bytes) => {
            let (content, _encoding) = decode(&bytes)?;
            let newline = newline_style(&content);
            Ok(Read {
                path: path.to_path_buf(),
                exists: true,
                content,
                revision: String::new(),
                newline,
            })
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Read {
            path: path.to_path_buf(),
            exists: false,
            content: String::new(),
            revision: MISSING.to_owned(),
            newline: Newline::None,
        }),
        Err(_) => read(path),
    }
}

/// `configwrite.write(path, content, expected_revision, typ, backups_dir)`: save `content` over `path` only if it is still at `expected_revision`, under the writer's lock.
pub fn write(
    path: &Path,
    content: &str,
    expected_revision: &str,
    typ: &str,
    backups_dir: &Path,
) -> Result<Written, CwError> {
    if !path.is_absolute() || expected_revision.is_empty() {
        return Err(CwError::new(
            "refused",
            "a full path and the revision it was opened at are required",
        ));
    }
    validate(typ, content)?;
    ensure_backups_dir(backups_dir)?;
    let lock_path = backups_dir.join(LOCK_NAME);
    let deadline = Instant::now() + LOCK_WAIT;
    let _lock = LockGuard::exclusive_until(&lock_path, deadline, LOCK_POLL).map_err(|err| {
        if err.kind() == io::ErrorKind::TimedOut {
            CwError::new(
                "busy",
                "another save of a config file is still running; nothing was written. Press again.",
            )
        } else {
            io_err(&format!("the writer could not take its lock ({err})"))
        }
    })?;
    publish(path, content, expected_revision, backups_dir)
}

fn publish(
    path: &Path,
    content: &str,
    expected_revision: &str,
    backups_dir: &Path,
) -> Result<Written, CwError> {
    let Some(name) = path.file_name() else {
        return Err(CwError::new("refused", "the config path names no file"));
    };
    let name = name.to_os_string();
    let dfd = open_parent(path)?;
    let tmp = staging_name()?;
    let current = snapshot_at(&dfd, &name)?;
    let current_rev = current
        .as_ref()
        .map(|s| s.revision.as_str())
        .unwrap_or(MISSING);
    if current_rev != expected_revision {
        return Err(CwError::new(
            "conflict",
            "it changed since this form opened; reload it and make the change again. Nothing was saved.",
        ));
    }
    let (was_encoding, was_newline) = match &current {
        Some(snap) => {
            let (text, encoding) = decode(&snap.data)?;
            (encoding, newline_style(&text))
        }
        None => (Encoding::Utf8, Newline::Lf),
    };
    let data = encode(content, was_encoding, was_newline)?;
    if data.len() as u64 > MAX_BYTES {
        return Err(CwError::new(
            "too-large",
            "the content exceeds the editor's size limit",
        ));
    }
    let backup_path = match &current {
        Some(snap) => Some(backup(backups_dir, path, snap, was_encoding, was_newline)?),
        None => None,
    };
    stage_and_publish(dfd, path, tmp, current, data, backup_path)?.synced
}

fn staging_name() -> Result<std::ffi::OsString, CwError> {
    let nonce = random_bytes::<8>().map_err(|err| io_err(&format!("no staging name ({err})")))?;
    Ok(format!(".fleet-config-{}-{}", std::process::id(), hex_encode(&nonce)).into())
}

/// The staged identity is known even when the directory sync or cleanup subsequently fails.
#[derive(Debug)]
pub struct Publication {
    /// Device and inode from the staged descriptor, never a read-back of the destination.
    pub inode: (u64, u64),
    /// The durable write receipt or the error after the exchange.
    pub synced: Result<Written, CwError>,
}

/// Replace existing state bytes under an already pinned, readable directory. Only the final
/// component of `path` is used for IO. The caller owns the transaction and its original bytes;
/// unlike an editor save there is no encoding conversion, backup file or create-if-missing.
pub fn replace_bytes_at(
    dfd: File, path: &Path, inode: (u64, u64), mode: u32, original: &[u8], data: &[u8],
) -> Result<Publication, CwError> {
    let name = path.file_name().ok_or_else(|| CwError::new("refused", "missing state file name"))?;
    let current = snapshot_at(&dfd, name)?
        .filter(|s| (s.dev, s.ino) == inode && s.mode == mode && s.data == original)
        .ok_or_else(|| CwError::new("conflict", "state changed before exchange"))?;
    if data.len() as u64 > MAX_BYTES {
        return Err(CwError::new("too-large", "replacement exceeds the verifiable size limit"));
    }
    stage_and_publish(dfd, path, staging_name()?, Some(current), data.to_vec(), None)
}

fn stage_and_publish(
    dfd: File, path: &Path, tmp: std::ffi::OsString, current: Option<Snapshot>, data: Vec<u8>, backup_path: Option<PathBuf>,
) -> Result<Publication, CwError> {
    let name = path.file_name().ok_or_else(|| CwError::new("refused", "missing file name"))?.to_os_string();
    let stage_err = |message: &str| -> CwError {
        let mut err = CwError::new("stage", format!("{message}; nothing was written"));
        err.backup = backup_path.clone();
        err
    };
    let mode = current.as_ref().map(|s| s.mode).unwrap_or(0o600);
    let mut file = match openat(
        &dfd,
        &tmp,
        libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
        mode,
    ) {
        Ok(file) => file,
        Err(_) => return Err(stage_err("the new content could not be staged")),
    };
    let staged_md = (|| -> io::Result<fs::Metadata> {
        if let Some(snap) = &current {
            fchown(&file, snap.uid, snap.gid)?;
        }
        file.set_permissions(fs::Permissions::from_mode(mode))?;
        file.write_all(&data)?;
        file.sync_all()?;
        file.metadata()
    })();
    let staged_md = match staged_md {
        Ok(md) => md,
        Err(_) => {
            drop(file);
            remove_quiet(&dfd, &tmp);
            return Err(stage_err("the new content could not be staged"));
        }
    };
    drop(file);
    let staged = snapshot_from(&staged_md, data);
    if current.is_none() {
        match linkat(&dfd, &tmp, &dfd, &name) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                remove_quiet(&dfd, &tmp);
                return Err(CwError::new(
                    "conflict",
                    "the file appeared since this form opened; reload it. Nothing was saved.",
                ));
            }
            Err(_) => {
                remove_quiet(&dfd, &tmp);
                return Err(CwError::new(
                    "atomic",
                    "the new file could not be created atomically; nothing was written",
                ));
            }
        }
    } else {
        if exchange(&dfd, &tmp, &name).is_err() {
            remove_quiet(&dfd, &tmp);
            let mut err = CwError::new(
                "atomic",
                "the atomic exchange is not available here; nothing was written",
            );
            err.backup = backup_path.clone();
            return Err(err);
        }
        let displaced = snapshot_at(&dfd, &tmp).ok().flatten();
        let raced = current
            .as_ref()
            .is_some_and(|c| displaced.as_ref().is_none_or(|d| !d.same(c)));
        if raced {
            return Err(recover(
                &dfd,
                &tmp,
                &name,
                path,
                &staged,
                displaced.as_ref(),
                backup_path,
            ));
        }
    }
    // The new bytes are public; now the folder's durability and the staged name's cleanup.
    let durability = |err: io::Error| -> CwError {
        let mut e = CwError::new(
            "durability",
            format!(
                "the new content is public, but its folder's durability or cleanup was not confirmed ({err})"
            ),
        );
        e.published = true;
        e.backup = backup_path.clone();
        e
    };
    let synced = dfd.sync_all()
        .and_then(|()| unlinkat(&dfd, &tmp))
        .and_then(|()| dfd.sync_all())
        .map_err(durability)
        .map(|()| Written {
            path: path.to_path_buf(),
            revision: staged.revision,
            backup: backup_path,
            created: current.is_none(),
        });
    Ok(Publication { inode: (staged.dev, staged.ino), synced })
}

fn recover(
    dfd: &File,
    tmp: &OsStr,
    name: &OsStr,
    path: &Path,
    staged: &Snapshot,
    displaced: Option<&Snapshot>,
    backup_path: Option<PathBuf>,
) -> CwError {
    let kept = path
        .parent()
        .map(|p| p.join(tmp))
        .unwrap_or_else(|| PathBuf::from(tmp));
    let rollback = |backup_path: Option<PathBuf>| -> CwError {
        let mut err = CwError::new(
            "publication-conflict",
            format!(
                "another program wrote the file at the same instant; which version is public is UNKNOWN, and the other one is kept at {}. Look before pressing again.",
                kept.display()
            ),
        );
        err.published = true;
        err.backup = backup_path;
        err.retained = vec![kept.clone()];
        err
    };
    let proved = (|| -> bool {
        let Some(displaced) = displaced else {
            return false;
        };
        let Ok(Some(live)) = snapshot_at(dfd, name) else {
            return false;
        };
        let Ok(Some(held)) = snapshot_at(dfd, tmp) else {
            return false;
        };
        live.same(staged) && held.same(displaced) && exchange(dfd, tmp, name).is_ok()
    })();
    if !proved {
        return rollback(backup_path);
    }
    let back = snapshot_at(dfd, tmp).ok().flatten();
    if !back.as_ref().is_some_and(|back| back.same(staged)) || dfd.sync_all().is_err() {
        return rollback(backup_path);
    }
    remove_quiet(dfd, tmp);
    let mut err = CwError::new(
        "conflict",
        "it changed since this form opened; reload it and make the change again. Nothing was saved.",
    );
    err.backup = backup_path;
    err.rolled_back = true;
    err
}

#[cfg(test)]
mod hardening_tests {
    use super::*;
    use std::fs::OpenOptions;
    use std::time::SystemTime;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("g5cw-hard-{}-{seq}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn exchange_puts_back_a_writer_that_won_after_the_snapshot() {
        let dir = Scratch::new();
        let path = dir.0.join("state.json");
        fs::write(&path, b"[1]\n").unwrap();
        let dfd = open_parent(&path).unwrap();
        let current = snapshot_at(&dfd, path.file_name().unwrap()).unwrap().unwrap();
        let other = dir.0.join("other");
        fs::write(&other, b"[2]\n").unwrap();
        let other_ino = fs::metadata(&other).unwrap().ino();
        fs::rename(other, &path).unwrap();
        let failure = stage_and_publish(dfd, &path, staging_name().unwrap(), Some(current), b"[3]\n".to_vec(), None).unwrap_err();
        assert!(failure.rolled_back && !failure.published, "{failure:?}");
        assert_eq!(fs::metadata(&path).unwrap().ino(), other_ino);
        assert_eq!(fs::read(&path).unwrap(), b"[2]\n");
        assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 1);
    }

    #[test]
    fn read_handles_far_future_mtime_without_i64_overflow() {
        let dir = Scratch::new();
        let path = dir.0.join("cfg.json");
        fs::write(&path, "{}\n").unwrap();
        let far_future = SystemTime::UNIX_EPOCH + Duration::from_secs(10_000_000_000);
        OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(far_future)
            .unwrap();
        let got = read(&path).expect("far-future mtime must not overflow i64");
        assert!(got.exists);
        assert_eq!(got.content, "{}\n");
        assert!(!got.revision.is_empty());
    }

    #[test]
    fn read_cached_matches_read_skips_warm_bytes_and_invalidates_on_edit() {
        let dir = Scratch::new();
        let path = dir.0.join("guide.md");
        let payload = format!("# guide\n{}", "line of rules\n".repeat(4096));
        fs::write(&path, &payload).unwrap();
        let _clk = crate::time::advance_test_clock(Duration::from_secs(5));

        let cold = read_cached(&path).expect("cold read_cached");
        let direct = read(&path).expect("direct read");
        assert!(cold.exists);
        assert_eq!(cold.content, direct.content);
        assert_eq!(cold.newline, direct.newline);

        #[cfg(target_os = "linux")]
        let rchar_now = || -> u64 {
            fs::read_to_string("/proc/thread-self/io")
                .expect("read /proc/thread-self/io")
                .lines()
                .find_map(|l| l.strip_prefix("rchar:")?.trim().parse::<u64>().ok())
                .expect("rchar")
        };
        #[cfg(target_os = "linux")]
        let before = rchar_now();
        for _ in 0..8 {
            let warm = read_cached(&path).expect("warm read_cached");
            assert_eq!(warm.content, payload);
        }
        #[cfg(target_os = "linux")]
        {
            let delta = rchar_now().saturating_sub(before);
            assert!(delta < 4096, "8 warm read_cached calls should read ~0 bytes, moved {delta}");
        }

        let updated = "# updated\r\nsecond\r\n";
        fs::write(&path, updated).unwrap();
        let after = read_cached(&path).expect("post-edit read_cached");
        assert_eq!(after.content, updated);
        assert_eq!(after.newline, Newline::Crlf);

        let absent = read_cached(&dir.0.join("missing.md")).expect("missing read_cached");
        assert!(!absent.exists);
        assert_eq!(absent.revision, MISSING);
    }
}
