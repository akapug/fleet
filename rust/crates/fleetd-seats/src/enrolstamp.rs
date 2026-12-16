//! The seat-key check's O(change) stamp: a pass whose inputs have not moved asks no seat.
//!
//! gen3 `scripts/move_seat.py enrol_missing` (hotfix `ff92fb46fc`, 12-06). `fleet-seat-keys.timer` ran the pass every
//! 15 min on the hub; each one read "136 catalog seats, 136 held, 0 enrolled, 0 refused" and cost **41-63 CPU-s and a
//! 326 MB peak** (systemd accounting, 12-06 4:44-5:31am PT) — one `ensure_enrolled` per held seat (settings reads, a
//! key check, a `session.whoami`) to learn that nothing had moved.
//!
//! A pass now stamps what it READ — the release, the front's socket, the catalog's names, `seats.key_dir`, and a stat
//! of each catalog seat's key file and kept public half — after a clean `--apply` pass. A later `--apply` pass whose
//! stamp matches, and is younger than `seats.enrol_full_pass_s` (gen3 default 21600 s), prints "unchanged since" and
//! returns before any per-seat work.
//!
//! THREE RULES THAT KEEP THE SKIP HONEST, all gen3's:
//!
//! * **A refusal records no stamp.** A pass that could not enrol someone has not proved the estate clean, so the next
//!   pass must run whole.
//! * **A preview never skips.** `--apply` is absent, so the pass is answering a question, not maintaining state.
//! * **The setting is the safety net.** A stamp cannot see a revocation or a lost enrolment, so a pass runs whole once
//!   `seats.enrol_full_pass_s` has passed since the last clean full pass. `0` runs every pass whole (the rollback).
//!
//! The stamp is a SHA-256 over a canonical text, so it is stable across a restart and readable in the file when someone
//! asks why a pass skipped.

use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// `seats.enrol_full_pass_s`'s shipped default (gen3 `fleetd/defaults.d/seats.json` at `ff92fb46fc`).
pub const ENROL_FULL_PASS_DEFAULT_S: f64 = 21_600.0;
/// The setting's own name, read through the caller's fold.
pub const ENROL_FULL_PASS_SETTING: &str = "seats.enrol_full_pass_s";
/// Where the stamp lives under `<fleet home>/_global/artifacts` (gen3 `<artifacts>/seat-keys-pass.json`).
pub const STAMP_NAME: &str = "seat-keys-pass.json";
/// Upper bound on a stamp record file read, preventing unbounded allocation on corrupt files.
const STAMP_MAX_BYTES: u64 = 64 * 1024;

/// One pass's inputs, as the stamp sees them. Every field is something the pass READS, so a change in any of them must
/// move the stamp; a field the pass does not read would only cause spurious full passes, never a wrong skip.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Inputs {
    /// The serving release's commit (gen3 the estate's `sha`), or "" when none is selected.
    pub release: String,
    /// The front socket's identity: its path and inode, so a restarted front on the same path still counts as a change.
    pub socket: String,
    /// The catalog's seat names, in the front's order.
    pub names: Vec<String>,
    /// `seats.key_dir` as the pass resolved it.
    pub key_dir: String,
    /// Per seat, a stat of its key file and its kept public half: `<seat>:<key stat>|<half stat>`.
    pub files: Vec<String>,
}

/// The seconds `seats.enrol_full_pass_s` names, or gen3's default when the fold gives none or a non-number. A negative
/// value is clamped to 0, which runs every pass whole — the rollback.
pub fn full_pass_seconds(setting: &dyn Fn(&str) -> Value) -> f64 {
    setting(ENROL_FULL_PASS_SETTING).as_f64().filter(|s| s.is_finite()).unwrap_or(ENROL_FULL_PASS_DEFAULT_S).max(0.0)
}

/// The stamp text: canonical, sorted, one field per line, so two runs over the same inputs hash the same and a human
/// reading the file sees exactly what the pass read.
pub fn stamp_text(inputs: &Inputs) -> String {
    use std::fmt::Write;
    let (mut names, mut files) = (inputs.names.clone(), inputs.files.clone());
    names.sort();
    files.sort();
    let mut text = String::new();
    let _ = writeln!(text, "release={}\nsocket={}\nkey_dir={}", inputs.release, inputs.socket, inputs.key_dir);
    for n in &names { let _ = writeln!(text, "seat={n}"); }
    for f in &files { let _ = writeln!(text, "file={f}"); }
    text
}

/// The stamp: SHA-256 of [`stamp_text`], hex, through the one primitive layer (`fleetd-infra`), never a second
/// implementation in this crate.
pub fn stamp(inputs: &Inputs) -> String {
    fleetd_infra::crypto::sha256_hex(stamp_text(inputs).as_bytes())
}

/// A stat of one path, as a stamp field: the kind, the inode, the size and the modification time in nanoseconds (gen3
/// `_stat_mark`: inode, size, mtime_ns), or `absent`. The inode sees a key replaced by a rename onto it at the same size
/// within the same second. Deliberately NOT the content — a key file is a secret, and its content's hash in a
/// world-readable artifact would be a leak.
pub fn stat_field(path: &Path) -> String {
    match std::fs::symlink_metadata(path) {
        Ok(m) => {
            let kind = if m.file_type().is_symlink() { "link" } else if m.is_file() { "file" } else { "other" };
            let mtime = m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_nanos()).unwrap_or(0);
            format!("{kind}:{}:{}:{mtime}", inode_of(&m), m.len())
        }
        Err(_) => "absent".to_owned(),
    }
}

/// The socket's identity for the stamp: its path and inode, so a front restarted in place still counts as a change.
pub fn socket_field(sock: &Path) -> String {
    match std::fs::metadata(sock) {
        Ok(m) => format!("{}:{}", sock.display(), inode_of(&m)),
        Err(_) => format!("{}:absent", sock.display()),
    }
}

#[cfg(unix)]
fn inode_of(m: &std::fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    m.ino()
}

#[cfg(not(unix))]
fn inode_of(_: &std::fs::Metadata) -> u64 {
    0
}

/// The record a pass leaves behind: what it stamped, and when.
#[derive(Debug, Clone)]
pub struct StampRecord {
    pub stamp: String,
    pub at: f64,
}

impl StampRecord {
    /// Read the record at `path`, or None when it is absent, oversized, or unreadable. An unreadable record is no answer,
    /// so the caller runs the pass whole — the same arm gen3's `except` takes.
    pub fn read(path: &Path) -> Option<StampRecord> {
        let (raw, cut) = fleetd_infra::fs::read_no_follow(path, STAMP_MAX_BYTES, false).ok()?;
        if cut { return None; }
        let doc: Value = serde_json::from_slice(&raw).ok()?;
        Some(StampRecord { stamp: doc.get("stamp")?.as_str()?.to_owned(), at: doc.get("at")?.as_f64()? })
    }

    /// Write the record atomically (a temp file renamed into place), so a pass killed mid-write leaves the old record
    /// rather than a half one.
    pub fn write(&self, path: &Path) -> Result<(), String> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        let body = json!({"stamp": self.stamp, "at": self.at}).to_string();
        fleetd_infra::fs::replace_atomic(path, body.as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o600 })
            .map_err(|e| format!("{}: {e}", path.display()))
    }
}

/// Whether a pass may skip: the record matches this pass's stamp AND the last clean pass is younger than `bound`
/// seconds. A non-finite or <= 0 `bound` never skips (the rollback), and a record in the future is treated as stale so
/// a clock jump cannot pin a skip forever.
pub fn may_skip(record: Option<&StampRecord>, now_stamp: &str, now: f64, bound: f64) -> bool {
    let Some(rec) = record else { return false };
    if !bound.is_finite() || bound <= 0.0 || !now.is_finite() || !rec.at.is_finite() || rec.stamp != now_stamp {
        return false;
    }
    let age = now - rec.at;
    age >= 0.0 && age < bound
}

/// A stamp instant as a plain word for the pass's one line: unix seconds, which a reader can compare against a journal
/// timestamp without a date library in this crate.
pub fn stamp_line(at: f64) -> String {
    format!("{at:.0}")
}

/// The stamp file's path under a fleet global dir: `<global>/artifacts/seat-keys-pass.json`.
pub fn stamp_path(global_dir: &Path) -> PathBuf {
    global_dir.join("artifacts").join(STAMP_NAME)
}

#[cfg(test)]
mod persistence_audit11_teeth {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::sync::{Arc, Barrier};

    fn scratch(label: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "audit11-enrolstamp-{label}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn write_does_not_follow_predictable_tmp_symlink_and_survives_concurrency() {
        let dir = scratch("symlink-and-race");
        let path = dir.join("seat-keys-pass.json");
        let victim = dir.join("victim.txt");
        std::fs::write(&victim, b"SENTINEL").unwrap();
        symlink(&victim, path.with_extension("json.tmp")).unwrap();

        StampRecord { stamp: "s1".into(), at: 100.0 }.write(&path).unwrap();
        assert_eq!(
            std::fs::read_to_string(&victim).unwrap(),
            "SENTINEL",
            "StampRecord::write must never follow a predictable .json.tmp symlink"
        );
        assert_eq!(StampRecord::read(&path).unwrap().stamp, "s1");

        let barrier = Arc::new(Barrier::new(8));
        let mut handles = Vec::new();
        for t in 0..8 {
            let b = Arc::clone(&barrier);
            let p = path.clone();
            handles.push(std::thread::spawn(move || {
                b.wait();
                for i in 0..25 {
                    StampRecord { stamp: format!("t{t}-{i}"), at: 200.0 + i as f64 }
                        .write(&p)
                        .expect("concurrent StampRecord::write must not collide on temp file");
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        assert!(StampRecord::read(&path).is_some(), "final stamp must remain valid JSON");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn may_skip_rejects_non_finite_bound_and_read_caps_oversized_stamp() {
        let rec = StampRecord { stamp: "s1".into(), at: 100.0 };
        assert!(!may_skip(Some(&rec), "s1", 101.0, f64::INFINITY), "infinite bound must never skip forever");
        assert!(!may_skip(Some(&rec), "s1", f64::NAN, 10.0));
        let dir = scratch("oversized");
        let path = dir.join("seat-keys-pass.json");
        let mut body = json!({"stamp": "s1", "at": 100.0}).to_string();
        body.push_str(&" ".repeat(70 * 1024));
        std::fs::write(&path, body).unwrap();
        assert!(StampRecord::read(&path).is_none(), "oversized stamp file must be rejected");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
