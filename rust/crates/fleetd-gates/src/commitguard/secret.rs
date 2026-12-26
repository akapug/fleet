//! [`look`] asks the same of every commit a change brings, for the door of a project that no engine stands for (land/alone.rs).

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;

use fleetd_infra::regex::Regex;

use super::git::{self, show, Repo, GITLINK};

pub const SKIP_ENV: &str = "FAB_SECRET_SKIP";
const TAG: &str = "[fab secret]";
pub(crate) const ADMIT_FILE: &str = ".fab/secret-admit";
const ADMIT_ID_LEN: usize = 12;

pub fn line_id(line: &[u8]) -> String {
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    fleetd_infra::crypto::sha256_hex(line)[..ADMIT_ID_LEN].to_uppercase()
}

/// A file with a NUL byte in its first 8 KiB, git's own mark of a binary one, is looked at up to so many bytes.
const BINARY_MAX: usize = 16_000_000;

/// A key-shaped line of a file: its number, its shape, its id, and the digest where it holds nothing else.
type Shaped = (usize, String, String, Option<String>);

/// The key-shaped lines of a file; None: a binary one too big to look at, which the caller names by [`unread`].
fn shaped(blob: &[u8], pats: &[(String, Regex)]) -> Option<Vec<Shaped>> {
    if blob.len() > BINARY_MAX && blob[..8192].contains(&0) {
        return None;
    }
    let lines = blob.split(|b| *b == b'\n').enumerate();
    Some(lines.filter_map(|(n, line)| Some((n + 1, shape(&String::from_utf8_lossy(line.strip_suffix(b"\r").unwrap_or(line)), pats)?.to_owned(), line_id(line), bare_digest(line)))).collect())
}

/// The first shape that a text has.
fn shape<'a>(text: &str, pats: &'a [(String, Regex)]) -> Option<&'a str> {
    pats.iter().find(|(_, p)| p.is_match(text)).map(|(label, _)| label.as_str())
}

fn unread(path: &[u8], bytes: usize) -> String {
    format!("not looked at: {}, {} MB (of a binary file at most {} MB)", show(path), bytes.div_ceil(1_000_000), BINARY_MAX / 1_000_000)
}

/// (path, line, label, line id) of a staged line.
type Hit = (String, usize, String, String);

#[cfg(test)]
pub(super) fn staged_hits(repo: &Repo, pats: &[(String, Regex)]) -> Result<Vec<Hit>, String> {
    staged_look(repo, pats).map(|(hits, _)| hits)
}

fn staged_look(repo: &Repo, pats: &[(String, Regex)]) -> Result<(Vec<Hit>, Vec<String>), String> {
    let blobs = git::index_blobs(repo)?;
    let parents = git::parents_or_head(repo);
    let entries = git::own_entries(repo, git::staged_entries(repo)?, &parents)?;
    let oids = entries.iter().filter_map(|e| blobs.get(&e.path).filter(|(m, _)| m != GITLINK).map(|(_, o)| o.clone())).collect();
    let read = git::batch_blobs(repo, &oids)?;
    let (mut out, mut notes) = (Vec::new(), Vec::new());
    for e in &entries {
        let (mode, oid) = match blobs.get(&e.path) {
            Some(b) => b,
            None => return Err(format!("no stage-0 blob for {}", show(&e.path))),
        };
        if mode == GITLINK {
            continue;
        }
        let blob = read.get(oid).ok_or_else(|| format!("staged blob unreadable for {}", show(&e.path)))?;
        let Some(mut found) = shaped(blob, pats) else {
            notes.push(unread(&e.path, blob.len()));
            continue;
        };
        if found.is_empty() {
            continue;
        }
        let ranges = git::diff_ranges(repo, e, &parents)?;
        found.retain(|(n, ..)| ranges.as_ref().is_none_or(|r| r.iter().any(|(lo, hi)| lo <= n && n <= hi)));
        // A digest of a file this same index holds is worked out from that file, so it is no secret.
        if found.iter().any(|(.., digest)| digest.is_some()) {
            let beside = digests_beside(repo, &blobs, &e.path)?;
            found.retain(|(.., digest)| digest.as_ref().is_none_or(|d| !beside.contains(d)));
        }
        out.extend(found.into_iter().map(|(n, label, lid, _)| (git::rel(&e.path), n, label, lid)));
    }
    Ok((out, notes))
}

/// The 64 lower-case hex digits a line holds and nothing else: a sha256 checksum with no file name, or a bare token.
fn bare_digest(line: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(line).ok()?.trim();
    (text.len() == 64 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))).then(|| text.to_owned())
}

/// How many files of one folder are hashed to tell a checksum from a token; past it nothing is told and the refusal stands.
const BESIDE_MAX: usize = 64;

/// The sha256 of every other file the index holds in `path`'s own folder.
fn digests_beside(repo: &Repo, blobs: &git::IndexBlobs, path: &[u8]) -> Result<BTreeSet<String>, String> {
    let folder = |p: &[u8]| p.iter().rposition(|b| *b == b'/').map_or(0, |at| at + 1);
    let home = &path[..folder(path)];
    let oids: BTreeSet<_> = blobs.iter()
        .filter(|(p, (mode, _))| p.as_slice() != path && mode != GITLINK && folder(p) == home.len() && p.starts_with(home))
        .map(|(_, (_, oid))| oid.clone())
        .collect();
    digests(repo, oids)
}

fn digests(repo: &Repo, oids: BTreeSet<String>) -> Result<BTreeSet<String>, String> {
    if oids.len() > BESIDE_MAX {
        return Ok(BTreeSet::new());
    }
    Ok(git::batch_blobs(repo, &oids)?.values().map(|b| fleetd_infra::crypto::sha256_hex(b)).collect())
}

/// The rewrite that lets a value that is no secret through, on the refusal's own line: the friction ledger keeps that line
/// alone. A test's made-up key is split so that no line holds it whole; a checksum carries the name of its file.
fn way_out(rel: &str, label: &str, bare: bool, lid: &str, admit: &str) -> String {
    if bare {
        return format!("A checksum? Write it with its file's name: `sha256sum FILE > {}`", shell_quote(rel));
    }
    let head = match label {
        "anthropic key" => "sk-ant-",
        "api key" => "sk-",
        "github token" => "ghp_",
        "github pat" => "github_pat_",
        "aws access key" => "AKIA",
        "slack token" => "xoxb-",
        "private key" => "-----BEGIN ",
        "jwt" => "eyJ",
        _ => "HEAD",
    };
    match rel.rsplit('.').next().unwrap_or_default() {
        "rs" => format!("A made-up test value? Split it: `concat!(\"{head}\", \"REST\")`"),
        "go" | "py" | "ts" | "js" | "mjs" | "tsx" => format!("A made-up test value? Split it: `\"{head}\" + \"REST\"`"),
        "sh" => format!("A made-up test value? Split it: `'{head}''REST'`"),
        _ => format!("No secret? `echo '{lid} WHY' >> {0} && git add {0}`", shell_quote(admit)),
    }
}

type Admission = (BTreeMap<String, (usize, String)>, Vec<String>);

/// The admission the index holds; Err for a malformed line.
fn admission(repo: &Repo, rel: &str, pats: &[(String, Regex)]) -> Result<Admission, String> {
    let blobs = git::index_blobs(repo)?;
    let Some((_, oid)) = blobs.get(rel.as_bytes()) else { return Ok(Admission::default()) };
    let raw = git::blob(repo, oid).ok_or_else(|| format!("staged blob unreadable for {}", show(rel.as_bytes())))?;
    admitted(raw, rel, pats)
}

fn admitted(raw: Vec<u8>, rel: &str, pats: &[(String, Regex)]) -> Result<Admission, String> {
    let text = String::from_utf8(raw).map_err(|_| format!("{} is not UTF-8 text", show(rel.as_bytes())))?;
    let (mut out, mut notes) = Admission::default();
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
        if shape(rest, pats).is_some() {
            notes.push(format!("{} line {} gives a reason that looks like a key: take it out", show(rel.as_bytes()), n + 1));
            continue;
        }
        out.insert(id.to_uppercase(), (n + 1, rest.to_owned()));
    }
    Ok((out, notes))
}

/// One line that a commit adds and that looks like a key. Its text is nowhere in here.
pub(crate) struct Added {
    pub commit: String,
    pub path: Vec<u8>,
    pub line: usize,
    pub label: String,
    pub id: String,
    /// Where the admit file of the last commit lets it through, and why.
    pub admitted: Option<(usize, String)>,
}

/// So many files are read at once.
const FILES_AT_ONCE: usize = 256;

/// Every key-shaped line that the commits of `from..to` add, each commit by itself: a line that a later one takes out again
/// is in the history of whoever gets them. A merge adds what none of its parents has, a moved file only its new lines.
/// With them the words to say beside: a file that was not looked at, a reason that does not count.
pub(crate) fn look(repo: &Repo, from: &str, to: &str, pats: &[(String, Regex)]) -> Result<(Vec<Added>, Vec<String>), String> {
    let ask = |args: &[&str], stdin: Option<&[u8]>| {
        let o = repo.git_in(args, stdin);
        if o.ok() { Ok(o.out) } else { Err(format!("git {} failed: {}", args[0], show(o.err_text().as_bytes()))) }
    };
    let listed = String::from_utf8_lossy(&ask(&["rev-list", "--parents", &format!("{from}..{to}"), "--"], None)?).into_owned();
    let parents: BTreeMap<&str, Vec<&str>> = listed.lines().filter_map(|l| l.split_once(' ').or(Some((l, "")))).map(|(c, p)| (c, p.split_whitespace().collect())).collect();
    let commits: String = parents.keys().map(|c| format!("{c}\n")).collect();
    let raw = ask(&["diff-tree", "--stdin", "--root", "-r", "-c", "-M", "-z", "--raw", "--no-abbrev"], Some(commits.as_bytes()))?;
    let files = files(&raw)?;
    let oids: Vec<&String> = files.iter().map(|f| &f.oid).collect::<BTreeSet<_>>().into_iter().collect();
    let mut lines: BTreeMap<String, Vec<Shaped>> = BTreeMap::new();
    let mut notes = BTreeSet::new();
    for some in oids.chunks(FILES_AT_ONCE) {
        let some: BTreeSet<String> = some.iter().map(|o| (*o).clone()).collect();
        let read = git::batch_blobs(repo, &some)?;
        for oid in some {
            let blob = read.get(&oid).ok_or_else(|| format!("the file {oid} is not here"))?;
            match shaped(blob, pats) {
                Some(found) => {
                    lines.insert(oid, found);
                }
                None => notes.extend(files.iter().filter(|f| f.oid == oid).map(|f| unread(&f.path, blob.len()))),
            }
        }
    }
    let mut notes: Vec<String> = notes.into_iter().collect();
    let mut out = Vec::new();
    for f in files.iter().filter(|f| lines.get(&f.oid).is_some_and(|l| !l.is_empty())) {
        let mut own: Option<Vec<(usize, usize)>> = None;
        for p in parents.get(f.commit.as_str()).into_iter().flatten() {
            if let Some(r) = git::ranges_between(repo, p, &f.commit, f.old.as_deref(), &f.path)? {
                own = Some(own.map_or(r.clone(), |o| git::overlap(&o, &r)));
            }
        }
        let mut found: Vec<_> = lines[&f.oid].iter().filter(|(n, ..)| own.as_ref().is_none_or(|r| r.iter().any(|(lo, hi)| lo <= n && n <= hi))).collect();
        if found.iter().any(|(.., digest)| digest.is_some()) {
            let beside = digests_in(repo, &f.commit, &f.path)?;
            found.retain(|(.., digest)| digest.as_ref().is_none_or(|d| !beside.contains(d)));
        }
        out.extend(found.into_iter().map(|(line, label, id, _)| Added { commit: f.commit.clone(), path: f.path.clone(), line: *line, label: label.clone(), id: id.clone(), admitted: None }));
    }
    if !out.is_empty() && !ask(&["ls-tree", "-z", to, "--", ADMIT_FILE], None)?.is_empty() {
        let (admits, bad) = admitted(ask(&["cat-file", "blob", &format!("{to}:{ADMIT_FILE}")], None)?, ADMIT_FILE, pats)?;
        notes.extend(bad);
        out.iter_mut().for_each(|a| a.admitted = admits.get(&a.id).cloned());
    }
    Ok((out, notes))
}

/// A file as one commit leaves it.
struct Left {
    commit: String,
    oid: String,
    old: Option<Vec<u8>>,
    path: Vec<u8>,
}

/// What `git diff-tree --stdin -c -z --raw` prints: a commit, then a row and its path, or two of a file that moved, for each
/// file. A row begins with a colon for each parent and holds a mode and an id for each, then those of the commit itself.
fn files(raw: &[u8]) -> Result<Vec<Left>, String> {
    let mut fields = raw.split(|b| *b == 0).filter(|f| !f.is_empty());
    let (mut commit, mut out) = (String::new(), Vec::new());
    while let Some(field) = fields.next() {
        let text = String::from_utf8_lossy(field);
        let row = text.trim_start_matches(':');
        let parents = text.len() - row.len();
        if parents == 0 {
            commit = text.trim().to_owned();
            continue;
        }
        let words: Vec<&str> = row.split(' ').collect();
        let bad = || format!("git diff-tree named a file of {commit} in words that do not read");
        let [mode, oid, status] = [parents, 2 * parents + 1, 2 * parents + 2].map(|at| words.get(at).copied());
        let (mode, oid, status) = (mode.ok_or_else(bad)?, oid.ok_or_else(bad)?, status.ok_or_else(bad)?);
        let first = fields.next().ok_or_else(bad)?.to_vec();
        let (old, path) = if parents == 1 && status.starts_with(['R', 'C']) { (Some(first), fields.next().ok_or_else(bad)?.to_vec()) } else { (None, first) };
        if mode.as_bytes() != GITLINK && !oid.bytes().all(|b| b == b'0') {
            out.push(Left { commit: commit.clone(), oid: oid.to_owned(), old, path });
        }
    }
    Ok(out)
}

/// As [digests_beside], in a commit.
fn digests_in(repo: &Repo, commit: &str, path: &[u8]) -> Result<BTreeSet<String>, String> {
    let folder = path.iter().rposition(|b| *b == b'/').map_or(0, |at| at + 1);
    let tree = format!("{commit}:{}", String::from_utf8_lossy(&path[..folder]));
    let o = repo.git(&["ls-tree", "-z", &tree]);
    if !o.ok() {
        return Err(format!("git ls-tree failed: {}", show(o.err_text().as_bytes())));
    }
    let blob = |rec: &[u8]| {
        let tab = rec.iter().position(|b| *b == b'\t')?;
        let head = String::from_utf8_lossy(&rec[..tab]).into_owned();
        let mut words = head.split(' ').skip(1);
        (words.next() == Some("blob") && rec[tab + 1..] != path[folder..]).then(|| words.next().map(str::to_owned))?
    };
    digests(repo, o.out.split(|b| *b == 0).filter_map(blob).collect())
}

pub fn refuse(repo: &Repo, pats: &[(String, Regex)], admit_file: &str, err: &mut dyn Write) -> i32 {
    let judged = staged_look(repo, pats).and_then(|(hits, mut notes)| {
        let (admitted, bad) = if hits.is_empty() { Admission::default() } else { admission(repo, admit_file, pats)? };
        notes.extend(bad);
        Ok((hits, admitted, notes))
    });
    let (hits, admitted, notes) = match judged {
        Ok(v) => v,
        Err(why) => {
            let _ = writeln!(err, "{TAG} REFUSED: staged secret scan is UNKNOWN — {why}");
            return 2;
        }
    };
    let shown = show(admit_file.as_bytes());
    let mut admitted_lines = Vec::new();
    let mut refused = Vec::new();
    for (rel, n, label, lid) in &hits {
        match admitted.get(lid) {
            Some((at, reason)) => {
                admitted_lines.push(format!("{TAG} WARN: admitted, not refused: {}:{n} carries a {label}-shaped value (line id {lid}), admitted by {shown}:{at}: {}", show(rel.as_bytes()), show(reason.as_bytes())));
            }
            None => refused.push((rel, n, label, lid)),
        }
    }
    if refused.is_empty() {
        for note in notes {
            let _ = writeln!(err, "{TAG} WARN: {note}");
        }
        for line in admitted_lines {
            let _ = writeln!(err, "{line}");
        }
        return 0;
    }
    for (rel, n, label, lid) in &refused {
        let out = way_out(rel, label, *label == "bare seat token", lid, &shown);
        let _ = writeln!(err, "{TAG} REFUSED: {}:{n} carries a {label}-shaped value (line id {lid}). {out}", show(rel.as_bytes()));
    }
    let paths: BTreeSet<&String> = refused.iter().map(|h| h.0).collect();
    let paths = paths.into_iter().map(|p| shell_quote(&show(p.as_bytes()))).collect::<Vec<_>>().join(" ");
    let _ = write!(err, "{TAG} why: a secret committed to history outlives any later delete (every clone and fork keeps the blob), and once it is pushed rotating the credential is the only cure. The value itself is not printed here, so this refusal can be pasted anywhere.\n\
{TAG} next: remove the value from each line above and read it from an environment variable or a credentials file outside the repository instead, then run: git add -- {paths} && git commit\n\
{TAG} not a secret, and it has to stand whole? add one line per value to {shown}, which is reviewed in the commit like any change: echo 'LINE-ID WHY' >> {shown} && git add -- {shown} && git commit\n");
    let ids: BTreeSet<&String> = refused.iter().map(|h| h.3).collect();
    for lid in ids {
        let _ = writeln!(err, "{TAG}   {lid} <reason>");
    }
    if !admitted_lines.is_empty() {
        let _ = writeln!(err, "{TAG} noted, not refused: {} admitted line(s):", admitted_lines.len());
        for line in admitted_lines {
            let _ = writeln!(err, "{line}");
        }
    }
    for note in notes {
        let _ = writeln!(err, "{TAG} WARN: {note}");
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
    fn line_id_hashes_and_strips_cr() {
        // sha256("x")[:12].upper(), with and without the CR.
        assert_eq!(line_id(b"x"), "2D711642B726");
        assert_eq!(line_id(b"x\r"), "2D711642B726");
        assert_eq!(shell_quote("a b"), "'a b'");
        assert_eq!(shell_quote("a/b.txt"), "a/b.txt");
    }

    fn staged(files: &[(&str, &str)]) -> (std::path::PathBuf, i32, String) {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!("secret-rung-{}-{}", std::process::id(), SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let env = vec![("GIT_CONFIG_GLOBAL".into(), "/dev/null".into()), ("GIT_CONFIG_NOSYSTEM".into(), "1".into())].into_iter().collect();
        let repo = Repo { root: root.clone(), env };
        assert!(repo.git(&["init", "-q"]).ok());
        for (name, text) in files {
            let at = root.join(name);
            std::fs::create_dir_all(at.parent().unwrap()).unwrap();
            std::fs::write(at, text).unwrap();
        }
        assert!(repo.git(&["add", "-A"]).ok());
        let mut err = Vec::new();
        let rc = refuse(&repo, &fleetd_infra::regex::secret_patterns_default(), ADMIT_FILE, &mut err);
        let _ = std::fs::remove_dir_all(&root);
        (root, rc, String::from_utf8(err).unwrap())
    }

    /// A digest of a file in the same folder of the same commit passes; a token of the same shape, in the same file, is
    /// refused.
    #[test]
    fn a_checksum_of_the_file_beside_it_is_no_secret_and_a_token_there_is() {
        let rule = "{\"rule\": 1}\n";
        let digest = fleetd_infra::crypto::sha256_hex(rule.as_bytes());
        let token = fleetd_infra::crypto::sha256_hex(b"planted: no file holds this");
        let (_, rc, err) = staged(&[("x/RULE.json", rule), ("x/RULE.sha256", &format!("{digest}\n"))]);
        assert_eq!((rc, err.as_str()), (0, ""));
        for files in [
            vec![("x/RULE.json", rule.to_owned()), ("x/RULE.sha256", format!("{token}\n"))],
            vec![("x/RULE.json", rule.to_owned()), ("x/RULE.sha256", format!("{digest}\n{token}\n"))],
            // The file is elsewhere: nothing beside the line proves what it is.
            vec![("y/RULE.json", rule.to_owned()), ("x/RULE.sha256", format!("{digest}\n"))],
            vec![("x/RULE.sha256", format!("{digest}\n"))],
        ] {
            let named: Vec<(&str, &str)> = files.iter().map(|(n, t)| (*n, t.as_str())).collect();
            let (_, rc, err) = staged(&named);
            assert_eq!(rc, 1, "{named:?}");
            assert!(err.contains("x/RULE.sha256:") && err.contains("`sha256sum FILE > x/RULE.sha256`"), "{err}");
            assert!(!err.contains(&token) && !err.contains(&digest), "the value is never printed: {err}");
        }
    }

    // danger: secret: a key behind a NUL byte is committed unseen.
    #[test]
    fn a_key_after_an_early_nul_is_refused_and_a_file_too_big_to_look_at_is_named() {
        let key = format!("ghp_{}", "a1B2".repeat(9));
        let (_, rc, err) = staged(&[("a.bin", &format!("\0\x01\nx {key}\0\n"))]);
        assert!(rc == 1 && err.contains("REFUSED: a.bin:2 carries a github token-shaped value") && !err.contains(&key), "{err}");
        assert_eq!((staged(&[("a.bin", "\0\x01\nno key\n")]).1, staged(&[("a.bin", "\0")]).2.as_str()), (0, ""));
        let (_, rc, err) = staged(&[("big.bin", &"\0".repeat(16_000_001))]);
        assert!(rc == 0 && err.contains("WARN: not looked at: big.bin, 17 MB"), "{err}");
    }

    // danger: secret: a key written as the reason reaches the answer and the job's log.
    #[test]
    fn a_reason_that_looks_like_a_key_lets_nothing_through_and_is_not_repeated() {
        let line = format!("ghp_{}", "a1B2".repeat(9));
        let id = line_id(line.as_bytes());
        // Beside the line id its line is no key by the shapes: only the reason alone is.
        let reason = fleetd_infra::crypto::sha256_hex(b"planted as a reason");
        let (_, rc, err) = staged(&[("a.md", &line), (ADMIT_FILE, &format!("# why\n{id} {reason}\n"))]);
        assert!(rc == 1 && err.contains("REFUSED: a.md:1 ") && err.contains(".fab/secret-admit line 2 gives a reason that looks like a key: take it out"), "{rc}");
        assert!(!err.contains(&reason) && !err.contains(&line), "neither is repeated");
        let (_, rc, err) = staged(&[("a.md", &line), (ADMIT_FILE, &format!("{id} made up\n"))]);
        assert!(rc == 0 && err.contains("admitted by .fab/secret-admit:1: made up"), "{err}");
    }

    /// A merge's own files are those no parent holds: a token in the resolution is refused, and the file a parent
    /// brings whole is not read.
    // danger: secret: a token written while a merge is resolved.
    #[test]
    fn a_merge_is_read_where_it_differs_from_every_parent_and_a_token_there_is_refused() {
        let root = std::env::temp_dir().join(format!("secret-rung-merge-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let env = vec![("GIT_CONFIG_GLOBAL".into(), "/dev/null".into()), ("GIT_CONFIG_NOSYSTEM".into(), "1".into())];
        let repo = Repo { root: root.clone(), env };
        let git = |args: &[&str]| repo.git(&[&["-c", "user.name=Ann", "-c", "user.email=ann@example.com"], args].concat()).ok();
        let put = |name: &str, text: &str| std::fs::write(root.join(name), text).unwrap();
        let commit = |why: &str| assert!(git(&["add", "-A"]) && git(&["commit", "-q", "-m", why]), "{why}");
        let token = |of: &str| fleetd_infra::crypto::sha256_hex(of.as_bytes());
        assert!(git(&["init", "-q", "-b", "main"]));
        put("shared", "base\n");
        commit("base");
        assert!(git(&["checkout", "-q", "-b", "side"]));
        put("shared", "side\n");
        put("brought", &format!("{}\n", token("brought")));
        commit("side");
        assert!(git(&["checkout", "-q", "main"]));
        put("shared", "ours\n");
        commit("ours");
        assert!(!git(&["merge", "-q", "side"]), "the merge conflicts");
        put("shared", "ours\nside\n");
        assert!(git(&["add", "shared"]));
        let own = || {
            let staged = git::staged_entries(&repo).unwrap();
            assert_eq!(staged.len(), 2, "the merge stages both");
            git::own_entries(&repo, staged, &git::parents_or_head(&repo)).unwrap().iter().map(|e| git::rel(&e.path)).collect::<Vec<_>>()
        };
        let judge = || {
            let mut err = Vec::new();
            let rc = refuse(&repo, &fleetd_infra::regex::secret_patterns_default(), ADMIT_FILE, &mut err);
            (rc, String::from_utf8(err).unwrap())
        };
        assert_eq!(own(), ["shared"]);
        assert_eq!(judge(), (0, String::new()));
        put("shared", &format!("ours\n{}\n", token("resolved")));
        assert!(git(&["add", "shared"]));
        let (rc, err) = judge();
        assert!(rc == 1 && err.contains("REFUSED: shared:2 ") && !err.contains("brought"), "{err}");
        // A file a parent brings and the merge then changes is the merge's own again.
        put("shared", "ours\nside\n");
        put("brought", &format!("{}\n{}\n", token("brought"), token("added")));
        assert!(git(&["add", "-A"]));
        let (rc, err) = judge();
        assert!(rc == 1 && err.contains("REFUSED: brought:2 ") && !err.contains("brought:1 "), "{err}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The friction ledger keeps the first REFUSED line, cut at 240 characters: it names the place, the shape and the rewrite.
    #[test]
    fn the_first_refused_line_names_the_rewrite_for_the_language_it_is_in() {
        let body = "a1B2".repeat(12);
        let path = "crates/some-long-crate-name/tests/a_test_with_quite_a_long_name.rs";
        for (rel, line, want) in [
            (path, format!("let k = \"sk-ant-{body}\";"), "Split it: `concat!(\"sk-ant-\", \"REST\")`"),
            ("a.py", format!("K = \"AKIA{}\"", "Z".repeat(16)), "Split it: `\"AKIA\" + \"REST\"`"),
            ("a.sh", format!("k=ghp_{body}"), "Split it: `'ghp_''REST'`"),
            ("a.md", format!("ghp_{body}"), "WHY' >> .fab/secret-admit && git add .fab/secret-admit`"),
        ] {
            let (_, rc, err) = staged(&[(rel, &line)]);
            let first: String = err.lines().next().unwrap().split_once("REFUSED: ").unwrap().1.chars().take(240).collect();
            assert_eq!(rc, 1, "{err}");
            assert!(first.starts_with(&format!("{rel}:1 carries a")) && first.contains(want), "{first}");
            assert!(!err.contains(&body), "the value is never printed");
        }
        // The rewrite it names is one it lets through.
        let split = format!("let k = concat!(\"sk-ant-\", \"{body}\");");
        assert_eq!(staged(&[(path, &split)]).1, 0);
    }

    #[test]
    fn refused_secret_prints_before_admitted_lines() {
        let admitted_val = format!("gh{}{}", "p_", "a1B2".repeat(9));
        let refused_val = format!("gh{}{}", "p_", "c3D4".repeat(9));
        let lid = line_id(admitted_val.as_bytes());
        let (_, rc, err) = staged(&[
            (ADMIT_FILE, &format!("{lid} test fixture\n")),
            ("a.md", &format!("{admitted_val}\n{refused_val}\n")),
        ]);
        assert_eq!(rc, 1, "{err}");
        let refused_at = err.find("REFUSED:").unwrap_or_else(|| panic!("missing REFUSED:\n{err}"));
        let admitted_at = err.find("admitted, not refused:").unwrap_or_else(|| panic!("missing admitted, not refused:\n{err}"));
        assert!(refused_at < admitted_at, "REFUSED must precede admitted, not refused:\n{err}");
    }
}
