//! The push service's "accepted" is not "seen". Every web push carries an id and its kind; the page's worker says
//! "shown" with the id, and only a PHONE's "shown" proves the kind: a computer's is recorded beside it and proves nothing
//! for the phone. With `notify.phone` = "proven" a proven kind
//! goes by the web alone, and its row here keeps the message ("owed") until "shown" arrives or the wait runs out, so a
//! restart loses nothing. A "shown" is a receipt of a machine: never a word or a press of the owner.

use crate::fs::{create_private_dirs, read_no_follow, replace_atomic, LockGuard, ReplaceError, ReplaceOptions};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const SHOWN_DAYS_DEFAULT: f64 = 14.0;
pub const SHOWN_WAIT_DEFAULT: f64 = 300.0;
/// The word of `notify.phone` under which the rail is chosen by kind.
pub const PROVEN: &str = "proven";
/// Kinds that never wait longer than this for "shown".
const URGENT: [&str; 2] = ["login", "storm"];
const URGENT_WAIT_S: f64 = 60.0;
const ROWS_MAX: usize = 256;
/// Messages still owed a second rail. Past this a new one goes both ways at once.
const OWED_MAX: usize = 128;
const KINDS_MAX: usize = 64;
const FILE_MAX: u64 = 2 << 20;

/// The message the other rail is owed when no device says "shown" in time.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Owed {
    pub due: f64,
    pub title: String,
    pub body: String,
    pub priority: Option<String>,
    pub source: String,
    pub reference: Option<String>,
    pub rule: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Sent {
    pub id: String,
    pub kind: String,
    pub at: f64,
    pub owed: Option<Owed>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub devices: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Shown {
    pub at: f64,
    /// The device's `login/node` binding.
    pub device: String,
    /// When the owner tapped a pushed message of this kind; proves nothing about `notify.phone`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tapped_at: Option<f64>,
}

#[derive(Default, Debug, Serialize, Deserialize)]
pub struct Book {
    pub sent: Vec<Sent>,
    /// Answers by a device not known to be a phone, and every row written before the two were told apart.
    pub shown: BTreeMap<String, Shown>,
    /// Answers by a phone: the only proof.
    #[serde(default)]
    pub phone: BTreeMap<String, Shown>,
}

impl Book {
    /// Whether a phone showed a message of this kind within the last `days`.
    pub fn proven(&self, kind: &str, now: f64, days: f64) -> bool {
        self.phone.get(kind).is_some_and(|s| s.at > 0.0 && now - s.at <= days * 86_400.0)
    }
}

pub fn path(global: &Path) -> PathBuf {
    global.join(".state").join("owner-push-shown.json")
}

/// How long a message of `kind` waits for "shown".
pub fn wait_s(kind: &str) -> f64 {
    if URGENT.contains(&kind) { SHOWN_WAIT_DEFAULT.min(URGENT_WAIT_S) } else { SHOWN_WAIT_DEFAULT }
}

/// The record; no file is an empty one, a file that does not read or parse is an error.
pub fn read(global: &Path) -> io::Result<Book> {
    match read_no_follow(&path(global), FILE_MAX, false) {
        Ok((bytes, _)) => serde_json::from_slice(&bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Book::default()),
        Err(e) => Err(e),
    }
}

/// Read, change and write under the file's lock. Nothing is written when `f` answers false.
fn update(global: &Path, f: impl FnOnce(&mut Book) -> bool) -> io::Result<bool> {
    if global.as_os_str().is_empty() {
        return Err(io::Error::other("no fleet global is bound"));
    }
    let path = path(global);
    create_private_dirs(&global.join(".state"))?;
    let lock = PathBuf::from(format!("{}.lock", path.display()));
    let _held = LockGuard::exclusive_until(&lock, Instant::now() + Duration::from_secs(5), Duration::from_millis(5))?;
    let mut book = read(global)?;
    if !f(&mut book) {
        return Ok(false);
    }
    let bytes = serde_json::to_vec(&book).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    replace_atomic(&path, &bytes, ReplaceOptions { mode: 0o600 }).map_err(|e| match e {
        ReplaceError::NotPublished(err) | ReplaceError::PublishedButNotSynced(err) => err,
    })?;
    Ok(true)
}

/// A web push is about to leave. False: an owed message has no room here, so it must go both ways now.
pub fn note_sent(global: &Path, row: Sent) -> io::Result<bool> {
    update(global, |book| {
        if row.owed.is_some() && book.sent.iter().filter(|r| r.owed.is_some()).count() >= OWED_MAX {
            return false;
        }
        book.sent.push(row);
        while book.sent.len() > ROWS_MAX {
            let Some(oldest) = book.sent.iter().position(|r| r.owed.is_none()) else { break };
            book.sent.remove(oldest);
        }
        true
    })
}

pub fn note_devices(global: &Path, id: &str, devices: &[String]) -> io::Result<bool> {
    if devices.is_empty() || !read(global)?.sent.iter().any(|r| r.id == id) {
        return Ok(false);
    }
    update(global, |book| {
        let Some(row) = book.sent.iter_mut().find(|r| r.id == id) else { return false };
        for d in devices {
            if !row.devices.iter().any(|k| k == d) { row.devices.push(d.clone()); }
        }
        true
    })
}

/// A signed-in device says it showed `id`. An id nothing was sent under writes nothing. Only with `phone` is it
/// proof, and only then is the other rail no longer owed.
pub fn note_shown(global: &Path, id: &str, device: &str, phone: bool, now: f64) -> io::Result<bool> {
    if !read(global)?.sent.iter().any(|r| r.id == id) {
        return Ok(false);
    }
    update(global, |book| {
        let Some(row) = book.sent.iter_mut().find(|r| r.id == id) else { return false };
        let kind = row.kind.clone();
        if phone {
            row.owed = None;
        }
        let answers = if phone { &mut book.phone } else { &mut book.shown };
        answers.insert(kind, Shown { at: now, device: device.to_owned(), tapped_at: None });
        while answers.len() > KINDS_MAX {
            let Some(oldest) = answers.iter().min_by(|a, b| a.1.at.total_cmp(&b.1.at)).map(|(k, _)| k.clone()) else { break };
            answers.remove(&oldest);
        }
        true
    })
}

/// A signed-in device says the owner tapped `id`.
pub fn note_opened(global: &Path, id: &str, device: &str, phone: bool, now: f64) -> io::Result<bool> {
    if !read(global)?.sent.iter().any(|r| r.id == id && r.devices.iter().any(|d| d == device)) {
        return Ok(false);
    }
    update(global, |book| {
        let Some(row) = book.sent.iter().find(|r| r.id == id && r.devices.iter().any(|d| d == device)) else { return false };
        let kind = row.kind.clone();
        let answers = if phone { &mut book.phone } else { &mut book.shown };
        match answers.get_mut(&kind) {
            Some(entry) => {
                if entry.at == 0.0 { entry.device = device.to_owned(); }
                entry.tapped_at = Some(now);
            }
            None => {
                answers.insert(kind, Shown { at: 0.0, device: device.to_owned(), tapped_at: Some(now) });
            }
        }
        true
    })
}

/// The owed message of `id` is paid (`again` none) or tried once more at `again`.
pub fn settle(global: &Path, id: &str, again: Option<f64>) -> io::Result<bool> {
    update(global, |book| {
        let Some(row) = book.sent.iter_mut().find(|r| r.id == id && r.owed.is_some()) else { return false };
        match (again, row.owed.as_mut()) {
            (Some(due), Some(owed)) => owed.due = due,
            _ => row.owed = None,
        }
        true
    })
}
