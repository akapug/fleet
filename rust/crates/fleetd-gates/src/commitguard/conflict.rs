//! THE CONFLICT-MARKER RUNG and THE EXTRACTION-CARRY CHECK (gen3 land/pushhook/scanners/conflict_marker.py `--staged` and
//! `--verify-carry`). A staged line shaped like a merge-conflict marker that this commit ADDS refuses; one already in HEAD
//! (or in a parent of a merge) prints as a note. The marker size is the path's `conflict-marker-size` attribute, read from
//! both the index and the work tree. A NUL in the first 8 KiB is not line text and is not scanned.
//!
//! THE CARRY (`.fleet/extracted-from`) is an authority claim: a repository declaring that some paths were carried in from a
//! source repository at a pinned commit. gen3 proved that claim through `fab work carry-authority`, a gen3 verb no gen5
//! release ships. So here a PRESENT declaration refuses as UNKNOWN (the conservative side gen3 itself takes when its authority
//! child cannot answer), an absent one passes, and no staged path is ever credited as carried.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;

use super::git::{self, show, Repo, GITLINK};

pub const SKIP_ENV: &str = "FAB_CONFLICT_MARKER_SKIP";
pub const EXTRACTED_FROM_FILE: &str = ".fleet/extracted-from";
const DEFAULT_SIZE: usize = 7;
const PRE_EXISTING: &str = " — ALREADY IN HEAD, so this commit did not stage it and is NOT blocked. It needs its own cleanup commit; until then this line prints on every commit that touches the file.";

fn kind(k: char) -> &'static str {
    match k {
        '<' => "ours-side opener",
        '|' => "diff3 base marker",
        '=' => "separator (bracketed by markers in this file)",
        _ => "theirs-side closer",
    }
}

fn pre_existing(parents: usize) -> String {
    if parents < 2 { PRE_EXISTING.to_owned() } else { PRE_EXISTING.replacen("ALREADY IN HEAD", "ALREADY IN A PARENT OF THIS MERGE", 1) }
}

/// gen3 `_marker`: the marker a line is, at one of `sizes`.
fn marker(line: &[u8], sizes: &BTreeSet<usize>) -> Option<(char, usize)> {
    let ch = *line.first()?;
    for &size in sizes {
        if ch == b'=' {
            if line.len() == size && line.iter().all(|b| *b == b'=') {
                return Some(('=', size));
            }
        } else if matches!(ch, b'<' | b'>' | b'|')
            && line.len() >= size
            && line[..size].iter().all(|b| *b == ch)
            && matches!(line.get(size), None | Some(b' '))
        {
            return Some((ch as char, size));
        }
    }
    None
}

/// gen3 `scan_lines`: (line, kind, size) for each marker; a separator counts only between an opener and its closer.
pub fn scan_lines(blob: &[u8], sizes: &BTreeSet<usize>) -> Vec<(usize, char, usize)> {
    let (mut hits, mut pending, mut opened) = (Vec::new(), Vec::new(), false);
    for (i, raw) in blob.split(|b| *b == b'\n').enumerate() {
        let line = raw.strip_suffix(b"\r").unwrap_or(raw);
        let Some((k, size)) = marker(line, sizes) else { continue };
        match k {
            '<' => {
                hits.push((i + 1, k, size));
                opened = true;
                pending.clear();
            }
            '=' => {
                if opened {
                    pending.push((i + 1, size));
                }
            }
            '>' => {
                hits.push((i + 1, k, size));
                hits.extend(pending.drain(..).map(|(j, n)| (j, '=', n)));
                opened = false;
            }
            _ => hits.push((i + 1, k, size)),
        }
    }
    hits.sort();
    hits
}

/// gen3 `_attr_sizes`: each path's positive `conflict-marker-size`, else the default.
fn attr_sizes(repo: &Repo, paths: &[Vec<u8>], cached: bool) -> Result<BTreeMap<Vec<u8>, usize>, String> {
    let mut sizes: BTreeMap<Vec<u8>, usize> = paths.iter().map(|p| (p.clone(), DEFAULT_SIZE)).collect();
    let mut args = vec!["check-attr"];
    if cached {
        args.push("--cached");
    }
    args.extend(["-z", "--stdin", "conflict-marker-size"]);
    let mut input = paths.join(&0u8);
    input.push(0);
    let o = repo.git_in(&args, Some(&input));
    if !o.ok() {
        return Err(format!("git check-attr failed: {}", show(o.err_text().as_bytes())));
    }
    let fields: Vec<&[u8]> = o.out.split(|b| *b == 0).collect();
    let mut i = 0;
    while i + 2 < fields.len() {
        if let Ok(n) = String::from_utf8_lossy(fields[i + 2]).parse::<i64>() {
            if n > 0 {
                sizes.insert(fields[i].to_vec(), n as usize);
            }
        }
        i += 3;
    }
    Ok(sizes)
}

/// The staged scan: (violations, notes).
pub fn scan_staged(repo: &Repo) -> Result<(Vec<String>, Vec<String>), String> {
    let (mut violations, mut notes) = (Vec::new(), Vec::new());
    let entries = git::staged_entries(repo)?;
    if entries.is_empty() {
        return Ok((violations, notes));
    }
    let parents = git::parents_or_head(repo);
    let pre = pre_existing(parents.len());
    let blobs = git::index_blobs(repo)?;
    let paths: Vec<Vec<u8>> = entries.iter().map(|e| e.path.clone()).collect();
    let (index, work) = (attr_sizes(repo, &paths, true)?, attr_sizes(repo, &paths, false)?);
    let oids: BTreeSet<String> = entries.iter()
        .filter_map(|e| blobs.get(&e.path).filter(|(m, _)| m != GITLINK).map(|(_, o)| o.clone()))
        .collect();
    let read = git::batch_blobs(repo, &oids)?;
    for e in &entries {
        let Some((mode, oid)) = blobs.get(&e.path) else {
            return Err(format!("no stage-0 index entry for staged path {} — UNKNOWN staged content refuses", show(&e.path)));
        };
        if mode == GITLINK {
            continue;
        }
        let Some(blob) = read.get(oid) else {
            return Err(format!("cat-file {oid} ({}) failed: no such blob in the object store — UNKNOWN staged content refuses, never skips", show(&e.path)));
        };
        if blob[..blob.len().min(8192)].contains(&0) {
            continue;
        }
        let sizes: BTreeSet<usize> = [index.get(&e.path), work.get(&e.path)].into_iter().flatten().copied().collect();
        let hits = scan_lines(blob, &sizes);
        if hits.is_empty() {
            continue;
        }
        let ranges = git::diff_ranges(repo, e, &parents)?;
        for (line, k, size) in hits {
            let added = ranges.as_ref().is_none_or(|r| r.iter().any(|(lo, hi)| *lo <= line && line <= *hi));
            let row = format!("{}:{line} — merge-conflict {} '{}'", show(&e.path), kind(k), k.to_string().repeat(size));
            if added {
                violations.push(format!("{row}, ADDED BY THIS COMMIT"));
            } else {
                notes.push(format!("{row}{pre}"));
            }
        }
    }
    Ok((violations, notes))
}

/// `fleetd commit-guard conflict-marker --staged`.
pub fn main(args: &[String], repo: &Repo, err: &mut dyn Write) -> i32 {
    if args != ["--staged"] {
        let _ = writeln!(err, "usage: fleetd commit-guard conflict-marker --staged  (run by the fab pre-commit guard; cwd must be inside the repo)");
        return 2;
    }
    let Some(top) = repo.no_replace().toplevel() else {
        let _ = writeln!(err, "[fab conflict-marker] REFUSED: not inside a git work tree — cannot scan the staged set");
        return 2;
    };
    let repo = Repo { root: top, env: repo.env.clone() };
    let (violations, notes) = match scan_staged(&repo) {
        Ok(v) => v,
        Err(why) => {
            let _ = writeln!(err, "[fab conflict-marker] REFUSED: staged-set scan failed — {why}");
            return 2;
        }
    };
    for note in &notes {
        let _ = writeln!(err, "[fab conflict-marker] {note}");
    }
    if violations.is_empty() {
        return 0;
    }
    let _ = writeln!(err, "[fab conflict-marker] REFUSED: this commit stages merge-conflict marker lines:");
    let _ = writeln!(err, "[fab conflict-marker] delete the marker lines (finish the merge), then re-add; `git restore --staged <path>` unstages.");
    for v in &violations {
        let _ = writeln!(err, "[fab conflict-marker]   {v}");
    }
    let _ = writeln!(err, "[fab conflict-marker] false positive (a doc ABOUT markers)? {SKIP_ENV}=1 skips one commit, honoured only under the bypass lease naming it (land.bnw_lease skips=)");
    let _ = writeln!(err, "[fab conflict-marker] scanner: fleetd commit-guard conflict-marker; its module doc owns the equals-separator decision.");
    1
}

/// `fleetd commit-guard verify-carry`: 0 with no declaration in the index, 2 (UNKNOWN) with one.
pub fn verify_carry(repo: &Repo, err: &mut dyn Write) -> i32 {
    let repo = repo.no_replace();
    let Some(top) = repo.toplevel() else {
        let _ = writeln!(err, "[fab conflict-marker] REFUSED: not inside a git work tree — cannot scan the staged set");
        return 2;
    };
    let repo = Repo { root: top, env: repo.env.clone() };
    let declared = repo.git(&["ls-files", "-z", "--stage", "--", &format!(":(literal){EXTRACTED_FROM_FILE}")]);
    if !declared.ok() {
        let _ = writeln!(err, "[fab extraction-carry] REFUSED: present declaration or index is UNKNOWN: {}", show(declared.err_text().as_bytes()));
        return 2;
    }
    if declared.out.is_empty() {
        return 0;
    }
    let _ = writeln!(err, "[fab extraction-carry] REFUSED: {EXTRACTED_FROM_FILE} is declared, and carry-authority verification is not in fleet 0.1 yet, so the claim is UNKNOWN; remove the declaration or carry the paths as ordinary added content");
    2
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markers_and_bracketed_separators() {
        let sizes: BTreeSet<usize> = [7].into();
        let blob = b"a\n<<<<<<< ours\nx\n=======\ny\n>>>>>>> theirs\n=======\n";
        assert_eq!(scan_lines(blob, &sizes), vec![(2, '<', 7), (4, '=', 7), (6, '>', 7)]);
        assert!(scan_lines(b"<<<<<<<x\n========\n", &sizes).is_empty());
        assert_eq!(scan_lines(b"|||||||\r\n", &sizes), vec![(1, '|', 7)]);
    }
}
