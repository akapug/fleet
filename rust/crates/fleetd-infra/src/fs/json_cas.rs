//! One-member JSON compare-and-swap for an existing record and its stable lock.
//!
//! All writers must use the same pre-provisioned lock and leave its inode and the
//! directory tree in place. This is not a fence against arbitrary writers. The
//! version is a SHA-256 of the exact bytes, not a generation or an ABA detector.

use super::{
    open_lock_file_with_create, open_parent_dir, replace_atomic, wait_lock, ReplaceError,
    ReplaceOptions,
};
use crate::{crypto::sha256, json::decode_strict};
use serde::de::{DeserializeOwned, IgnoredAny};
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fmt;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub type Version = [u8; 32];

pub struct Snapshot {
    bytes: Vec<u8>,
    version: Version,
}

impl Snapshot {
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn version(&self) -> Version {
        self.version
    }
}

#[derive(Clone, Copy, Debug)]
pub struct CasOptions {
    /// Monotonic lock deadline; an expired deadline allows one immediate try.
    pub deadline: Instant,
    pub poll: Duration,
    pub replace: ReplaceOptions,
}

#[derive(Debug)]
pub enum CasError {
    /// A valid object is present, but its bytes do not match the expected version.
    Conflict { observed: Version },
    /// Validation, locking, reading or publication failed before rename.
    NotPublished(io::Error),
    /// Rename happened; the new version was made visible, but parent sync failed.
    PublishedButNotSynced { version: Version, source: io::Error },
}

impl fmt::Display for CasError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Conflict { .. } => f.write_str("JSON record version changed"),
            Self::NotPublished(err) => write!(f, "JSON record not published: {err}"),
            Self::PublishedButNotSynced { source, .. } => {
                write!(
                    f,
                    "JSON record published but directory sync failed: {source}"
                )
            }
        }
    }
}

impl std::error::Error for CasError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Conflict { .. } => None,
            Self::NotPublished(err) | Self::PublishedButNotSynced { source: err, .. } => Some(err),
        }
    }
}

#[derive(Debug)]
pub struct JsonObjectFile {
    parent: PathBuf,
    record: PathBuf,
    lock: PathBuf,
    max_bytes: usize,
}

impl JsonObjectFile {
    /// Bind an existing record by absolute path to a separate, existing sibling
    /// lock name. Neither file (nor the parent directory) is initialized here.
    pub fn new(path: &Path, lock_name: &OsStr, max_bytes: usize) -> io::Result<Self> {
        if !path.is_absolute() {
            return Err(invalid_input("JSON record path must be absolute"));
        }
        let Some(record_name) = path.file_name() else {
            return Err(invalid_input("record must have a file name"));
        };
        if Path::new(lock_name).file_name() != Some(lock_name) || record_name == lock_name {
            return Err(invalid_input("lock must be a separate sibling file name"));
        }
        if max_bytes == 0 {
            return Err(invalid_input("invalid JSON record byte limit"));
        }
        let parent = path
            .parent()
            .ok_or_else(|| invalid_input("record has no parent"))?;
        Ok(Self {
            parent: parent.to_owned(),
            record: parent.join(record_name),
            lock: parent.join(lock_name),
            max_bytes,
        })
    }

    /// Read one bounded, strict JSON object and its content version. A concurrent
    /// cooperative rename yields a coherent old or new snapshot, not a reservation.
    pub fn snapshot(&self) -> io::Result<Snapshot> {
        let _directory = open_parent_dir(&self.parent)?;
        self.read_record()
    }

    /// Set one top-level member to a complete JSON value. Other member values
    /// retain their exact JSON (including number spelling); outer formatting and
    /// member order are not preserved. To retry after a sync failure, first read
    /// the file and reconcile the visible version, rather than assuming no write.
    pub fn replace_member(
        &self,
        expected: Version,
        name: &str,
        value: &[u8],
        options: CasOptions,
    ) -> Result<Version, CasError> {
        self.replace_member_with(expected, name, value, options, replace_atomic)
    }

    fn read_record(&self) -> io::Result<Snapshot> {
        require_unaliased_file(&fs::symlink_metadata(&self.record)?)?;
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&self.record)?;
        require_unaliased_file(&file.metadata()?)?;
        let mut bytes = Vec::new();
        file.take(
            u64::try_from(self.max_bytes)
                .unwrap_or(u64::MAX)
                .saturating_add(1),
        )
        .read_to_end(&mut bytes)?;
        if bytes.len() > self.max_bytes {
            return Err(invalid_data("JSON record exceeds its byte limit"));
        }
        if !decode_strict(&bytes).map_err(invalid_data)?.is_object() {
            return Err(invalid_data("JSON record must be an object"));
        }
        let version = sha256(&[&bytes]);
        Ok(Snapshot { bytes, version })
    }

    fn replace_member_with(
        &self,
        expected: Version,
        name: &str,
        value: &[u8],
        options: CasOptions,
        publish: impl FnOnce(&Path, &[u8], ReplaceOptions) -> Result<(), ReplaceError>,
    ) -> Result<Version, CasError> {
        use CasError::NotPublished;
        if name.len() > self.max_bytes || value.len() > self.max_bytes {
            return Err(NotPublished(invalid_input(
                "JSON edit exceeds its byte limit",
            )));
        }
        let _directory = open_parent_dir(&self.parent).map_err(NotPublished)?;
        let _lock = wait_lock(
            &self.lock,
            open_existing_lock,
            options.deadline,
            options.poll,
        )
        .map_err(NotPublished)?;
        let current = self.read_record().map_err(NotPublished)?;
        if current.version != expected {
            return Err(CasError::Conflict {
                observed: current.version,
            });
        }
        decode_strict(value).map_err(|err| NotPublished(invalid_data(err)))?;
        // read_record already validated the exact current bytes. Index them, not
        // its decoded tree: unedited values must never round-trip through f64.
        let mut members = index_member_values(&current).map_err(NotPublished)?;
        members.insert(name.to_owned(), value.trim_ascii());
        let bytes = encode_member_values(members, self.max_bytes).map_err(NotPublished)?;
        let version = sha256(&[&bytes]);
        match publish(&self.record, &bytes, options.replace) {
            Ok(()) => Ok(version),
            Err(ReplaceError::NotPublished(err)) => Err(NotPublished(err)),
            Err(ReplaceError::PublishedButNotSynced(source)) => {
                Err(CasError::PublishedButNotSynced { version, source })
            }
        }
    }
}

/// Locate only the top-level values of a strictly validated object. Use the
/// existing JSON parser's offsets for keys and values, not a second lexer.
fn index_member_values(snapshot: &Snapshot) -> io::Result<BTreeMap<String, &[u8]>> {
    let mut rest = after_separator(&snapshot.bytes, b"{")?;
    let mut members = BTreeMap::new();
    if rest == b"}" {
        return Ok(members);
    }
    loop {
        let (key, _, after_key) = take_parsed::<String>(rest)?;
        let (IgnoredAny, value, after_value) =
            take_parsed::<IgnoredAny>(after_separator(after_key, b":")?)?;
        if members.insert(key, value).is_some() {
            return Err(invalid_data("duplicate member in validated object"));
        }
        if after_value.trim_ascii() == b"}" {
            return Ok(members);
        }
        rest = after_separator(after_value, b",")?;
    }
}

fn after_separator<'a>(input: &'a [u8], separator: &[u8]) -> io::Result<&'a [u8]> {
    input
        .trim_ascii()
        .strip_prefix(separator)
        .map(<[u8]>::trim_ascii_start)
        .ok_or_else(|| invalid_data("could not index validated JSON object"))
}

fn take_parsed<T: DeserializeOwned>(input: &[u8]) -> io::Result<(T, &[u8], &[u8])> {
    let mut stream = serde_json::Deserializer::from_slice(input).into_iter::<T>();
    let parsed = stream
        .next()
        .ok_or_else(|| invalid_data("missing member in validated JSON object"))?
        .map_err(invalid_data)?;
    let (value, rest) = input.split_at(stream.byte_offset());
    Ok((parsed, value, rest))
}

fn encode_member_values(members: BTreeMap<String, &[u8]>, limit: usize) -> io::Result<Vec<u8>> {
    let mut out = BoundedJson {
        bytes: Vec::new(),
        limit,
    };
    out.write_all(b"{")?;
    for (i, (name, raw)) in members.into_iter().enumerate() {
        if i != 0 {
            out.write_all(b",")?;
        }
        serde_json::to_writer(&mut out, &name).map_err(invalid_data)?;
        out.write_all(b":")?;
        out.write_all(raw)?;
    }
    out.write_all(b"}")?;
    Ok(out.bytes)
}

struct BoundedJson {
    bytes: Vec<u8>,
    limit: usize,
}

impl Write for BoundedJson {
    fn write(&mut self, more: &[u8]) -> io::Result<usize> {
        if more.len() > self.limit - self.bytes.len() {
            return Err(invalid_data("rewritten JSON exceeds its byte limit"));
        }
        self.bytes.extend_from_slice(more);
        Ok(more.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn open_existing_lock(path: &Path) -> io::Result<File> {
    require_unaliased_file(&fs::symlink_metadata(path)?)?;
    let file = open_lock_file_with_create(path, false)?;
    require_unaliased_file(&file.metadata()?)?;
    Ok(file)
}

fn require_unaliased_file(meta: &Metadata) -> io::Result<()> {
    // A reader can have opened the old inode just before a cooperative rename.
    // Zero links are safe on that descriptor; a lock still has its own inode check.
    if !meta.is_file() || meta.nlink() > 1 {
        return Err(invalid_input(
            "JSON record and lock must be unaliased regular files",
        ));
    }
    Ok(())
}

fn invalid_input(msg: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg)
}

fn invalid_data(err: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, err)
}

#[cfg(test)]
mod tests;
