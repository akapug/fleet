//! The pack-index gc step: every pack of a registered repository is named in its multi-pack-index (gen3
//! fleetd/gcpacks.py, task/49). git 2.53.0 never returns from an ambiguous short id resolved with a commit or tree hint
//! when the candidates sit in packs no multi-pack-index names; `git multi-pack-index write` is the cure, which adds one
//! file and changes no pack. An index this reader cannot parse names nothing, so the write runs.

use std::collections::BTreeSet;
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

pub const MIDX: &str = "multi-pack-index";
pub const WRITE: [&str; 2] = ["multi-pack-index", "write"];

/// `git -C repo args` -> stdout, or the error gen3's `_git` raises.
pub type Git<'a> = &'a dyn Fn(&Path, &[&str]) -> Result<String, String>;

pub fn pack_dir(repo: &Path, git: Git) -> Result<PathBuf, String> {
    let common = git(repo, &["rev-parse", "--path-format=absolute", "--git-common-dir"])?;
    Ok(PathBuf::from(common.trim()).join("objects").join("pack"))
}

const PNAM_MAX_BYTES: u64 = 64 * 1024 * 1024;

/// The pack names the multi-pack-index at `path` names; empty when absent or unreadable.
pub fn indexed(path: &Path) -> BTreeSet<String> {
    let got = (|| -> std::io::Result<BTreeSet<String>> {
        let mut fh = fleetd_infra::fs::open_no_follow(path, fs::OpenOptions::new().read(true), true)?;
        let md = fh.metadata()?;
        if !md.is_file() {
            return Ok(BTreeSet::new());
        }
        let file_len = md.len();
        let mut head = [0u8; 12];
        if fh.read(&mut head)? < 12 || &head[..4] != b"MIDX" {
            return Ok(BTreeSet::new());
        }
        let chunks = head[6] as usize;
        let mut table = vec![0u8; (chunks + 1) * 12];
        let n = fh.read(&mut table)?;
        table.truncate(n);
        let rows: Vec<([u8; 4], u64)> = table.as_chunks::<12>().0.iter()
            .map(|r| ([r[0], r[1], r[2], r[3]], u64::from_be_bytes([r[4], r[5], r[6], r[7], r[8], r[9], r[10], r[11]])))
            .collect();
        for w in rows.windows(2) {
            if &w[0].0 == b"PNAM" {
                let (start, end) = (w[0].1, w[1].1);
                if end < start || end > file_len || end - start > PNAM_MAX_BYTES {
                    return Ok(BTreeSet::new());
                }
                fh.seek(SeekFrom::Start(start))?;
                let mut buf = vec![0u8; (end - start) as usize];
                let got = fh.read(&mut buf)?;
                buf.truncate(got);
                return Ok(buf.split(|b| *b == 0).filter(|n| !n.is_empty()).map(|n| {
                    let s = String::from_utf8_lossy(n).into_owned();
                    format!("{}.pack", s.rsplit_once('.').map(|(a, _)| a.to_string()).unwrap_or(s))
                }).collect());
            }
        }
        Ok(BTreeSet::new())
    })();
    got.unwrap_or_default()
}

pub fn packs(dir: &Path) -> Vec<String> {
    let mut out: Vec<String> = fs::read_dir(dir).map(|rd| rd.flatten().map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("pack-") && n.ends_with(".pack")).collect()).unwrap_or_default();
    out.sort();
    out
}

pub fn uncovered(dir: &Path) -> Vec<String> {
    let named = indexed(&dir.join(MIDX));
    packs(dir).into_iter().filter(|p| !named.contains(p)).collect()
}

pub fn witness(repos: &[PathBuf], git: Git) -> Result<Value, String> {
    let mut out = Vec::new();
    for repo in repos {
        let dir = pack_dir(repo, git)?;
        let midx = dir.join(MIDX);
        let stamp = match fs::symlink_metadata(&midx) {
            Ok(m) if m.file_type().is_file() => {
                Some(json!([m.ino(), m.mtime() as i128 * 1_000_000_000 + m.mtime_nsec() as i128, m.size()]))
            }
            Ok(_) => None,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(format!("stat {}: {e}", midx.display())),
        };
        out.push(json!([repo.to_string_lossy(), packs(&dir), stamp]));
    }
    Ok(Value::Array(out))
}

#[derive(Default)]
pub struct RunOut {
    pub acts: Vec<(String, String)>,
    pub would: Vec<(String, String)>,
    pub lines: Vec<String>,
    pub errors: usize,
    /// (repository, why) for each repository not indexed; the others still were.
    pub failed: Vec<(String, String)>,
}

fn s(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

/// Each repository with an uncovered pack gets its index written, or named when dry.
pub fn run(repos: &[PathBuf], git: Git, apply: bool) -> RunOut {
    let mut out = RunOut::default();
    for repo in repos {
        let r = repo.to_string_lossy().into_owned();
        let got = (|| -> Result<(), String> {
            let dir = pack_dir(repo, git).map_err(|e| format!("OSError: {e}"))?;
            let loose = uncovered(&dir);
            if loose.is_empty() {
                return Ok(());
            }
            let all = packs(&dir).len();
            let what = format!("{} of {all} pack{} outside the multi-pack-index", loose.len(), s(all));
            if !apply {
                out.would.push(("pack-index".into(), r.clone()));
                out.lines.push(format!("pack-index: {r}: {what}; --apply writes it"));
                return Ok(());
            }
            git(repo, &WRITE).map_err(|e| format!("OSError: {e}"))?;
            let left = uncovered(&dir);
            if !left.is_empty() {
                return Err(format!("OSError: {} pack{} still outside the index after the write", left.len(), s(left.len())));
            }
            out.acts.push(("pack-index".into(), r.clone()));
            out.lines.push(format!("pack-index: {r}: {what}; index written"));
            Ok(())
        })();
        if let Err(e) = got {
            out.errors += 1;
            out.lines.push(format!("pack-index: {r}: {e}"));
            out.failed.push((r, e));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fail_open_cure_gc_packs_indexed_refuses_symlink_midx() {
        let suffix = fleetd_infra::crypto::hex_encode(&fleetd_infra::crypto::random_bytes::<8>().unwrap());
        let dir = std::env::temp_dir().join(format!("fleetd-hk-midx-sym-{suffix}"));
        fs::create_dir_all(&dir).unwrap();
        let pnam = b"pack-abc.idx\0";
        let start = 12u64 + 2 * 12u64;
        let end = start + pnam.len() as u64;
        let mut midx = Vec::new();
        midx.extend_from_slice(b"MIDX");
        midx.extend_from_slice(&[1, 1, 1, 0]);
        midx.extend_from_slice(&1u32.to_be_bytes());
        midx.extend_from_slice(b"PNAM");
        midx.extend_from_slice(&start.to_be_bytes());
        midx.extend_from_slice(&[0, 0, 0, 0]);
        midx.extend_from_slice(&end.to_be_bytes());
        midx.extend_from_slice(pnam);

        let real = dir.join("multi-pack-index");
        fs::write(&real, &midx).unwrap();
        assert!(indexed(&real).contains("pack-abc.pack"), "regular midx reads pack");

        let link = dir.join("midx-link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(indexed(&link).is_empty(), "symlinked midx must fail closed to empty set");
        let _ = fs::remove_dir_all(&dir);
    }
}
