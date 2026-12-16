//! The owner's away flag, `<chat dir>/owner-away`: its one writer and its one reader, for every crate that touches it
//! (the hooks' prompt posture lane, the console's away card, `fleet away|back` on owner.run). Gen3: fleetd/ownerposture.py
//! declare, lift and _private_parent; fleetd/hooks/away.py MARKER_NAME, state and declared_by; fleetd/hooks/ownernotice.py
//! _split_declarer.
//!
//! THE FORMAT IS GEN3'S, ONE LINE: `declared by <who> (<via>)\n`, where `via` is the owner's door (`web`,
//! `owner-prompt:<seat>`) or a seat's provenance (`key`, `underived`). Every writer gen3 and gen5 ever had wrote that
//! line, so it is the only format on disk. The flag's PRESENCE is the posture (an lstat): a flag whose line does not read
//! is still AWAY with no declarer named, never unread (12-07: the prompt lane decoded the flag as JSON, so every prompt on
//! the live front said "owner-away did not decode").
//!
//! PUBLISHED COMPLETE OR NOT AT ALL: staged in a private temp file in the same directory, then hard-linked into place.
//! The link is create-only, so a reader never sees a half-written flag and a second declaration names the standing
//! declarer and rewrites nothing. It is written only into a private directory (this uid's, 0700; a link is judged by the
//! real directory it ends at), the web door included, as gen3's press goes through the same declare.

use crate::render::{py_repr, strerror};
use fleetd_infra::fs::open_no_follow;
use serde_json::Value;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

/// gen3 away.MARKER_NAME: one flag, no room in its name (away-ness is not a fact about a room).
pub const MARKER_NAME: &str = "owner-away";
/// gen3 away.OWNER_RAILS: the rails his own console acts through.
pub const OWNER_RAILS: [&str; 3] = ["web", "tui", "telegram"];
/// gen3's shipped `away.prompt_door_prefix`: the door a typed `/away` is recorded under.
pub const PROMPT_DOOR_PREFIX: &str = "owner-prompt:";
/// The most of the flag the declarer is read from; gen3's writers put one short line there.
const LINE_MAX_BYTES: u64 = 4096;

/// What the flag reads (gen3 away.state, with the declarer ownernotice.read_away adds).
#[derive(Debug, Clone, PartialEq)]
pub enum Flag {
    /// The flag stands. `by`/`via` are None when its line names nobody; `since` is the flag's own mtime.
    Away { by: Option<String>, via: Option<String>, since: Option<f64> },
    /// A measured absence.
    Present,
    /// The flag could not be examined: why, never "present".
    Unknown(String),
}

/// What one declaration did.
#[derive(Debug, Clone, PartialEq)]
pub enum Declared {
    /// This call published the flag.
    Published,
    /// A flag already stood; the standing declarer's line (`name (via)`), None when it names nobody.
    Standing(Option<String>),
}

/// The flag's path in `chat_dir`.
pub fn path(chat_dir: &Path) -> PathBuf { chat_dir.join(MARKER_NAME) }

/// The flag, read without collapsing: lstat, so only a measured NotFound is present.
pub fn read(chat_dir: &Path) -> Flag {
    let path = path(chat_dir);
    match fs::symlink_metadata(&path) {
        Ok(meta) => {
            let line = declarer(&path);
            // A flag lifted between the lstat and the read is a measured absence, not a flag that names nobody.
            if line.is_none() && fs::symlink_metadata(&path).is_err_and(|e| e.kind() == io::ErrorKind::NotFound) {
                return Flag::Present;
            }
            let (by, via) = split_declarer(line.as_deref());
            Flag::Away { by, via, since: Some(meta.mtime() as f64 + meta.mtime_nsec() as f64 / 1e9) }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Flag::Present,
        Err(e) => Flag::Unknown(format!("cannot read the away flag at {}: {}", path.display(), strerror(&e))),
    }
}

/// gen3 away.declared_by: the flag's first line past `declared by `, trimmed, never through a link; None when it names
/// nobody or does not read.
pub fn declarer(path: &Path) -> Option<String> {
    // fail-open-allow: gen3 away.declared_by answers None for a flag it cannot open (a link, a vanished file): the posture stays AWAY from the lstat and only the name goes unsaid
    let file = open_no_follow(path, OpenOptions::new().read(true), true).ok()?;
    let mut bytes = Vec::new();
    // fail-open-allow: as above, an unreadable line is an unattributed flag, never an absent posture
    file.take(LINE_MAX_BYTES).read_to_end(&mut bytes).ok()?;
    decode(&bytes)
}

/// The declarer a flag's bytes name: the first line past `declared by `, trimmed, or None.
pub fn decode(bytes: &[u8]) -> Option<String> {
    let first = bytes.split(|b| *b == b'\n').next().unwrap_or_default();
    let name = std::str::from_utf8(first).ok()?.trim().strip_prefix("declared by ")?.trim();
    (!name.is_empty()).then(|| name.to_owned())
}

/// gen3 ownernotice._split_declarer: `name (via)` -> (name, via); a line with no `(via)` is all name.
pub fn split_declarer(line: Option<&str>) -> (Option<String>, Option<String>) {
    let line = line.unwrap_or_default().trim();
    if let Some((name, via)) = line.strip_suffix(')').and_then(|l| l.rsplit_once(" (")) {
        return (Some(name.trim().to_owned()), Some(via.trim().to_owned()));
    }
    ((!line.is_empty()).then(|| line.to_owned()), None)
}

/// gen3 away.is_owner_rail: one of his console's rails, or a prompt door (`<prefix><seat>`) a pane minted for him. An
/// empty prefix admits no prompt door.
pub fn is_owner_rail(door: &str, prompt_prefix: &str) -> bool {
    OWNER_RAILS.contains(&door) || (!prompt_prefix.is_empty() && door.strip_prefix(prompt_prefix).is_some_and(|seat| !seat.is_empty()))
}

/// gen3 ownerposture.declare: publish `declared by <who> (<via>)` by link, complete or not at all. Err is the refusal.
pub fn declare(chat_dir: &Path, who: &str, via: &str) -> Result<Declared, String> {
    let dir = private_parent(chat_dir)?;
    let path = dir.join(MARKER_NAME);
    let staged = stage(&dir, format!("declared by {who} ({via})\n").as_bytes())
        .map_err(|e| format!("could not stage the away flag in {}: {}", dir.display(), oserror(&e, &dir)))?;
    let linked = fs::hard_link(&staged, &path);
    let _ = fs::remove_file(&staged);
    match linked {
        Ok(()) => Ok(Declared::Published),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(Declared::Standing(declarer(&path))),
        Err(e) => Err(format!("could not set the away flag at {}: {}", path.display(), oserror(&e, &path))),
    }
}

/// gen3 ownerposture.lift: true when a flag was removed, false when none stood. Anyone may lift it.
pub fn lift(chat_dir: &Path) -> Result<bool, String> {
    let path = path(chat_dir);
    match fs::remove_file(&path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("could not clear the away flag at {}: {}", path.display(), oserror(&e, &path))),
    }
}

/// gen3 _private_parent: the directory to write into, or why not. A missing one is made 0700; a link is judged by the
/// real directory it ends at, and the write goes there. The console's owner notice is written under the same bar.
pub fn private_parent(d: &Path) -> Result<PathBuf, String> {
    let inspect = |e: io::Error| format!("cannot inspect {}: {}", d.display(), oserror(&e, d));
    let refuse = |p: &Path, why: String| format!("refusing to write posture into {} — {why}", p.display());
    let st = match fs::symlink_metadata(d) {
        Ok(st) => st,
        Err(e) if e.kind() == io::ErrorKind::NotFound => fs::DirBuilder::new()
            .recursive(true).mode(0o700).create(d).and_then(|()| fs::symlink_metadata(d)).map_err(inspect)?,
        Err(e) => return Err(inspect(e)),
    };
    let (mut at, mut st) = (d.to_path_buf(), st);
    if st.file_type().is_symlink() {
        at = fs::canonicalize(d).unwrap_or_else(|_| d.to_path_buf());
        st = fs::symlink_metadata(&at)
            .map_err(|e| refuse(d, format!("it is a SYMLINK to {}, and that target cannot be inspected: {}", at.display(), oserror(&e, &at))))?;
        if st.file_type().is_symlink() {
            return Err(refuse(d, format!("it is a SYMLINK to {}, which is itself a link, and a link is judged by the real directory it ends at", at.display())));
        }
        if !st.is_dir() {
            return Err(refuse(d, format!("it is a SYMLINK to {}, which is not a directory", at.display())));
        }
    }
    if !st.is_dir() { return Err(refuse(&at, "it is not a directory".into())); }
    // /proc/self belongs to this process's effective uid (gen3 os.geteuid).
    if fs::metadata("/proc/self").ok().map(|m| m.uid()) != Some(st.uid()) {
        return Err(refuse(&at, format!("it exists under another uid ({}), and a flag about a person does not go in a directory they do not own", st.uid())));
    }
    if st.mode() & 0o777 != 0o700 {
        return Err(refuse(&at, format!("the bar is a private directory, 0700, and this one is {:04o}", st.mode() & 0o777)));
    }
    Ok(at)
}

/// A new private file in `dir` holding `bytes`, synced (gen3's mkstemp before the link).
fn stage(dir: &Path, bytes: &[u8]) -> io::Result<PathBuf> {
    let name = fleetd_infra::crypto::hex_encode(&fleetd_infra::crypto::random_bytes::<8>()?);
    let path = dir.join(format!(".away-{name}.tmp"));
    let mut file = open_no_follow(&path, OpenOptions::new().write(true).create_new(true).mode(0o600), false)?;
    if let Err(e) = file.write_all(bytes).and_then(|()| file.sync_all()) {
        let _ = fs::remove_file(&path);
        return Err(e);
    }
    Ok(path)
}

/// An OS error as Python's OSError prints it: `[Errno N] reason: 'path'`.
fn oserror(e: &io::Error, path: &Path) -> String {
    match e.raw_os_error() {
        Some(n) => format!("[Errno {n}] {}: {}", strerror(e), py_repr(&Value::String(path.display().to_string()))),
        None => e.to_string(),
    }
}
