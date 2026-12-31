
use super::git::{self, batch_step, BatchStep, Repo};
use fleetd_infra::crypto::{sha1_hex, sha256_hex};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;

const MANIFEST: &str = "runner.manifest.json";
const SCHEMA: &str = "fabric.runner-source/2";
const MEMBERS: &str = "files";
const CLOSURE: [&str; 2] = ["runner/bin", "runner/test"];
const DERIVED: [(&str, &str, &str, bool); 2] = [
    (
        "runner/bin/fab-gc",
        "runner/bin/fab-slot-queue",
        "GC_SORTED_SOURCE_SHA",
        false,
    ),
    (
        "runner/bin/fab",
        "runner/bin/fab_input.py",
        "MOVE_CENSUS_SUPPLIER_SHA",
        true,
    ),
];
const INDEX_CAP: usize = 2 * 1024 * 1024;
const MANIFEST_CAP: usize = 2 * 1024 * 1024;
const BATCH_CAP: usize = 32 * 1024 * 1024;

#[derive(Debug, PartialEq, Eq)]
pub struct Finding {
    pub path: String,
    pub why: String,
    /// The file the standalone repin would write for this finding.
    pub writer: &'static str,
}

#[derive(Debug, PartialEq, Eq)]
pub enum StagedState {
    Clean,
    Refused(Vec<Finding>),
    Unreadable(String),
}

/// Check the repository at its worktree root. No touched runner path or no
/// staged manifest is a silent pass; unreadable inputs are not a clean check.
pub fn staged_state(repo: &Repo) -> StagedState {
    let mut repo = repo.original_objects();
    // A missing object in a partial clone is unreadable, not a fetch ticket.
    repo.env.extend([
        ("GIT_NO_LAZY_FETCH".into(), "1".into()),
        ("GIT_ALLOW_PROTOCOL".into(), String::new()),
    ]);
    match inspect(&repo) {
        Ok(found) if found.is_empty() => StagedState::Clean,
        Ok(found) => StagedState::Refused(found),
        Err(why) => StagedState::Unreadable(why),
    }
}

/// The source rung's exit contract: an incomplete check warns and stands
/// down, a known disagreement refuses, and a clean check says nothing.
pub fn run_staged(repo: &Repo, err: &mut dyn Write) -> i32 {
    match staged_state(repo) {
        StagedState::Clean => 0,
        StagedState::Unreadable(why) => {
            let _ = writeln!(
                err,
                "[fab runner-manifest] WARNING: {why} -- the staged runner-manifest check was NOT taken"
            );
            0
        }
        StagedState::Refused(found) => {
            let _ = writeln!(
                err,
                "[fab runner-manifest] REFUSED: the staged {MANIFEST} does not pin the runner closure this commit stages."
            );
            for Finding { path, why, .. } in found {
                let _ = writeln!(err, "  {}: {why}", git::show(path.as_bytes()));
            }
            1
        }
    }
}

struct Entry {
    mode: String,
    oid: String,
}

type Closure = BTreeMap<String, Entry>;

fn inspect(repo: &Repo) -> Result<Vec<Finding>, String> {
    let paths = read(
        repo,
        &[
            "--literal-pathspecs",
            "diff",
            "--cached",
            "--name-only",
            "-z",
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
            "--ignore-submodules=none",
            "--",
            CLOSURE[0],
            CLOSURE[1],
            MANIFEST,
        ],
        None,
        INDEX_CAP,
        "the index of this repository cannot be read",
    )?;
    if records(&paths)?.next().is_none() {
        return Ok(Vec::new());
    }

    let rows = read_index(
        repo,
        &[MANIFEST],
        "the staged manifest entry cannot be listed",
    )?;
    let mut manifest = None;
    for row in records(&rows)? {
        let (meta, path) = split_entry(row)?;
        if path != MANIFEST {
            continue;
        }
        let (entry, stage) = index_entry(meta)?;
        if stage != "0" || manifest.replace(entry).is_some() {
            return Err(format!("unmerged staged manifest: {MANIFEST}"));
        }
    }
    let Some(entry) = manifest else {
        return Ok(Vec::new());
    };
    let text = read(
        repo,
        &["cat-file", "blob", &entry.oid],
        None,
        MANIFEST_CAP,
        "cannot read the staged runner.manifest.json",
    )?;
    let manifest: Value =
        serde_json::from_slice(text.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&text))
            .map_err(|err| format!("the staged {MANIFEST} is not JSON ({err})"))?;
    if manifest.get("schema").and_then(Value::as_str) != Some(SCHEMA) {
        return Err(format!("the staged {MANIFEST} is not schema {SCHEMA}"));
    }

    let rows = read_index(repo, &CLOSURE, "the staged runner closure cannot be listed")?;
    let mut held = Closure::new();
    for row in records(&rows)? {
        let (meta, path) = split_entry(row)?;
        let (entry, stage) = index_entry(meta)?;
        if stage != "0" || held.insert(path.to_owned(), entry).is_some() {
            return Err(format!(
                "unmerged source path: {}",
                git::show(path.as_bytes())
            ));
        }
    }
    let named = manifest
        .get(MEMBERS)
        .and_then(Value::as_object)
        .ok_or_else(|| format!("{MANIFEST} carries no '{MEMBERS}' member map"))?;

    // Ask only for the objects findings actually needs. Unnamed, non-derived
    // members are already findings, even when their object cannot be read.
    let mut want: BTreeSet<&str> = held
        .iter()
        .filter(|(p, _)| named.contains_key(*p))
        .map(|(_, entry)| entry.oid.as_str())
        .collect();
    for (client, supplier, _, _) in DERIVED {
        if let Some(entry) = held.get(client) {
            want.insert(&entry.oid);
            if let Some(entry) = held.get(supplier) {
                want.insert(&entry.oid);
            }
        }
    }
    let mut batch = Vec::new();
    if !want.is_empty() {
        let input: String = want.iter().map(|oid| format!("{oid}\n")).collect();
        batch = read(
            repo,
            &["cat-file", "--batch"],
            Some(input.as_bytes()),
            BATCH_CAP,
            "cannot read the staged runner blobs within the read bound",
        )?;
    }
    let blobs = batch_blobs(&batch, want)?;
    findings(named, &held, |path| {
        blobs.get(held[path].oid.as_str()).ok_or_else(|| {
            format!(
                "cannot read the staged blob of {}",
                git::show(path.as_bytes())
            )
        })
    })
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
    ];
    argv.extend_from_slice(args);
    let out = repo.git_read(&argv, input, &[], cap);
    // The capped primitive can return a successful command with a full buffer.
    // Never recognize a prefix of a Git reply as the whole index or blob.
    if !out.ok() || out.out.len() >= cap || out.err.len() >= cap {
        return Err(why.to_owned());
    }
    Ok(out.out)
}

fn read_index(repo: &Repo, paths: &[&str], why: &str) -> Result<Vec<u8>, String> {
    let mut args = vec![
        "--literal-pathspecs",
        "ls-files",
        "--full-name",
        "--stage",
        "-z",
        "--",
    ];
    args.extend_from_slice(paths);
    read(repo, &args, None, INDEX_CAP, why)
}

fn records(bytes: &[u8]) -> Result<impl Iterator<Item = &[u8]>, String> {
    if !bytes.is_empty() && !bytes.ends_with(b"\0") {
        return Err("incomplete staged path list".into());
    }
    Ok(bytes
        .split_inclusive(|byte| *byte == 0)
        .map(|row| &row[..row.len() - 1]))
}

fn split_entry(row: &[u8]) -> Result<(&str, &str), String> {
    std::str::from_utf8(row)
        .ok()
        .and_then(|text| text.split_once('\t'))
        .filter(|(_, path)| !path.is_empty())
        .ok_or_else(|| "unreadable staged index entry".into())
}

fn index_entry(meta: &str) -> Result<(Entry, &str), String> {
    let mut parts = meta.splitn(3, ' ');
    match (parts.next(), parts.next(), parts.next()) {
        (Some(mode), Some(oid), Some(stage))
            if octal_mode(mode)
                && (lower_hex(oid, 40) || lower_hex(oid, 64))
                && matches!(stage, "0" | "1" | "2" | "3") =>
        {
            Ok((
                Entry {
                    mode: mode.into(),
                    oid: oid.into(),
                },
                stage,
            ))
        }
        _ => Err("unreadable staged index entry".into()),
    }
}

struct Blob<'a> {
    bytes: &'a [u8],
    pin: String,
}

impl<'a> Blob<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        // The manifest always pins Git's SHA-1 framing, even in a SHA-256 repo.
        let mut framed = format!("blob {}\0", bytes.len()).into_bytes();
        framed.extend_from_slice(bytes);
        Self {
            bytes,
            pin: sha1_hex(&framed),
        }
    }
}

fn batch_blobs<'a>(
    bytes: &'a [u8],
    want: BTreeSet<&'a str>,
) -> Result<BTreeMap<&'a str, Blob<'a>>, String> {
    let invalid = || "incomplete or malformed staged blob batch".to_owned();
    let mut found = BTreeMap::new();
    let mut at = 0usize;
    for oid in want {
        match batch_step(bytes, at).map_err(|_| invalid())? {
            BatchStep::Record {
                oid: field,
                kind,
                body,
                next,
            } => {
                // The old read demanded a UTF-8 header line. The oid field must
                // equal `oid` anyway, and a parsed size field is ASCII digits,
                // so only `kind` still needs the check.
                if field != oid.as_bytes() {
                    return Err(invalid());
                }
                let kind = std::str::from_utf8(kind).map_err(|_| invalid())?;
                if kind == "blob" {
                    found.insert(oid, Blob::new(body));
                }
                at = next;
            }
            BatchStep::Line { head, next } => {
                let line = std::str::from_utf8(head).map_err(|_| invalid())?;
                let rest = line
                    .strip_prefix(oid)
                    .and_then(|h| h.strip_prefix(' '))
                    .ok_or_else(invalid)?;
                // Every other bare header line failed the old kind/size split.
                if rest != "missing" {
                    return Err(invalid());
                }
                at = next;
            }
        }
    }
    if at != bytes.len() {
        return Err(invalid());
    }
    Ok(found)
}

fn findings<'a>(
    named: &Map<String, Value>,
    held: &Closure,
    body: impl Fn(&str) -> Result<&'a Blob<'a>, String>,
) -> Result<Vec<Finding>, String> {
    let mut out = Vec::new();
    let mut add = |path: &str, why, writer| {
        out.push(Finding {
            path: path.into(),
            why,
            writer,
        })
    };
    for path in held.keys().filter(|p| !named.contains_key(*p)) {
        add(
            path,
            format!("staged but not named in {MANIFEST}"),
            MANIFEST,
        );
    }
    let mut paths: Vec<_> = named.keys().collect();
    // serde_json may keep insertion order when the workspace enables preserve_order.
    paths.sort_unstable();
    for path in paths.iter().filter(|p| !held.contains_key(**p)) {
        add(
            path,
            format!("named in {MANIFEST} but not staged"),
            MANIFEST,
        );
    }
    for path in paths.into_iter().filter(|p| held.contains_key(*p)) {
        let blob = body(path)?;
        let entry = &named[path];
        for (pin, staged) in [
            ("blob", blob.pin.as_str()),
            ("mode", held[path].mode.as_str()),
        ] {
            let value = entry.get(pin);
            if value.and_then(Value::as_str) != Some(staged) {
                // A malformed pin can be arbitrary runner text; do not echo it.
                let previous = match value {
                    None | Some(Value::Null) => "None",
                    Some(Value::String(s))
                        if pin == "mode" && octal_mode(s)
                            || pin == "blob" && (lower_hex(s, 40) || lower_hex(s, 64)) =>
                    {
                        s
                    }
                    _ => "<invalid pin>",
                };
                add(
                    path,
                    format!("{pin} pinned {previous}, staged {staged}"),
                    MANIFEST,
                );
            }
        }
    }
    for (client, supplier, name, quoted) in DERIVED {
        if !held.contains_key(client) {
            continue;
        }
        let text = String::from_utf8_lossy(body(client)?.bytes);
        let mut lines = text
            .split([
                '\n', '\r', '\x0b', '\x0c', '\x1c', '\x1d', '\x1e', '\u{85}', '\u{2028}',
                '\u{2029}',
            ])
            .filter_map(|line| line.strip_prefix(name)?.strip_prefix('='));
        let first = lines.next();
        let count = usize::from(first.is_some()) + lines.count();
        if !held.contains_key(supplier) {
            if !quoted || count != 0 {
                add(
                    client,
                    format!("{name} pins {supplier}, which this commit does not stage"),
                    client,
                );
            }
            continue;
        }
        let want = sha256_hex(body(supplier)?.bytes);
        let value = if quoted {
            first
                .and_then(|s| s.strip_prefix('"')?.strip_suffix('"'))
                .filter(|s| lower_hex(s, 64))
        } else {
            first
        };
        match value {
            Some(value) if count == 1 && value != want => {
                let previous = if lower_hex(value, 64) {
                    value
                } else {
                    "<invalid pin>"
                };
                add(
                    client,
                    format!("{name} pins {previous} but the staged sha256({supplier}) is {want}"),
                    client,
                );
            }
            Some(_) if count == 1 => {}
            _ => {
                let kind = if quoted { " quoted 64-hex" } else { "" };
                add(
                    client,
                    format!("carries {count} {name} line(s), want exactly one{kind}"),
                    client,
                );
            }
        }
    }
    Ok(out)
}

use fleetd_infra::crypto::is_lower_hex as lower_hex;

fn octal_mode(value: &str) -> bool {
    value.len() == 6 && value.bytes().all(|b| matches!(b, b'0'..=b'7'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    const SOURCE: &[u8] = b"#!/bin/sh\nexit 0\n";
    const SOURCE_PIN: &str = "039e4d0069c5c26909f86c505b9de66182e6d1f3";
    const ABC_SHA256: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
    const ABC_LF_SHA256: &str = "edeaaff3f1774ad2888673770c6d64097e391bc362d7d6fb34982ddf0efd18cb";

    struct Fixture(Repo);

    impl Fixture {
        fn new(format: &str) -> Self {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let dir =
                std::env::temp_dir().join(format!("rail-manifest-{}-{now}", std::process::id()));
            fs::create_dir(&dir).unwrap();
            let mut repo = Repo::at(dir);
            repo.env = [
                ("GIT_CONFIG_GLOBAL", "/dev/null"),
                ("GIT_CONFIG_NOSYSTEM", "1"),
                ("GIT_CONFIG_COUNT", "0"),
            ]
            .map(|(key, value)| (key.into(), value.into()))
            .to_vec();
            let fixture = Self(repo);
            fixture.git(
                &[
                    "init",
                    "--quiet",
                    "--template=",
                    &format!("--object-format={format}"),
                ],
                None,
            );
            fixture
        }

        fn git(&self, args: &[&str], input: Option<&[u8]>) -> String {
            let mut argv = vec![
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "core.fsmonitor=false",
            ];
            argv.extend_from_slice(args);
            let out = self.0.git_read(&argv, input, &[], 64 * 1024);
            assert!(out.ok(), "git {args:?}: {}", out.err_text());
            out.text().trim_end().into()
        }

        fn object(&self, bytes: &[u8]) -> String {
            self.git(&["hash-object", "-w", "--stdin"], Some(bytes))
        }

        fn stage_oid(&self, path: &str, mode: &str, oid: &str, stage: u8) {
            self.git(
                &["update-index", "-z", "--index-info"],
                Some(format!("{mode} {oid} {stage}\t{path}\0").as_bytes()),
            );
        }

        fn stage(&self, path: &str, mode: &str, bytes: &[u8]) -> String {
            let oid = self.object(bytes);
            self.stage_oid(path, mode, &oid, 0);
            oid
        }

        fn manifest(&self, files: Value) -> String {
            self.stage(
                MANIFEST,
                "100644",
                &serde_json::to_vec(&json!({"schema": SCHEMA, "files": files})).unwrap(),
            )
        }

        fn run(&self) -> (i32, String) {
            let mut err = Vec::new();
            let code = super::super::rail_staged::invoke(
                &self.0,
                "runner-manifest",
                &["--staged".into()],
                &mut Vec::new(),
                &mut err,
            );
            (code, String::from_utf8(err).unwrap())
        }

        fn findings(&self) -> Vec<Finding> {
            match staged_state(&self.0) {
                StagedState::Refused(found) => found,
                other => panic!("wanted findings, got {other:?}"),
            }
        }

        fn warns(&self, reason: &str) {
            let (code, report) = self.run();
            assert_eq!(code, 0);
            assert!(
                report.starts_with("[fab runner-manifest] WARNING: ") && report.contains(reason),
                "{report}"
            );
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0.root);
        }
    }

    #[test]
    fn source_fixture_gate_and_unpinned_member() {
        let f = Fixture::new("sha1");
        f.stage("safe.txt", "100644", b"ordinary synthetic fixture\n");
        f.stage("runner/testing/not-in-closure", "100644", b"not guarded\n");
        fs::write(f.0.root.join(MANIFEST), b"not JSON in worktree").unwrap();
        assert_eq!(f.run(), (0, String::new()));
        f.stage("runner/bin/synthetic", "100644", SOURCE);
        assert_eq!(f.run(), (0, String::new()), "no staged manifest");
        f.manifest(json!({}));
        let (rc, report) = f.run();
        assert_eq!(rc, 1);
        assert!(report.starts_with("[fab runner-manifest] REFUSED: "));
        assert!(
            report.contains("runner/bin/synthetic: staged but not named in runner.manifest.json")
        );
    }

    #[test]
    fn sha256_index_still_pins_sha1_and_only_staged_bytes_count() {
        let f = Fixture::new("sha256");
        let path = "runner/test/synthetic";
        let oid = f.stage(path, "100755", SOURCE);
        assert_eq!(oid.len(), 64);
        f.manifest(json!({path: {"blob": oid, "mode": "100644"}}));
        let fixed = json!({"schema": SCHEMA, "files": {path: {"blob": SOURCE_PIN, "mode": "100755", "sha256": "not a staged pin"}}});
        let fixed = serde_json::to_vec(&fixed).unwrap();
        fs::write(f.0.root.join(MANIFEST), &fixed).unwrap();
        let found = f.findings();
        assert_eq!(found.len(), 2);
        assert_eq!(
            found[0].why,
            format!("blob pinned {oid}, staged {SOURCE_PIN}")
        );
        assert_eq!(found[1].why, "mode pinned 100644, staged 100755");
        f.stage(MANIFEST, "100644", &fixed);
        fs::write(f.0.root.join(MANIFEST), b"broken but not staged").unwrap();
        assert_eq!(f.run(), (0, String::new()));
    }

    #[test]
    fn findings_order_membership_then_blob_and_mode_then_derived() {
        let f = Fixture::new("sha1");
        let gc = DERIVED[0].0;
        let added = "runner/bin/new";
        let removed = "runner/test/old";
        f.stage(gc, "100644", b"no pin and no supplier\n");
        f.stage(added, "100644", SOURCE);
        f.manifest(json!({removed: {}, gc: false}));
        let gathered: Vec<_> = f
            .findings()
            .into_iter()
            .map(|row| (row.path, row.why, row.writer))
            .collect();
        assert_eq!(
            gathered,
            vec![
                (
                    added.into(),
                    format!("staged but not named in {MANIFEST}"),
                    MANIFEST
                ),
                (
                    removed.into(),
                    format!("named in {MANIFEST} but not staged"),
                    MANIFEST
                ),
                (
                    gc.into(),
                    format!(
                        "blob pinned None, staged {}",
                        Blob::new(b"no pin and no supplier\n").pin
                    ),
                    MANIFEST
                ),
                (
                    gc.into(),
                    "mode pinned None, staged 100644".into(),
                    MANIFEST
                ),
                (
                    gc.into(),
                    format!(
                        "GC_SORTED_SOURCE_SHA pins {}, which this commit does not stage",
                        DERIVED[0].1
                    ),
                    gc
                ),
            ]
        );
    }

    #[test]
    fn derived_rules_require_bare_gc_and_quoted_census_where_applicable() {
        let f = Fixture::new("sha1");
        let (gc, gc_supplier, gc_pin, _) = DERIVED[0];
        let (client, census_supplier, census_pin, _) = DERIVED[1];
        let stage =
            |path, bytes: &[u8]| json!({"blob": f.stage(path, "100644", bytes), "mode": "100644"});
        let gc_rule = stage(gc, format!("{gc_pin}={ABC_SHA256}\r\n").as_bytes());
        let gc_supply = stage(gc_supplier, b"abc");
        let optional = stage(client, b"not a census pin\n");
        f.manifest(json!({gc: gc_rule, gc_supplier: gc_supply, client: optional}));
        assert_eq!(f.run(), (0, String::new()));

        let malformed = stage(client, format!("{census_pin}={ABC_SHA256}\n").as_bytes());
        f.manifest(json!({gc: gc_rule, gc_supplier: gc_supply, client: malformed}));
        assert_eq!(
            f.findings()[0].why,
            format!("{census_pin} pins {census_supplier}, which this commit does not stage")
        );
        let census_supply = stage(census_supplier, b"abc");
        let wrong_gc = stage(gc_supplier, b"abc\n");
        f.manifest(json!({gc: gc_rule, gc_supplier: wrong_gc, client: malformed, census_supplier: census_supply}));
        let found = f.findings();
        assert_eq!(found.len(), 2);
        assert_eq!(
            found[0].why,
            format!("{gc_pin} pins {ABC_SHA256} but the staged sha256({gc_supplier}) is {ABC_LF_SHA256}")
        );
        assert_eq!(
            found[1].why,
            format!("carries 1 {census_pin} line(s), want exactly one quoted 64-hex")
        );
        assert_eq!([found[0].writer, found[1].writer], [gc, client]);

        // Restore the staged GC supplier before isolating the census finding.
        let gc_supply = stage(gc_supplier, b"abc");
        let quoted = format!("{census_pin}=\"{ABC_SHA256}\"");
        let duplicates = stage(client, format!("{quoted}\u{2028}{quoted}\n").as_bytes());
        f.manifest(json!({gc: gc_rule, gc_supplier: gc_supply, client: duplicates, census_supplier: census_supply}));
        let found = f.findings();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].writer, client);
        assert_eq!(
            found[0].why,
            format!("carries 2 {census_pin} line(s), want exactly one quoted 64-hex")
        );
        let repaired = stage(client, quoted.as_bytes());
        f.manifest(json!({gc: gc_rule, gc_supplier: gc_supply, client: repaired, census_supplier: census_supply}));
        assert_eq!(f.run(), (0, String::new()));
    }

    #[test]
    fn unreadable_inputs_warn_and_stand_down_without_laundering_a_refusal() {
        let f = Fixture::new("sha1");
        assert!(matches!(
            staged_state(&Repo::at(f.0.root.join("missing"))),
            StagedState::Unreadable(_)
        ));
        for (bytes, reason) in [
            (b"{".as_slice(), "is not JSON"),
            (b"[]", "is not schema"),
            (
                br#"{"schema":"fabric.runner-source/1","files":{}}"#,
                "is not schema",
            ),
            (
                br#"{"schema":"fabric.runner-source/2","files":[]}"#,
                "carries no 'files' member map",
            ),
        ] {
            f.stage(MANIFEST, "100644", bytes);
            f.warns(reason);
        }
        let missing = "1".repeat(40);
        f.stage_oid(MANIFEST, "100644", &missing, 0);
        f.warns("cannot read the staged runner.manifest.json");
        let path = "runner/bin/missing";
        f.stage_oid(path, "100644", &missing, 0);
        let oid = f.manifest(json!({}));
        assert_eq!(
            f.findings()[0].path,
            path,
            "a missing object is not read for a membership-only refusal"
        );
        f.manifest(json!({path: {"blob": missing, "mode": "100644"}}));
        f.warns("cannot read the staged blob of runner/bin/missing");
        f.git(&["update-index", "--force-remove", "--", MANIFEST], None);
        f.stage_oid(MANIFEST, "100644", &oid, 1);
        f.warns("unmerged staged manifest");
        f.git(
            &["update-index", "--force-remove", "--", MANIFEST, path],
            None,
        );
        f.manifest(json!({}));
        f.stage_oid(path, "100644", &oid, 2);
        f.warns("unmerged source path: runner/bin/missing");
    }

    #[test]
    fn bounded_reads_do_not_accept_truncated_paths_or_blob_frames() {
        let f = Fixture::new("sha1");
        let oid = f.object(SOURCE);
        let argv = ["cat-file", "blob", oid.as_str()];
        assert!(read(&f.0, &argv, None, SOURCE.len(), "read bound").is_err());
        assert_eq!(
            read(&f.0, &argv, None, SOURCE.len() + 1, "read bound").unwrap(),
            SOURCE
        );
        assert!(records(b"runner/bin/item").is_err());
        let truncated = format!("{oid} blob 3\nab");
        assert!(batch_blobs(truncated.as_bytes(), [oid.as_str()].into()).is_err());
        let no_delimiter = format!("{oid} blob 3\nabc");
        assert!(batch_blobs(no_delimiter.as_bytes(), [oid.as_str()].into()).is_err());
    }
}
