//! The skills and work rules a guest works by. The release holds the copy that leaves (scripts/stage-guest-culture makes it);
//! `seats.guest_culture` says which of its skills go. [culture_of] is what "in step" means on both sides: the digest it gives is
//! the digest of the bytes sent.

use crate::duty::settings::setting_or_shipped;
use fleetd_infra::crypto::sha256_hex;
use fleetd_infra::fs::read_regular;
use serde_json::Value;
use std::path::{Path, PathBuf};

pub const CULTURE_KEY: &str = "seats.guest_culture";
const FILES_MAX: usize = 2000;

/// (path in the bundle, bytes), sorted by path.
type Files = Vec<(String, Vec<u8>)>;

fn gather(dir: &Path, rel: &str, files: &mut Files) -> Result<(), String> {
    let said = |e: std::io::Error| format!("{rel} of the release's guest culture did not read ({e})");
    let mut entries = std::fs::read_dir(dir).map_err(said)?.collect::<Result<Vec<_>, _>>().map_err(said)?;
    entries.sort_by_key(std::fs::DirEntry::file_name);
    for entry in entries {
        let name = entry.file_name().into_string().map_err(|_| format!("a name in {rel} is not UTF-8"))?;
        let rel = format!("{rel}/{name}");
        let kind = entry.file_type().map_err(said)?;
        if kind.is_dir() {
            gather(&entry.path(), &rel, files)?;
        } else if kind.is_file() {
            files.push((rel, read_regular(&entry.path()).map_err(said)?));
        }
        if files.len() > FILES_MAX {
            return Err(format!("the release's guest culture holds more than {FILES_MAX} files"));
        }
    }
    Ok(())
}

fn own_exe() -> Result<PathBuf, String> {
    fleetd_infra::proc::own_program().map(PathBuf::from)
}

/// The bundle and how many skills it holds, as the door hands them out: from the release the key lines name
/// (`<estate>/live`), whatever release the asking program `exe` runs from. A front that runs a newer release than
/// the door judged every member by a bundle no door had handed out.
fn files(exe: &Path, global: &Path) -> Result<(Files, usize), String> {
    let door = super::stable_of(exe);
    let Some(root) = door.ancestors().nth(2).map(|release| release.join("guest-culture")).filter(|dir| dir.is_dir()) else {
        return Err("this release carries no guest culture".into());
    };
    let names = setting_or_shipped(global, CULTURE_KEY)?;
    let (mut files, mut skills) = (Vec::new(), 0);
    gather(&root.join("rules"), "rules", &mut files)?;
    let mut names: Vec<&str> = names.as_array().into_iter().flatten().filter_map(Value::as_str).filter(|n| super::plain(n)).collect();
    names.sort_unstable();
    names.dedup();
    for name in names {
        let dir = root.join("skills").join(name);
        if dir.is_dir() {
            gather(&dir, &format!("skills/{name}"), &mut files)?;
            skills += 1;
        }
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    Ok((files, skills))
}

fn digest(files: &Files) -> String {
    let lines: String = files.iter().map(|(rel, bytes)| format!("{rel}\0{}\n", sha256_hex(bytes))).collect();
    sha256_hex(lines.as_bytes())
}

/// The digest of what a guest is sent now, and how many skills are in it.
pub fn culture_of(global: &Path) -> Result<(String, usize), String> {
    culture_from(&own_exe()?, global)
}

pub(super) fn culture_from(exe: &Path, global: &Path) -> Result<(String, usize), String> {
    files(exe, global).map(|(files, skills)| (digest(&files), skills))
}

/// The bundle as a tar: plain files, 0644, no owner and no date, so the same texts give the same bytes.
pub(super) fn tar(global: &Path) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    for (rel, bytes) in files(&own_exe()?, global)?.0 {
        let cut = if rel.len() <= 100 { 0 } else { rel.char_indices().map(|(at, _)| at).find(|at| rel.as_bytes()[*at] == b'/' && rel.len() - at - 1 <= 100).unwrap_or(0) };
        if (cut == 0 && rel.len() > 100) || cut > 155 {
            return Err(format!("{rel} has too long a name for the bundle"));
        }
        let (prefix, name) = if cut == 0 { ("", rel.as_str()) } else { (&rel[..cut], &rel[cut + 1..]) };
        let mut head = [0u8; 512];
        let mut put = |at: usize, text: &str| head[at..at + text.len()].copy_from_slice(text.as_bytes());
        put(0, name);
        put(100, "0000644\0");
        put(108, "0000000\0");
        put(116, "0000000\0");
        put(124, &format!("{:011o}\0", bytes.len()));
        put(136, "00000000000\0");
        put(148, "        ");
        put(156, "0");
        put(257, "ustar\0");
        put(263, "00");
        put(345, prefix);
        let sum: u32 = head.iter().map(|b| u32::from(*b)).sum();
        head[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        out.extend_from_slice(&head);
        out.extend_from_slice(&bytes);
        out.resize(out.len().next_multiple_of(512), 0);
    }
    out.resize(out.len() + 1024, 0);
    Ok(out)
}
