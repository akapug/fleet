//! THE SECRET RUNG (gen3 land/pushhook/scanners/secret_guard.py, task/7105): a line this commit ADDS that carries a
//! credential-shaped value refuses. The shapes are the `secret_guard.patterns` setting the installer baked into the hook
//! (`--patterns`); a false positive is admitted by a reviewed `<12-hex line id> <reason>` line in the tracked admit file
//! (`secret_guard.admit_file`, read from the INDEX). The value itself is never printed. Exit 0, 1 refused, 2 UNKNOWN.
//!
//! gen3 also wrote one friction row per refused line (`cli.py --record-hits`); gen5 has no per-hit recorder, so the hook's
//! EXIT trap counts the refusal once, under rung `secret`, as it counts every other commit-door rung.

use std::collections::BTreeMap;
use std::io::Write;

use fleetd_infra::regex::Regex;

use super::git::{self, show, Repo, GITLINK};

pub const SKIP_ENV: &str = "FAB_SECRET_SKIP";
const TAG: &str = "[fab secret]";
const ADMIT_FILE: &str = ".fab/secret-admit";
const ADMIT_ID_LEN: usize = 12;

/// gen3 `line_id`: the first 12 hex digits of the sha256 of the line (its CR dropped), upper-cased.
pub fn line_id(line: &[u8]) -> String {
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    fleetd_infra::crypto::sha256_hex(line)[..ADMIT_ID_LEN].to_uppercase()
}

/// gen3 `staged_hits`: (path, line, label, line id) for each pattern-shaped line this commit adds.
pub fn staged_hits(repo: &Repo, pats: &[(String, Regex)]) -> Result<Vec<(String, usize, String, String)>, String> {
    let blobs = git::index_blobs(repo)?;
    let entries = git::staged_entries(repo)?;
    let oids = entries.iter().filter_map(|e| blobs.get(&e.path).filter(|(m, _)| m != GITLINK).map(|(_, o)| o.clone())).collect();
    let read = git::batch_blobs(repo, &oids)?;
    let mut parents: Option<Vec<String>> = None;
    let mut out = Vec::new();
    for e in &entries {
        let (mode, oid) = match blobs.get(&e.path) {
            Some(b) => b,
            None => return Err(format!("no stage-0 blob for {}", show(&e.path))),
        };
        if mode == GITLINK {
            continue;
        }
        let blob = read.get(oid).ok_or_else(|| format!("staged blob unreadable for {}", show(&e.path)))?;
        if blob[..blob.len().min(8192)].contains(&0) {
            continue;
        }
        let mut found = Vec::new();
        for (n, line) in blob.split(|b| *b == b'\n').enumerate() {
            let text = String::from_utf8_lossy(line.strip_suffix(b"\r").unwrap_or(line));
            if let Some((label, _)) = pats.iter().find(|(_, p)| p.is_match(&text)) {
                found.push((n + 1, label.clone(), line_id(line)));
            }
        }
        if found.is_empty() {
            continue;
        }
        let parents = parents.get_or_insert_with(|| git::parents_or_head(repo));
        let ranges = git::diff_ranges(repo, e, parents)?;
        out.extend(found.into_iter()
            .filter(|(n, _, _)| ranges.as_ref().is_none_or(|r| r.iter().any(|(lo, hi)| lo <= n && n <= hi)))
            .map(|(n, label, lid)| (git::rel(&e.path), n, label, lid)));
    }
    Ok(out)
}

/// gen3 `admission`: line id -> (admit file line, reason), read from the index; Err for a malformed line.
pub fn admission(repo: &Repo, rel: &str) -> Result<BTreeMap<String, (usize, String)>, String> {
    let blobs = git::index_blobs(repo)?;
    let Some((_, oid)) = blobs.get(rel.as_bytes()) else { return Ok(BTreeMap::new()) };
    let raw = git::blob(repo, oid).ok_or_else(|| format!("staged blob unreadable for {}", show(rel.as_bytes())))?;
    let text = String::from_utf8(raw).map_err(|_| format!("{} is not UTF-8 text", show(rel.as_bytes())))?;
    let mut out = BTreeMap::new();
    for (n, raw) in text.split('\n').enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let bad = || format!("{}:{} is not `<{ADMIT_ID_LEN}-hex-digit line id> <reason>`", show(rel.as_bytes()), n + 1);
        let split = line.find([' ', '\t']).ok_or_else(bad)?;
        let (id, rest) = (&line[..split], line[split..].trim_start_matches([' ', '\t']));
        if id.len() != ADMIT_ID_LEN || !id.chars().all(|c| c.is_ascii_hexdigit()) || rest.is_empty() {
            return Err(bad());
        }
        out.insert(id.to_uppercase(), (n + 1, rest.to_owned()));
    }
    Ok(out)
}

/// gen3 `refuse`.
pub fn refuse(repo: &Repo, pats: &[(String, Regex)], admit_file: &str, err: &mut dyn Write) -> i32 {
    let judged = staged_hits(repo, pats).and_then(|hits| {
        let admitted = if hits.is_empty() { BTreeMap::new() } else { admission(repo, admit_file)? };
        Ok((hits, admitted))
    });
    let (hits, admitted) = match judged {
        Ok(v) => v,
        Err(why) => {
            let _ = writeln!(err, "{TAG} REFUSED: staged secret scan is UNKNOWN — {why}");
            return 2;
        }
    };
    let shown = show(admit_file.as_bytes());
    let mut refused = Vec::new();
    for (rel, n, label, lid) in &hits {
        match admitted.get(lid) {
            Some((at, reason)) => {
                let _ = writeln!(err, "{TAG} WARN: admitted, not refused: {}:{n} carries a {label}-shaped value (line id {lid}), admitted by {shown}:{at}: {}", show(rel.as_bytes()), show(reason.as_bytes()));
            }
            None => refused.push((rel, n, label, lid)),
        }
    }
    for (rel, n, label, lid) in &refused {
        let _ = writeln!(err, "{TAG} REFUSED: {}:{n} carries a {label}-shaped value (line id {lid}).", show(rel.as_bytes()));
    }
    if refused.is_empty() {
        return 0;
    }
    let paths: std::collections::BTreeSet<&String> = refused.iter().map(|h| h.0).collect();
    let paths = paths.into_iter().map(|p| shell_quote(&show(p.as_bytes()))).collect::<Vec<_>>().join(" ");
    let _ = write!(err, "{TAG} why: a secret committed to history outlives any later delete (every clone and fork keeps the blob), and once it is pushed rotating the credential is the only cure. The value itself is not printed here, so this refusal can be pasted anywhere.\n\
{TAG} next: remove the value from each line above and read it from an environment variable or a credentials file outside the repository instead, then run: git add -- {paths} && git commit\n\
{TAG} not a secret (a fixture, a documented example)? commit one line per value to {shown}, which is reviewed in the commit like any change, then run: git add -- {shown} && git commit\n");
    let ids: std::collections::BTreeSet<&String> = refused.iter().map(|h| h.3).collect();
    for lid in ids {
        let _ = writeln!(err, "{TAG}   {lid} <reason>");
    }
    1
}

/// Python's `shlex.quote`.
pub fn shell_quote(s: &str) -> String {
    if !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "@%+=:,./-_".contains(c)) {
        return s.to_owned();
    }
    format!("'{}'", s.replace('\'', "'\"'\"'"))
}

/// `fleetd commit-guard secret --staged --patterns JSON [--admit-file PATH]`.
pub fn main(args: &[String], repo: &Repo, err: &mut dyn Write) -> i32 {
    let mut argv: Vec<String> = args.to_vec();
    let (mut patterns, mut admit) = (None, ADMIT_FILE.to_owned());
    while argv.len() >= 3 && argv[0] == "--staged" && matches!(argv[1].as_str(), "--patterns" | "--admit-file") {
        if argv[1] == "--patterns" { patterns = Some(argv[2].clone()) } else { admit = argv[2].clone() }
        argv.drain(1..3);
    }
    let Some(patterns) = patterns.filter(|_| argv == ["--staged"]) else {
        let _ = writeln!(err, "usage: fleetd commit-guard secret --staged --patterns JSON [--admit-file PATH] (run by the fab pre-commit guard; cwd inside the repo)");
        return 2;
    };
    let pats = match fleetd_infra::regex::secret_patterns(&patterns) {
        Ok(p) => p,
        Err(why) => {
            let _ = writeln!(err, "{TAG} REFUSED: the baked patterns are UNKNOWN — {why}; reinstall: fab work install-guard --apply");
            return 2;
        }
    };
    let Some(top) = repo.toplevel() else {
        let _ = writeln!(err, "{TAG} REFUSED: not inside a git work tree");
        return 2;
    };
    refuse(&Repo { root: top, env: repo.env.clone() }, &pats, &admit, err)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_id_is_gen3s() {
        // sha256("x")[:12].upper(), with and without the CR.
        assert_eq!(line_id(b"x"), "2D711642B726");
        assert_eq!(line_id(b"x\r"), "2D711642B726");
        assert_eq!(shell_quote("a b"), "'a b'");
        assert_eq!(shell_quote("a/b.txt"), "a/b.txt");
    }
}
