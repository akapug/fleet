
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;

use fleetd_infra::regex::Regex;

use super::git::{self, show, Repo, GITLINK};

pub const SKIP_ENV: &str = "FAB_SECRET_SKIP";
const TAG: &str = "[fab secret]";
const ADMIT_FILE: &str = ".fab/secret-admit";
const ADMIT_ID_LEN: usize = 12;

pub fn line_id(line: &[u8]) -> String {
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    fleetd_infra::crypto::sha256_hex(line)[..ADMIT_ID_LEN].to_uppercase()
}

pub fn staged_hits(repo: &Repo, pats: &[(String, Regex)]) -> Result<Vec<(String, usize, String, String)>, String> {
    let blobs = git::index_blobs(repo)?;
    let parents = git::parents_or_head(repo);
    let entries = git::own_entries(repo, git::staged_entries(repo)?, &parents)?;
    let oids = entries.iter().filter_map(|e| blobs.get(&e.path).filter(|(m, _)| m != GITLINK).map(|(_, o)| o.clone())).collect();
    let read = git::batch_blobs(repo, &oids)?;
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
        let ranges = git::diff_ranges(repo, e, &parents)?;
        found.retain(|(n, _, _)| ranges.as_ref().is_none_or(|r| r.iter().any(|(lo, hi)| lo <= n && n <= hi)));
        // A digest of a file this same index holds is worked out from that file, so it is no secret.
        let lines: Vec<&[u8]> = blob.split(|b| *b == b'\n').collect();
        if found.iter().any(|(n, _, _)| bare_digest(lines[n - 1]).is_some()) {
            let beside = digests_beside(repo, &blobs, &e.path)?;
            found.retain(|(n, _, _)| bare_digest(lines[n - 1]).is_none_or(|d| !beside.contains(&d)));
        }
        out.extend(found.into_iter().map(|(n, label, lid)| (git::rel(&e.path), n, label, lid)));
    }
    Ok(out)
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
        let out = way_out(rel, label, *label == "bare seat token", lid, &shown);
        let _ = writeln!(err, "{TAG} REFUSED: {}:{n} carries a {label}-shaped value (line id {lid}). {out}", show(rel.as_bytes()));
    }
    if refused.is_empty() {
        return 0;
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
}
