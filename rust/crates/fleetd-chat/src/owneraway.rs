//! The owner's away flag, `<chat dir>/owner-away`: its one writer and its one reader, for every crate that touches it (the hooks' prompt posture lane, the console's away card, `fleet away|back` on owner.run).

use crate::render::{py_repr, strerror};
use fleetd_infra::fs::open_no_follow;
use serde_json::Value;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

pub const MARKER_NAME: &str = "owner-away";
pub const OWNER_RAILS: [&str; 3] = ["web", "tui", "telegram"];
pub const PROMPT_DOOR_PREFIX: &str = "owner-prompt:";
pub const LIFT_VERB: &str = "/back";
/// Shipped away prompt verbs.
pub const PROMPT_VERBS: [&str; 3] = ["/away", "/afk", "/back"];
const LINE_MAX_BYTES: u64 = 4096;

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

pub fn declarer(path: &Path) -> Option<String> {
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

pub fn split_declarer(line: Option<&str>) -> (Option<String>, Option<String>) {
    let line = line.unwrap_or_default().trim();
    if let Some((name, via)) = line.strip_suffix(')').and_then(|l| l.rsplit_once(" (")) {
        return (Some(name.trim().to_owned()), Some(via.trim().to_owned()));
    }
    ((!line.is_empty()).then(|| line.to_owned()), None)
}

/// How many words from either end of what he wrote a word of [`PROMPT_VERBS`] says where he is.
const SAID_WITHIN: usize = 3;

/// The word of [`PROMPT_VERBS`] by which `text` says where he is, and the words he wrote after it; None for a text that says
/// nothing of it. A word in a code span or in pasted text is not his saying so.
pub fn said(text: &str) -> Option<(&'static str, String)> {
    let own = crate::address::strip_code_spans(&fleetd_infra::ownerwords::strip_pasted(text));
    let words: Vec<&str> = own.split_whitespace().collect();
    words.iter().enumerate().find_map(|(at, word)| {
        let verb = verb_of(word)?;
        (at < SAID_WITHIN || words.len() - at <= SAID_WITHIN).then(|| (verb, words[at + 1..].join(" ")))
    })
}

fn verb_of(word: &str) -> Option<&'static str> {
    PROMPT_VERBS.into_iter().find(|verb| word.trim_matches(|c: char| ".,;:!?()[]{}<>\"'`*~".contains(c)) == *verb)
}

pub fn goodbye(text: &str) -> bool {
    let own = crate::address::strip_code_spans(&fleetd_infra::ownerwords::strip_pasted(text));
    own.split_whitespace().filter_map(verb_of).any(|verb| verb != LIFT_VERB)
}

/// He wrote `text` at second `at`, at `door`: his word that he goes sets the flag, and any other word of his ends it, for he
/// is there. A flag set after he wrote stands. -> why it could not be moved.
pub fn he_wrote(chat_dir: &Path, who: &str, door: &str, text: &str, at: f64) -> Result<(), String> {
    match said(text) {
        Some((verb, _)) if verb != LIFT_VERB => declare(chat_dir, who, door).map(|_| ()),
        // The record keeps whole seconds of a console message, the flag its fractions.
        _ => match read(chat_dir) {
            Flag::Away { since: Some(since), .. } if since >= at + 1.0 => Ok(()),
            Flag::Present => Ok(()),
            _ => lift(chat_dir).map(|_| ()),
        },
    }
}

pub fn is_owner_rail(door: &str, prompt_prefix: &str) -> bool {
    OWNER_RAILS.contains(&door) || (!prompt_prefix.is_empty() && door.strip_prefix(prompt_prefix).is_some_and(|seat| !seat.is_empty()))
}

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

pub fn lift(chat_dir: &Path) -> Result<bool, String> {
    let path = path(chat_dir);
    match fs::remove_file(&path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("could not clear the away flag at {}: {}", path.display(), oserror(&e, &path))),
    }
}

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
    if fleetd_infra::peer::effective_uid() != st.uid() {
        return Err(refuse(&at, format!("it exists under another uid ({}), and a flag about a person does not go in a directory they do not own", st.uid())));
    }
    if st.mode() & 0o777 != 0o700 {
        return Err(refuse(&at, format!("the bar is a private directory, 0700, and this one is {:04o}", st.mode() & 0o777)));
    }
    Ok(at)
}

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
