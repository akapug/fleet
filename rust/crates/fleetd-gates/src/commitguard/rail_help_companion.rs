//! Gen3 `land/pushhook/scanners/help_companion.py` (a760f49072), staged arm only.
//! Help and companions come from the index. The formatter is a presence flag,
//! never a source of code. Repair commands are diagnostic text only.

use super::git::{self, Repo};
use fleetd_infra::crypto::sha256_hex;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;

const FAB: &str = "fab/help/";
const FLEET: &str = "fleet/help/";
const GOLDENS: &str = "tests/fleet/fixtures/verb_help/";
const SNAPSHOT: &str = "tests/fab/fixtures/verb_help_snapshot.json";
const SPEC: &str = "tests/fab/fixtures/clean-install-verbs.json";
const RATCHET: &str = ".fab/retired-words.json";
const FORMATTER: &str = "scripts/help_lines.py";
const INDEX_CAP: usize = 2 * 1024 * 1024;
const BATCH_CAP: usize = 32 * 1024 * 1024;
const INDEX_ERROR: &str = "the index of this repository cannot be read";
const BLOB_ERROR: &str = "the staged blobs cannot be read";
const FIX: &str = "python3 fab/help_companion.py --fix";

type Findings = Vec<(String, String)>;
type Blobs<'a> = BTreeMap<&'a str, &'a str>;

pub(super) fn run_staged(repo: &Repo, err: &mut dyn Write) -> i32 {
    let mut repo = repo.original_objects();
    repo.env.extend([
        ("GIT_NO_LAZY_FETCH".into(), "1".into()),
        ("GIT_ALLOW_PROTOCOL".into(), String::new()),
    ]);
    report(inspect(&repo), err)
}

fn report(result: Result<Findings, String>, err: &mut dyn Write) -> i32 {
    let found = match result {
        Ok(found) if found.is_empty() => return 0,
        Ok(found) => found,
        Err(why) => {
            let _ = writeln!(err, "[fab help-companion] WARNING: {why} -- the staged help-companion check was NOT taken");
            return 0;
        }
    };
    let _ = writeln!(err, "[fab help-companion] REFUSED: this commit stages a help change without its companions (a help change owes the line format, the snapshot row and the clean-install debt rows in the SAME commit; tests.fab.test_verb_help_files and tests.fleet.test_verb_help_files refuse the same tree at land):");
    let mut named = BTreeSet::new();
    for (path, why) in found {
        let _ = writeln!(err, "  {path}: {why}");
        named.insert(path);
    }
    let names = named.into_iter().collect::<Vec<_>>().join(" ");
    let _ = writeln!(
        err,
        "Fix: {FIX} {names}, then `git add` {names} and the companions it names."
    );
    1
}

fn read(
    repo: &Repo,
    args: &[&str],
    input: Option<&[u8]>,
    cap: usize,
    why: &str,
) -> Result<Vec<u8>, String> {
    let mut argv = vec![
        "--no-optional-locks",
        "-c",
        "core.fsmonitor=false",
        "-c",
        "core.hooksPath=/dev/null",
        "--literal-pathspecs",
    ];
    argv.extend_from_slice(args);
    let out = repo.git_read(&argv, input, &[], cap);
    // A capped child can still exit zero with just a prefix of its output.
    if !out.ok() || out.out.len() >= cap || out.err.len() >= cap {
        return Err(why.into());
    }
    Ok(out.out)
}

fn records(bytes: &[u8]) -> Result<std::borrow::Cow<'_, str>, String> {
    if !bytes.is_empty() && !bytes.ends_with(b"\0") {
        return Err(INDEX_ERROR.into());
    }
    // Gen3 decodes paths with replacement; blob contents are strict UTF-8.
    Ok(String::from_utf8_lossy(bytes))
}

fn verb<'a>(path: &'a str, dir: &str) -> Option<&'a str> {
    let name = path.strip_prefix(dir)?.strip_suffix(".txt")?;
    (!name.contains('/')).then_some(name)
}

fn inspect(repo: &Repo) -> Result<Findings, String> {
    // No rename folding: both a deleted verb and its replacement owe companions.
    let paths = read(
        repo,
        &[
            "diff",
            "--cached",
            "--name-only",
            "-z",
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
            "--ignore-submodules=none",
            "--",
            FAB,
            FLEET,
        ],
        None,
        INDEX_CAP,
        INDEX_ERROR,
    )?;
    let mut fab = Vec::new();
    let mut fleet = Vec::new();
    let paths = records(&paths)?;
    for path in paths.split_terminator('\0') {
        if let Some(name) = verb(path, FAB) {
            fab.push((path, name));
        } else if let Some(name) = verb(path, FLEET) {
            fleet.push((path, format!("{GOLDENS}{name}.json")));
        }
    }
    if fab.is_empty() && fleet.is_empty() {
        return Ok(Vec::new());
    }
    // Fixed directory pathspecs keep argv bounded even for a bulk edit. Only
    // entries actually needed below participate in the stage and blob checks.
    let mut args = vec!["ls-files", "--stage", "--full-name", "-z", "--"];
    let mut need = BTreeSet::new();
    if !fab.is_empty() {
        args.extend([FAB, SNAPSHOT, SPEC, RATCHET]);
        need.extend([SNAPSHOT, SPEC, RATCHET]);
        need.extend(fab.iter().map(|(path, _)| *path));
    }
    if !fleet.is_empty() {
        args.extend([FLEET, GOLDENS]);
        for (path, golden) in &fleet {
            need.extend([*path, golden.as_str()]);
        }
    }
    let index = read(repo, &args, None, INDEX_CAP, INDEX_ERROR)?;
    let mut held = BTreeMap::new();
    let index = records(&index)?;
    for row in index.split_terminator('\0') {
        let (meta, path) = row.split_once('\t').ok_or(INDEX_ERROR)?;
        if !need.contains(path) {
            continue;
        }
        let mut fields = meta.split(' ');
        let (Some(_), Some(oid), Some(stage), None) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            return Err(INDEX_ERROR.into());
        };
        if !matches!(oid.len(), 40 | 64) || !oid.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(INDEX_ERROR.into());
        }
        if stage != "0" || held.insert(path, oid).is_some() {
            return Err(format!("unmerged entry: {}", git::show(path.as_bytes())));
        }
    }
    if held.is_empty() {
        return Ok(Vec::new());
    }
    let input: String = held.values().map(|oid| format!("{oid}\n")).collect();
    let batch = read(
        repo,
        &["cat-file", "--batch"],
        Some(input.as_bytes()),
        BATCH_CAP,
        BLOB_ERROR,
    )?;
    let blobs = parse_batch(held, &batch)?;
    let mut found = Vec::new();
    if let Some(snapshot) = blobs.get(SNAPSHOT) {
        // Gen3 load_help_lines uses os.path.isfile, not the contents of the
        // script or its index entry. Its inlined decoder is the identity.
        fab_findings(
            &fab,
            snapshot,
            &blobs,
            repo.root.join(FORMATTER).is_file(),
            &mut found,
        )?;
    }
    for (path, golden) in fleet {
        if let Some(why) = fleet_finding(
            path,
            &golden,
            blobs.get(path).copied(),
            blobs.get(golden.as_str()).copied(),
        ) {
            found.push((git::show(path.as_bytes()), why));
        }
    }
    Ok(found)
}

fn parse_batch<'a>(
    held: BTreeMap<&'a str, &str>,
    mut bytes: &'a [u8],
) -> Result<Blobs<'a>, String> {
    let mut blobs = BTreeMap::new();
    for (path, oid) in held {
        let end = bytes.iter().position(|b| *b == b'\n').ok_or(BLOB_ERROR)?;
        let size = std::str::from_utf8(&bytes[..end])
            .ok()
            .and_then(|line| line.strip_prefix(oid)?.strip_prefix(" blob "))
            .and_then(|s| s.parse().ok())
            .ok_or(BLOB_ERROR)?;
        let (body, tail) = bytes[end + 1..].split_at_checked(size).ok_or(BLOB_ERROR)?;
        bytes = tail.strip_prefix(b"\n").ok_or(BLOB_ERROR)?;
        blobs.insert(path, std::str::from_utf8(body).map_err(|e| e.to_string())?);
    }
    if !bytes.is_empty() {
        return Err(BLOB_ERROR.into());
    }
    Ok(blobs)
}

fn source_body(text: &str) -> &str {
    if text.starts_with("@help ") {
        text.split_once('\n').map_or("", |(_, body)| body)
    } else {
        text
    }
}

fn fleet_finding(
    path: &str,
    golden: &str,
    text: Option<&str>,
    body: Option<&str>,
) -> Option<String> {
    let path = git::show(path.as_bytes());
    let golden = git::show(golden.as_bytes());
    let Some(body) = body else {
        return text.map(|_| format!("{path} has no golden {golden}; write it with: {FIX} {path}"));
    };
    let value = match serde_json::from_str::<Value>(body) {
        Ok(value) => value,
        Err(e) => return Some(format!("golden {golden} is not JSON ({e})")),
    };
    let Some(text) = text else {
        return Some(format!(
            "{path} is deleted but its golden {golden} is still staged; git rm it"
        ));
    };
    if value
        .as_str()
        .is_some_and(|s| source_body(text).strip_suffix('\n') == Some(s))
    {
        return None;
    }
    Some(format!(
        "golden {golden} disagrees with {path}; rewrite it with: {FIX} {path}"
    ))
}

fn in_line_format(text: &str) -> bool {
    // Gen3 compares the normalized body plus one LF to the *original* text.
    let body = source_body(text);
    let body = body.strip_suffix('\n').unwrap_or(body);
    let normalized = body.replace("\r\n", "\n");
    text.strip_suffix('\n') == Some(normalized.trim_end_matches('\n'))
}

fn row_matches(text: &str, row: &Value) -> Result<bool, String> {
    let Some(row) = row.as_array() else {
        return Ok(false);
    };
    let lines = row
        .iter()
        .map(|v| v.as_str().ok_or("snapshot row contains a non-string line"))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(source_body(text).strip_suffix('\n') == Some(lines.join("\n").as_str()))
}

fn fab_findings(
    paths: &[(&str, &str)],
    snapshot: &str,
    blobs: &Blobs<'_>,
    formatter: bool,
    found: &mut Findings,
) -> Result<(), String> {
    let snapshot = match serde_json::from_str::<Value>(snapshot) {
        Ok(value) => value,
        Err(e) => {
            found.push((
                SNAPSHOT.into(),
                format!("the staged snapshot is not JSON ({e})"),
            ));
            return Ok(());
        }
    };
    let (spec, ledger) = match (blobs.get(SPEC), blobs.get(RATCHET)) {
        (Some(spec), Some(ledger)) => (
            serde_json::from_str::<Value>(spec).map_err(|e| e.to_string())?,
            serde_json::from_str::<Value>(ledger).map_err(|e| e.to_string())?,
        ),
        _ => (Value::Null, Value::Null),
    };
    let sites = help_sites(&spec)?;
    for &(path, name) in paths {
        let text = blobs.get(path).copied();
        let path = git::show(path.as_bytes());
        let mut add = |why| found.push((path.clone(), why));
        if formatter && text.is_some_and(|s| !in_line_format(s)) {
            add(format!(
                "not in the line format; reflow it and restate its snapshot row with: {FIX} {path}"
            ));
            continue;
        }
        let row = snapshot
            .as_object()
            .ok_or("the staged snapshot is not an object")?
            .get(name)
            .filter(|v| !v.is_null());
        let verb = git::show(name.as_bytes());
        match (text, row) {
            (None, Some(_)) => add(format!("{path} is deleted but {SNAPSHOT} still holds a '{verb}' row; drop the row")),
            (Some(_), None) => add(format!("{SNAPSHOT} holds no '{verb}' row; add it with: {FIX} {path}")),
            (Some(text), Some(row)) if !row_matches(text, row)? => add(format!("the '{verb}' row of {SNAPSHOT} disagrees with {path}; restate it with: {FIX} {path}")),
            _ => {}
        }
        let Some(&site) = sites.get(name) else {
            continue;
        };
        if ledger.is_null() || (text.is_some() && !formatter) {
            continue;
        }
        let want: Vec<_> = install_debt(text, &ledger)?.into_iter().map(Some).collect();
        let have = recorded_debt(site, &ledger)?;
        if want != have {
            // Equality is ordered, but the reported difference counts absent rows.
            let absent = |a: &[Option<Debt>], b: &[Option<Debt>]| {
                let set: BTreeSet<_> = b.iter().collect();
                a.iter().filter(|r| !set.contains(*r)).count()
            };
            let differ = absent(&want, &have) + absent(&have, &want);
            let site = git::show(site.as_bytes());
            add(format!("the '{site}' clean-install rows of {RATCHET} do not key the lines `fab {verb} --help` now prints ({} recorded, {} printed, {differ} differ); re-key them with: {FIX} {path}", have.len(), want.len()));
        }
    }
    Ok(())
}

fn help_sites(spec: &Value) -> Result<BTreeMap<&str, &str>, String> {
    let mut sites = BTreeMap::new();
    if spec.is_null() || spec.as_array().is_some_and(Vec::is_empty) {
        return Ok(sites);
    }
    let spec = spec
        .as_object()
        .ok_or("the clean-install spec is not an object")?;
    let Some(verbs) = spec.get("verbs") else {
        return Ok(sites);
    };
    for row in verbs
        .as_array()
        .ok_or("the clean-install verbs are not an array")?
    {
        let (Some(argv), Some(id)) = (row["argv"].as_array(), row["id"].as_str()) else {
            continue;
        };
        let name = match argv.as_slice() {
            [name, help] if help == "--help" => name,
            [name, help, full] if help == "--help" && full == "--full" => name,
            _ => continue,
        };
        if let Some(name) = name.as_str() {
            sites.insert(name, id);
        }
    }
    Ok(sites)
}

// Within one site's stdout rows only the line, its digest and count vary.
// Don't copy a potentially large site id once per printed line.
type Debt = (String, String, u64);

fn recorded_debt(site: &str, ledger: &Value) -> Result<Vec<Option<Debt>>, String> {
    let sites = ledger["clean_install"]["sites"]
        .as_array()
        .ok_or("the clean-install ledger has no sites array")?;
    let mut rows = Vec::new();
    for row in sites {
        if row.get(0).ok_or("missing clean-install site id")? != site {
            continue;
        }
        let stream = row[1].as_str().ok_or("missing clean-install stream")?;
        if let Some(line) = stream.strip_prefix("stdout:") {
            // A malformed stdout row is still recorded, but can never match.
            let debt = match (row[2].as_str(), row[3].as_str(), row[4].as_u64()) {
                (Some("output"), Some(hash), Some(n)) if row.get(5).is_none() => {
                    Some((line.into(), hash.into(), n))
                }
                _ => None,
            };
            rows.push(debt);
        }
    }
    Ok(rows)
}

fn fold(s: &str) -> String {
    // Lowercase first so both forms of sharp s expand alike. Keep dotless
    // i distinct under the default (non-Turkic) fold.
    let mut out = String::new();
    for c in s.chars().flat_map(char::to_lowercase) {
        if c == 'ı' {
            out.push(c);
        } else {
            out.extend(c.to_uppercase());
        }
    }
    out
}

fn install_debt(text: Option<&str>, ledger: &Value) -> Result<Vec<Debt>, String> {
    let Some(text) = text else {
        return Ok(Vec::new());
    };
    let words = ledger["policy"]["words"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|w| w.as_str().map(fold).ok_or("a retired word is not a string"))
        .collect::<Result<Vec<_>, _>>()?;
    if words.is_empty() {
        return Ok(Vec::new());
    }
    let body = source_body(text);
    let printed = format!("fab {}", body.strip_suffix('\n').unwrap_or(body)).replace("\r\n", "\n");
    let mut counts = BTreeMap::new();
    for line in printed.split_terminator([
        '\n', '\r', '\x0b', '\x0c', '\x1c', '\x1d', '\x1e', '\u{85}', '\u{2028}', '\u{2029}',
    ]) {
        let folded = fold(line);
        if words.iter().any(|w| folded.contains(w)) {
            *counts.entry(line).or_insert(0u64) += 1;
        }
    }
    Ok(counts
        .into_iter()
        .map(|(line, count)| (line.to_owned(), sha256_hex(line.as_bytes()), count))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    const PAGE: &str = "fab/help/demo.txt";
    const OTHER: &str = "fleet/help/other.txt";
    const GOLDEN: &str = "tests/fleet/fixtures/verb_help/other.json";
    const HELP_SPEC: &str = r#"{"verbs":[{"id":"demo-help","argv":["demo","--help","--full"]}]}"#;
    const ABC: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    // Synthetic objects and index only: no commits, hook installation, or
    // worktree staging. Pin fixture writes to this scratch repository.
    struct Fixture(Repo);

    impl Fixture {
        fn new() -> Self {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let dir = std::env::temp_dir().join(format!("rail-help-{}-{now}", std::process::id()));
            fs::create_dir(&dir).unwrap();
            let mut repo = Repo::at(dir);
            repo.env = [
                ("GIT_CONFIG_GLOBAL", "/dev/null"),
                ("GIT_CONFIG_NOSYSTEM", "1"),
                ("GIT_CONFIG_COUNT", "0"),
                ("GIT_DIR", ".git"),
                ("GIT_WORK_TREE", "."),
                ("GIT_INDEX_FILE", ".git/index"),
                ("GIT_ALLOW_PROTOCOL", ""),
            ]
            .map(|(k, v)| (k.into(), v.into()))
            .to_vec();
            let f = Self(repo);
            f.git(
                &["init", "--quiet", "--template=", "--object-format=sha256"],
                None,
            );
            f
        }

        fn git(&self, args: &[&str], input: Option<&[u8]>) -> String {
            let mut argv = vec![
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "core.fsmonitor=false",
            ];
            argv.extend_from_slice(args);
            let out = self.0.git_read(
                &argv,
                input,
                &[
                    "GIT_COMMON_DIR",
                    "GIT_OBJECT_DIRECTORY",
                    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
                ],
                65536,
            );
            assert!(out.ok(), "git {args:?}: {}", out.err_text());
            out.text().trim().to_owned()
        }

        fn stage(&self, path: &str, text: &str) {
            let oid = self.git(&["hash-object", "-w", "--stdin"], Some(text.as_bytes()));
            self.git(
                &["update-index", "-z", "--index-info"],
                Some(format!("100644 {oid} 0\t{path}\0").as_bytes()),
            );
        }

        fn check(&self, expected: i32) -> String {
            let mut err = Vec::new();
            let code = super::super::rail_staged::invoke(
                &self.0,
                "help-companion",
                &["--staged".into()],
                &mut Vec::new(),
                &mut err,
            );
            let msg = String::from_utf8(err).unwrap();
            assert_eq!(code, expected, "{msg}");
            msg
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0.root);
        }
    }

    #[test]
    fn direct_help_only_adopter_and_staged_golden() {
        let f = Fixture::new();
        f.stage("fleet/help/nested/demo.txt", "ignored");
        f.stage("fleet/help/other.md", "ignored");
        assert_eq!(f.check(0), "");
        f.stage(PAGE, "no snapshot in this tree");
        assert_eq!(f.check(0), "");
        f.stage(OTHER, "@help catalog\nactual\n");
        assert!(f
            .check(1)
            .contains(&format!("{OTHER} has no golden {GOLDEN}")));
        f.stage(GOLDEN, "{");
        assert!(f.check(1).contains(&format!("golden {GOLDEN} is not JSON")));
        f.stage(GOLDEN, r#""old""#);
        fs::create_dir_all(f.0.root.join(GOLDENS)).unwrap();
        fs::write(f.0.root.join(GOLDEN), r#""actual""#).unwrap();
        assert!(f
            .check(1)
            .contains(&format!("golden {GOLDEN} disagrees with {OTHER}")));
        f.stage(GOLDEN, r#""actual""#);
        fs::write(f.0.root.join(GOLDEN), "broken").unwrap();
        assert_eq!(f.check(0), "");
    }

    #[test]
    fn fab_format_precedes_snapshot_and_debt_and_never_loads_script() {
        let f = Fixture::new();
        f.stage(PAGE, "@help catalog\nfirst\nabc\n");
        f.stage(SNAPSHOT, "{");
        assert!(f
            .check(1)
            .contains(&format!("{SNAPSHOT}: the staged snapshot is not JSON")));
        f.stage(SNAPSHOT, "{}");
        assert!(f.check(1).contains("holds no 'demo' row"));
        f.stage(SNAPSHOT, r#"{"demo":["first","abc"]}"#);
        f.stage(SPEC, HELP_SPEC);
        f.stage(
            RATCHET,
            r#"{"policy":{"words":["ABC"]},"clean_install":{"sites":[]}}"#,
        );
        assert_eq!(f.check(0), "");
        fs::create_dir(f.0.root.join("scripts")).unwrap();
        fs::write(f.0.root.join(FORMATTER), b"not a program\xff").unwrap();
        for text in [
            "@help catalog\nfirst\nabc\n",
            "first\r\nabc\n",
            "old\n\n",
            "old",
        ] {
            f.stage(PAGE, text);
            let msg = f.check(1);
            assert!(msg.contains("not in the line format"));
            assert!(!msg.contains("disagrees") && !msg.contains("recorded"));
        }
        f.stage(PAGE, "first\nabc\nabc\n");
        let msg = f.check(1);
        assert!(msg.starts_with("[fab help-companion] REFUSED: "));
        assert!(msg.contains("the 'demo' row of"));
        assert!(msg.contains("0 recorded, 1 printed, 1 differ"));
        assert!(msg.ends_with(&format!(
            "Fix: {FIX} {PAGE}, then `git add` {PAGE} and the companions it names.\n"
        )));
        f.stage(SNAPSHOT, r#"{"demo":["first","abc","abc"]}"#);
        for count in [1, 2] {
            let ledger = json!({"policy":{"words":["ABC"]},"clean_install":{"sites":[
                ["other","stdout:abc"], ["demo-help","stderr:abc"],
                ["demo-help","stdout:abc","output",ABC,count]
            ]}});
            f.stage(RATCHET, &ledger.to_string());
            if count == 1 {
                assert!(f.check(1).contains("1 recorded, 1 printed, 2 differ"));
            } else {
                assert_eq!(f.check(0), "");
            }
        }
    }

    #[test]
    fn deleted_help_still_owes_row_and_stdout_removal_without_formatter() {
        let ledger = json!({"clean_install":{"sites":[["demo-help","stdout:abc","output",ABC,2]]}})
            .to_string();
        let blobs = Blobs::from([(SPEC, HELP_SPEC), (RATCHET, ledger.as_str())]);
        let mut found = Vec::new();
        fab_findings(
            &[(PAGE, "demo")],
            r#"{"demo":["old"]}"#,
            &blobs,
            false,
            &mut found,
        )
        .unwrap();
        assert_eq!(found.len(), 2);
        assert!(found[0]
            .1
            .contains("still holds a 'demo' row; drop the row"));
        assert!(found[1].1.contains("1 recorded, 0 printed, 1 differ"));
        assert!(fleet_finding(OTHER, GOLDEN, None, Some(r#""old""#))
            .unwrap()
            .contains("git rm it"));
        assert_eq!(fleet_finding(OTHER, GOLDEN, None, None), None);
        let mut clean = Vec::new();
        fab_findings(&[(PAGE, "demo")], "{}", &Blobs::new(), false, &mut clean).unwrap();
        assert!(clean.is_empty());
    }

    #[test]
    fn sites_prefix_sorting_and_splitlines_match_printed_output() {
        let spec = json!({"verbs":[
            {"argv":["demo","--help"],"id":"first"},
            {"argv":["demo","--help","--full"],"id":"last"},
            {"argv":["other","--help"],"id":"other-help"},
            {"argv":["skip","--full","--help"],"id":"skip"},
            {"argv":[],"id":"skip"}, null
        ]});
        assert_eq!(
            help_sites(&spec).unwrap(),
            BTreeMap::from([("demo", "last"), ("other", "other-help")])
        );
        let ledger = json!({"policy":{"words":["FAB DEMO", "strasse", "ABC"]}});
        let rows = install_debt(Some("demo\nabc\u{2028}Straße\nabc\n"), &ledger).unwrap();
        assert_eq!(
            rows,
            vec![
                ("Straße".into(), sha256_hex("Straße".as_bytes()), 1),
                ("abc".into(), ABC.into(), 2),
                ("fab demo".into(), sha256_hex(b"fab demo"), 1),
            ]
        );
    }

    #[test]
    fn missing_or_unmerged_golden_object_is_not_an_absent_golden() {
        let f = Fixture::new();
        f.stage(OTHER, "demo\n");
        let missing = "1".repeat(64);
        f.git(
            &["update-index", "-z", "--index-info"],
            Some(format!("100644 {missing} 0\t{GOLDEN}\0").as_bytes()),
        );
        assert!(f.check(0).contains(BLOB_ERROR));
        f.git(&["update-index", "--force-remove", "--", GOLDEN], None);
        let oid = f.git(&["hash-object", "-w", "--stdin"], Some(br#""demo""#));
        f.git(
            &["update-index", "-z", "--index-info"],
            Some(format!("100644 {oid} 2\t{GOLDEN}\0").as_bytes()),
        );
        assert!(f.check(0).contains(&format!("unmerged entry: {GOLDEN}")));
    }

    #[test]
    fn unreadable_inputs_warn_and_truncated_reads_are_not_deletions() {
        let f = Fixture::new();
        f.stage(PAGE, "demo\n");
        f.stage(SNAPSHOT, "{}");
        f.stage(SPEC, "{");
        f.stage(RATCHET, "{}");
        let msg = f.check(0);
        assert!(msg.starts_with("[fab help-companion] WARNING: "));
        assert!(msg.ends_with(" -- the staged help-companion check was NOT taken\n"));
        assert!(read(&f.0, &["ls-files", "-z"], None, 4, INDEX_ERROR).is_err());
        assert!(records(b"fab/help/demo.txt").is_err());
        let held = BTreeMap::from([(PAGE, "oid")]);
        for frame in [
            "oid missing\n",
            "oid blob 3\nab",
            "oid blob 3\nabc",
            "other blob 3\nabc\n",
        ] {
            assert!(parse_batch(held.clone(), frame.as_bytes()).is_err());
        }
        assert!(parse_batch(held, b"oid blob 1\n\xff\n").is_err());
    }
}
