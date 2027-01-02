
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
const LOCK_POLL: Duration = Duration::from_millis(20);
/// The answers that say nothing is wrong with the file's content: it is held, still changing, too large or of a style the
/// writer leaves alone. It stands as it was.
const LEFT_ALONE: [&str; 6] = [
    "the config file changed concurrently",
    "another save of a config file is still running",
    "another program changed it under each of",
    "another program wrote the file at the same instant",
    "exceeds the editor's size limit",
    "mixed newline styles",
];

/// Whether a refusal's words are one of [`LEFT_ALONE`]: a seat's start says it and goes on.
pub fn left_alone(why: &str) -> bool {
    LEFT_ALONE.iter().any(|said| why.contains(said))
}

/// Whether [`left_alone`] is so for now only: another writer was at the file, so the same write may land a moment later.
pub fn passing(why: &str) -> bool {
    LEFT_ALONE[..4].iter().any(|said| why.contains(said))
}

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

/// Where a caller's `~/...` joins home; the copies differ only here.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum TildeJoin {
    /// `Path::join`: a trailing `/` on home gives one slash, and a rest starting with `/` is absolute.
    Path,
    /// `"{home}/{rest}"` as text.
    Slash,
    /// `"{home trimmed of trailing /}/{rest}"`.
    TrimSlash,
}

/// The corners where the `~` expansion copies differ: whether a bare `~` expands, and how home joins.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct TildeRules {
    pub bare: bool,
    pub join: TildeJoin,
}

/// `shlex`/`expand_path` reading: bare `~` expands; `Path::join`.
pub const TILDE_PATH: TildeRules = TildeRules { bare: true, join: TildeJoin::Path };
/// front unit_identity, chat owner_cards: bare `~` expands; `"{home}/{rest}"`.
pub const TILDE_SLASH: TildeRules = TildeRules { bare: true, join: TildeJoin::Slash };
/// console seats_readiness, front claudewrites: bare `~` expands; home trimmed of trailing `/`.
pub const TILDE_TRIM_BARE: TildeRules = TildeRules { bare: true, join: TildeJoin::TrimSlash };
/// seats host, notary witness, seats carry: bare `~` stays; `"{home}/{rest}"`.
pub const TILDE_SLASH_NO_BARE: TildeRules = TildeRules { bare: false, join: TildeJoin::Slash };
/// fab node_drain: bare `~` stays; `Path::join`.
pub const TILDE_PATH_NO_BARE: TildeRules = TildeRules { bare: false, join: TildeJoin::Path };

/// `~/...` against `home`, and `~` when `rules.bare`; anything else (and any `~name`) as written.
pub fn tilde_path(word: &str, home: Option<&Path>, rules: TildeRules) -> PathBuf {
    let Some(home) = home else { return PathBuf::from(word) };
    if word == "~" {
        return if rules.bare { home.to_path_buf() } else { PathBuf::from(word) };
    }
    let Some(rest) = word.strip_prefix("~/") else { return PathBuf::from(word) };
    let text = home.to_string_lossy();
    match rules.join {
        TildeJoin::Path => home.join(rest),
        TildeJoin::Slash => PathBuf::from(format!("{text}/{rest}")),
        TildeJoin::TrimSlash => PathBuf::from(format!("{}/{rest}", text.trim_end_matches('/'))),
    }
}

/// `configwrite.expand_path`: expand a configured path against the bound user's home, not the writer process's home.
pub fn expand_path(word: &str, user_home: Option<&Path>) -> PathBuf {
    let home = user_home
        .map(Path::to_path_buf)
        .or_else(|| std::env::var("HOME").ok().map(PathBuf::from));
    tilde_path(word, home.as_deref(), TILDE_PATH)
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

// writes: fleet's own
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
    let _lock = writer_lock(path, backups_dir)?;
    publish(path, content, expected_revision, backups_dir)
}

/// The exclusive flock every write of `path` holds, beside the backups it makes. It is named for the folder's inode and the
/// file's name, so a home reached through a link and by its own path is one lock.
fn writer_lock(path: &Path, backups_dir: &Path) -> Result<LockGuard, CwError> {
    let dir = open_parent(path)?.metadata().map_err(|err| io_err(&format!("the config file's folder could not be read ({err})")))?;
    let mut key = format!("{}:{}:", dir.dev(), dir.ino()).into_bytes();
    key.extend_from_slice(path.file_name().unwrap_or_default().as_bytes());
    ensure_backups_dir(backups_dir)?;
    let lock = backups_dir.join(format!(".write-{}.lock", &sha256_hex(&key)[..20]));
    LockGuard::exclusive_until(&lock, Instant::now() + LOCK_WAIT, LOCK_POLL).map_err(|err| {
        if err.kind() == io::ErrorKind::TimedOut {
            CwError::new(
                "busy",
                format!("another save of a config file is still running; nothing was written. Press again. {}", lock_holder(&lock)),
            )
        } else {
            io_err(&format!("the writer could not take its lock ({err})"))
        }
    })
}

/// Who holds the flock on `lock`, in words.
fn lock_holder(lock: &Path) -> String {
    let Some(pid) = super::flock_holder(lock) else { return format!("Who holds its lock {} is UNKNOWN.", lock.display()) };
    let name = fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default();
    format!("Its lock {} is held by pid {pid} ({}).", lock.display(), name.trim())
}

/// [`read`], again when another writer put its file in while this one was read: the first look of [`update`] holds no lock.
fn read_settled(path: &Path) -> Result<Read, CwError> {
    for _ in 0..25 {
        match read(path) {
            Err(err) if err.is_conflict() => std::thread::sleep(LOCK_POLL),
            done => return done,
        }
    }
    read(path)
}

/// How often [`update`] reads again after a program that holds no lock of ours wrote the file under it.
const UPDATE_ATTEMPTS: usize = 3;

/// Why [`update`] left the file as it was: it did not read, the caller's own refusal, or the save's.
#[derive(Debug)]
pub enum Unsaved<E> {
    Read(CwError),
    Change(E),
    Write(CwError),
}

impl<E: std::fmt::Display> std::fmt::Display for Unsaved<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Unsaved::Read(why) | Unsaved::Write(why) => write!(f, "{why}"),
            Unsaved::Change(why) => write!(f, "{why}"),
        }
    }
}

/// Make `path` hold what `change` answers for the text on disk; None (it already does) writes nothing. The one read, change
/// and write for a file several programs of fleet's bring to a state at once. A file that needs a change is read again under
/// the writer's lock, so of many starts on one home the first writes and the others find its text: a person's form that
/// changed under him is refused ([`write`]), a start never is. Only a writer outside the lock can still conflict; it is read
/// again, [`UPDATE_ATTEMPTS`] times in all.
pub fn update<E>(
    path: &Path, typ: &str, backups_dir: &Path, mut change: impl FnMut(&Read) -> Result<Option<String>, E>,
) -> Result<Option<Written>, Unsaved<E>> {
    let mut wanted = |got: &Read| change(got).map_err(Unsaved::Change);
    if wanted(&read_settled(path).map_err(Unsaved::Read)?)?.is_none() {
        return Ok(None);
    }
    if !path.is_absolute() {
        return Err(Unsaved::Write(CwError::new("refused", "a full path is required")));
    }
    let _lock = writer_lock(path, backups_dir).map_err(Unsaved::Write)?;
    for _attempt in 0..UPDATE_ATTEMPTS {
        let got = read_settled(path).map_err(Unsaved::Read)?;
        let Some(content) = wanted(&got)? else { return Ok(None) };
        validate(typ, &content).map_err(Unsaved::Write)?;
        match publish(path, &content, &got.revision, backups_dir) {
            Err(err) if err.is_conflict() => continue,
            done => return done.map(Some).map_err(Unsaved::Write),
        }
    }
    Err(Unsaved::Write(CwError::new(
        "conflict",
        format!("another program changed it under each of {UPDATE_ATTEMPTS} writes; it was left as it is"),
    )))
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

// writes: fleet's own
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
    fn many_updates_of_one_file_at_once_all_hold() {
        let dir = Scratch::new();
        let (path, backups) = (dir.0.join("trust.toml"), dir.0.join("backups"));
        let gate = std::sync::Barrier::new(8);
        std::thread::scope(|threads| {
            for n in 0..8 {
                let (path, backups, gate) = (&path, &backups, &gate);
                threads.spawn(move || {
                    gate.wait();
                    let line = format!("seat{n} = true\n");
                    let add = |got: &Read| Ok::<_, String>((!got.content.contains(&line)).then(|| format!("{}{line}", got.content)));
                    // Busy is an honest answer of a slow disk, with nothing written: asked again, as its words say.
                    let save = || loop {
                        match update(path, "toml", backups, add) {
                            Err(why) if passing(&why.to_string()) => continue,
                            saved => break saved.unwrap(),
                        }
                    };
                    assert!(save().is_some());
                    assert!(save().is_none(), "a file that holds it is not written again");
                });
            }
        });
        let text = fs::read_to_string(&path).unwrap();
        assert!((0..8).all(|n| text.contains(&format!("seat{n} = true\n"))), "{text}");
    }

    #[test]
    fn a_held_file_is_busy_and_another_file_does_not_wait_for_it() {
        let dir = Scratch::new();
        let (held, free, backups) = (dir.0.join("held.json"), dir.0.join("free.json"), dir.0.join("backups"));
        let _lock = writer_lock(&held, &backups).unwrap();
        let empty = |_: &Read| Ok::<_, String>(Some("{}\n".to_owned()));
        assert!(update(&free, "json", &backups, empty).unwrap().is_some(), "one lock for both would answer busy");
        let why = update(&held, "json", &backups, empty).unwrap_err().to_string();
        assert!(left_alone(&why) && !held.exists(), "{why}");
    }

    #[test]
    fn an_update_reads_again_past_an_outside_writer_and_gives_up_in_time() {
        let dir = Scratch::new();
        let (path, backups) = (dir.0.join("notes.md"), dir.0.join("backups"));
        for (outside, saved) in [(2, true), (99, false)] {
            fs::write(&path, "0\n").unwrap();
            let mut asked = 0;
            let done = update(&path, "markdown", &backups, |got| {
                asked += 1;
                if asked <= outside {
                    fs::write(&path, format!("outside {asked}\n")).unwrap();
                }
                Ok::<_, String>(Some(format!("{}fleet\n", got.content)))
            });
            let text = fs::read_to_string(&path).unwrap();
            if saved {
                assert!(done.unwrap().is_some());
                assert_eq!(text, "outside 2\nfleet\n", "the outside writer's text stays");
            } else {
                assert!(matches!(&done, Err(Unsaved::Write(why)) if why.is_conflict()), "{done:?}");
                assert_eq!((asked, text.as_str()), (1 + UPDATE_ATTEMPTS, "outside 4\n"));
            }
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

}
