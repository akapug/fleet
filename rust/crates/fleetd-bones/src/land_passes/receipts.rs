
use super::{is_sha40, is_sha64};
use fleetd_infra::crypto::sha256_hex;
use fleetd_infra::fs::{read_no_follow, replace_atomic, ReplaceOptions};
use fleetd_infra::json::{decode_strict, encode_compact_sorted};
use fleetd_infra::time::UtcTimestamp;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

const MAX_RECEIPT_BYTES: u64 = 16 << 20;

pub fn canonical_json_bytes(v: &Value) -> Vec<u8> {
    encode_compact_sorted(v).unwrap_or_default().into_bytes()
}

pub fn payload_sha256(payload: &Value) -> String {
    sha256_hex(&canonical_json_bytes(payload))
}

pub fn method_digest(config: &Value) -> String {
    sha256_hex(&canonical_json_bytes(config))
}

pub fn valid_schema(schema: &str) -> bool {
    let bytes = schema.as_bytes();
    !bytes.is_empty()
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes.iter().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
        })
}

pub fn clean_rel_path(path: &str) -> bool {
    if path.is_empty() || path.starts_with('/') || path.starts_with('\\') {
        return false;
    }
    let norm = path.replace('\\', "/");
    let trimmed = norm.trim_end_matches('/');
    if trimmed.is_empty() {
        return false;
    }
    trimmed
        .split('/')
        .all(|part| !part.is_empty() && part != "." && part != "..")
}

fn valid_input_digests(digests: &BTreeMap<String, String>) -> bool {
    !digests.is_empty()
        && digests
            .iter()
            .all(|(k, v)| clean_rel_path(k) && is_sha64(v))
}

fn valid_command_val(cmd: &Value) -> bool {
    match cmd {
        Value::String(s) => !s.trim().is_empty(),
        Value::Array(arr) if !arr.is_empty() => arr
            .iter()
            .all(|v| v.as_str().is_some_and(|s| !s.trim().is_empty())),
        _ => false,
    }
}

/// goal/12: ONE unfiltered `ls-tree` serves every declared path. `git ls-tree` pathspecs carry no
/// wildcard support (`*?[` match only a literally-named path) and only directory-prefix recursion,
/// a trailing-`/` directory requirement, and leading-`:` magic, so each spec's per-path answer is
/// reproduced in-process over the single listing ([`spec_payload`]) — N paths cost one spawn, not
/// N full-tree walks. A `rel` starting with `:` is real pathspec magic (`:(top)`, `:(literal)`, or
/// fatal `:(glob)`/`:(exclude)`/`:(icase)`), which only a per-path spawn answers exactly, so those
/// keep the old call ([`legacy_spec_payload`]).
pub fn hash_repo_inputs(
    repo: &str,
    candidate_sha: &str,
    paths: &[String],
) -> Option<BTreeMap<String, String>> {
    if repo.is_empty() || repo.starts_with('-') || !is_sha40(candidate_sha) || paths.is_empty() {
        return None;
    }
    let mut clean = BTreeSet::new();
    for p in paths {
        if !clean_rel_path(p) {
            return None;
        }
        clean.insert(p.clone());
    }
    let mut out = BTreeMap::new();
    let (plain, magic): (Vec<&String>, Vec<&String>) =
        clean.iter().partition(|rel| !rel.starts_with(':'));
    if !plain.is_empty() {
        let listing = ls_tree_listing(repo, candidate_sha)?;
        let lines: Vec<&str> = listing.lines().collect();
        for rel in plain {
            let payload = spec_payload(&lines, rel)?;
            out.insert(rel.clone(), sha256_hex(payload.as_bytes()));
        }
    }
    for rel in magic {
        let payload = legacy_spec_payload(repo, candidate_sha, rel)?;
        out.insert(rel.clone(), sha256_hex(payload.as_bytes()));
    }
    Some(out)
}

/// The `git ls-tree -r --full-tree <sha>` command both spawn shapes share (goal/12's single
/// listing and the `:`-magic per-path fallback).
fn ls_tree_cmd(repo: &str, candidate_sha: &str) -> std::process::Command {
    let mut cmd = std::process::Command::new("git");
    cmd.env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args(fleetd_infra::child::QUIET_GIT)
        .args(["-c", "core.fsmonitor=false", "-c", "core.hooksPath=/dev/null"])
        .args(["-C", repo, "ls-tree", "-r", "--full-tree", candidate_sha]);
    cmd
}

/// One bounded `ls-tree` run: `None` on a spawn failure or a non-zero exit, exactly the old loop's
/// fail-closed gate.
fn run_ls_tree(cmd: &mut std::process::Command) -> Option<fleetd_infra::child::Bounded> {
    let got = fleetd_infra::child::capped(
        cmd,
        None,
        std::time::Duration::from_secs(30),
        16 << 20,
    )
    .ok()?;
    got.ok().then_some(got)
}

/// The unfiltered `git ls-tree -r --full-tree <sha>` listing: every entry line at `candidate_sha` in
/// git's tree order — the superset every [`spec_line_matches`] predicate filters.
fn ls_tree_listing(repo: &str, candidate_sha: &str) -> Option<String> {
    run_ls_tree(&mut ls_tree_cmd(repo, candidate_sha)).map(|got| got.out_text())
}

/// `path` is `dir` itself or sits under it (`dir/` boundary), the directory-prefix half of a
/// `git ls-tree` literal pathspec.
fn under_dir(path: &str, dir: &str) -> bool {
    path == dir || path.strip_prefix(dir).is_some_and(|rest| rest.starts_with('/'))
}

/// Whether one `ls-tree` entry `line` is in the per-path answer `git ls-tree -- <rel>` (literal
/// spec) or `git ls-tree -- <parent>` + `fnmatch_case` (glob spec) produced before goal/12.
fn spec_line_matches(line: &str, rel: &str) -> bool {
    let Some((_, path)) = line.split_once('\t') else {
        return false;
    };
    if rel.contains(['*', '?', '[']) {
        let parent = Path::new(rel)
            .parent()
            .and_then(Path::to_str)
            .unwrap_or("")
            .trim_end_matches('/');
        // The parent goes to git as a pathspec, which reads `*?[` literally: only a path literally
        // named like the parent (or under it) survives, exactly as the spawned call emitted.
        return (parent.is_empty() || under_dir(path, parent))
            && fleetd_infra::glob::fnmatch_case(path, rel);
    }
    let base = rel.trim_end_matches('/');
    // A trailing `/` makes the spec directory-only (`top.txt/` answers empty, `docs/` the subtree).
    if rel.len() == base.len() {
        under_dir(path, base)
    } else {
        path.strip_prefix(base).is_some_and(|rest| rest.starts_with('/'))
    }
}

/// The payload one declared path hashed to before goal/12 (`matched` lines + trailing newline), or
/// `None` where the old loop failed closed: no matching entry, or — for [`legacy_spec_payload`] —
/// any git failure.
fn spec_payload(lines: &[&str], rel: &str) -> Option<String> {
    let matched: Vec<&str> = lines
        .iter()
        .copied()
        .filter(|line| spec_line_matches(line, rel))
        .collect();
    (!matched.is_empty()).then(|| format!("{}\n", matched.join("\n")))
}

/// The pre-goal/12 per-path `git ls-tree` spawn, kept verbatim for `:`-leading pathspec magic that
/// [`spec_line_matches`] cannot reproduce (supported magic changes the match; unsupported magic
/// fails the spawn, which fails closed here exactly as before).
fn legacy_spec_payload(repo: &str, candidate_sha: &str, rel: &str) -> Option<String> {
    let has_glob = rel.contains(['*', '?', '[']);
    let mut cmd = ls_tree_cmd(repo, candidate_sha);
    if has_glob {
        let parent = Path::new(rel)
            .parent()
            .and_then(Path::to_str)
            .unwrap_or("")
            .trim_end_matches('/');
        if !parent.is_empty() {
            cmd.args(["--", parent]);
        }
    } else {
        cmd.args(["--", rel]);
    }
    let stdout = run_ls_tree(&mut cmd)?.out_text();
    if stdout.trim().is_empty() {
        return None;
    }
    if has_glob {
        let matched: Vec<&str> = stdout
            .lines()
            .filter(|line| {
                line.split_once('\t')
                    .is_some_and(|(_, p)| fleetd_infra::glob::fnmatch_case(p, rel))
            })
            .collect();
        if matched.is_empty() {
            return None;
        }
        Some(format!("{}\n", matched.join("\n")))
    } else {
        Some(stdout)
    }
}

#[derive(Clone, Debug)]
pub struct ReceiptWriteOpts<'a> {
    pub producer: &'a str,
    pub written_at: Option<&'a str>,
    pub method_sha256: Option<&'a str>,
    pub runner: Option<&'a str>,
    pub command: Option<&'a Value>,
    pub input_digests: Option<&'a BTreeMap<String, String>>,
}

pub fn write_receipt(
    receipts_dir: &Path,
    candidate_sha: &str,
    schema: &str,
    payload: &Value,
    opts: &ReceiptWriteOpts<'_>,
) -> Result<PathBuf, String> {
    if !is_sha40(candidate_sha) {
        return Err(format!(
            "write_receipt requires a full 40-hex lowercase candidate_sha, got '{candidate_sha}'"
        ));
    }
    if !valid_schema(schema) {
        return Err(format!("write_receipt requires a safe schema name, got '{schema}'"));
    }
    if !payload.is_object() {
        return Err("write_receipt payload must be a JSON object".into());
    }
    let written = opts
        .written_at
        .map(str::to_owned)
        .unwrap_or_else(|| {
            UtcTimestamp::now().map_or_else(|| "?".into(), UtcTimestamp::format_utc_seconds)
        });
    let mut env = Map::new();
    env.insert("schema".into(), json!(schema));
    env.insert("candidate_sha".into(), json!(candidate_sha));
    env.insert("written_at".into(), json!(written));
    env.insert("producer".into(), json!(opts.producer));
    env.insert("method_sha256".into(), json!(opts.method_sha256));
    env.insert("payload_sha256".into(), json!(payload_sha256(payload)));
    env.insert("payload".into(), payload.clone());
    if let Some(runner) = opts.runner {
        if runner.trim().is_empty() {
            return Err("write_receipt runner must be a non-empty string".into());
        }
        env.insert("runner".into(), json!(runner));
    }
    if let Some(cmd) = opts.command {
        if !valid_command_val(cmd) {
            return Err("write_receipt command must be a non-empty string or list of strings".into());
        }
        env.insert("command".into(), cmd.clone());
    }
    if let Some(digests) = opts.input_digests {
        if !valid_input_digests(digests) {
            return Err("write_receipt input_digests must be a non-empty valid {path: sha256} map".into());
        }
        env.insert("input_digests".into(), json!(digests));
    }
    let dir = receipts_dir.join(candidate_sha);
    std::fs::create_dir_all(&dir).map_err(|e| format!("create receipt dir: {e}"))?;
    let path = dir.join(format!("{schema}.json"));
    let mut bytes = canonical_json_bytes(&Value::Object(env));
    bytes.push(b'\n');
    replace_atomic(&path, &bytes, ReplaceOptions { mode: 0o644 })
        .map_err(|e| format!("atomic write receipt: {e}"))?;
    Ok(path)
}

pub fn read_store_envelope_full(
    path: &Path,
    candidate_sha: &str,
    schema: Option<&str>,
    expected_method_sha256: Option<&str>,
) -> Result<(Value, String), String> {
    let (raw, _) = read_no_follow(path, MAX_RECEIPT_BYTES, false)
        .map_err(|e| format!("unreadable stored receipt {}: {e}", path.display()))?;
    let env: Value = decode_strict(&raw)
        .map_err(|e| format!("unreadable stored receipt {}: {e}", path.display()))?;
    let Some(obj) = env.as_object() else {
        return Err(format!("stored receipt {} is not an object", path.display()));
    };
    if obj.get("candidate_sha").and_then(Value::as_str) != Some(candidate_sha) {
        return Err(format!(
            "stored receipt {} candidate mismatch",
            path.display()
        ));
    }
    if let Some(sc) = schema {
        if obj.get("schema").and_then(Value::as_str) != Some(sc) {
            return Err(format!("stored receipt {} schema mismatch", path.display()));
        }
    }
    if let Some(em) = expected_method_sha256 {
        if obj.get("method_sha256").and_then(Value::as_str) != Some(em) {
            return Err(format!("stored receipt {} method mismatch", path.display()));
        }
    }
    let Some(payload) = obj.get("payload").filter(|p| p.is_object()) else {
        return Err(format!(
            "stored receipt {} has no object payload",
            path.display()
        ));
    };
    if obj.get("payload_sha256").and_then(Value::as_str) != Some(payload_sha256(payload).as_str()) {
        return Err(format!(
            "stored receipt {} digest mismatch (payload_sha256)",
            path.display()
        ));
    }
    Ok((env, sha256_hex(&raw)))
}

#[cfg(test)]
mod hardening_w2_tests {
    use super::*;

    #[test]
    fn read_store_envelope_full_refuses_symlink() {
        let dir = std::env::temp_dir().join(format!("g5-receipts-sym-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sha = "a".repeat(40);
        let opts = ReceiptWriteOpts {
            producer: "test",
            written_at: Some("2026-12-10T00:00:00Z"),
            method_sha256: None,
            runner: None,
            command: None,
            input_digests: None,
        };
        let real = write_receipt(&dir, &sha, "gate", &json!({"ok": true}), &opts).unwrap();
        let link = dir.join("link.json");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let res = read_store_envelope_full(&link, &sha, Some("gate"), None);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(res.is_err(), "read_store_envelope_full must refuse symlink, got {res:?}");
    }
}

#[cfg(test)]
mod audit14_strict_json_tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(label: &str) -> Self {
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "audit14-receipts-{label}-{}-{n}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn audit14_read_store_envelope_full_rejects_duplicate_json_keys() {
        let tmp = Scratch::new("envelope-dup");
        let sha = "a".repeat(40);
        let decoy_sha = "b".repeat(40);
        let opts = ReceiptWriteOpts {
            producer: "test",
            written_at: Some("2026-12-10T00:00:00Z"),
            method_sha256: None,
            runner: None,
            command: None,
            input_digests: None,
        };
        let valid_path = write_receipt(
            tmp.path(),
            &sha,
            "gate",
            &json!({"verdict": "PASS"}),
            &opts,
        )
        .unwrap();
        assert!(
            read_store_envelope_full(&valid_path, &sha, Some("gate"), None).is_ok(),
            "positive control: clean stored receipt must load"
        );

        let valid_json = std::fs::read_to_string(&valid_path).unwrap();
        assert!(valid_json.starts_with('{'));

        // Case A: top-level duplicate `candidate_sha` (last-key-wins hides the decoy SHA).
        let dup_top = tmp.path().join("dup-top.json");
        let decoy_q = serde_json::to_string(&decoy_sha).unwrap();
        let tampered_top = ["{\"candidate_sha\":", &decoy_q, ",", &valid_json[1..]].concat();
        std::fs::write(&dup_top, tampered_top).unwrap();
        let res_top = read_store_envelope_full(&dup_top, &sha, Some("gate"), None);
        assert!(
            res_top.is_err(),
            "read_store_envelope_full must reject top-level duplicate JSON keys, got {res_top:?}"
        );

        // Case B: nested duplicate `verdict` inside `payload` (post-decode `payload_sha256` still matches!).
        let needle = r#""payload":{"verdict":"PASS"}"#;
        assert!(valid_json.contains(needle), "expected canonical payload in {valid_json}");
        let dup_nested = tmp.path().join("dup-nested.json");
        let tampered_nested = valid_json.replacen(
            needle,
            r#""payload":{"verdict":"FAIL","verdict":"PASS"}"#,
            1,
        );
        std::fs::write(&dup_nested, tampered_nested).unwrap();
        let res_nested = read_store_envelope_full(&dup_nested, &sha, Some("gate"), None);
        assert!(
            res_nested.is_err(),
            "read_store_envelope_full must reject nested duplicate JSON keys in payload, got {res_nested:?}"
        );
    }
}

#[cfg(test)]
mod goal12_batch_tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    /// `git ls-tree` starts this file's call sites made in the last minute (`fleetd_infra::child`
    /// attributes each bounded git child to its `capped` caller).
    fn ls_tree_starts() -> u64 {
        fleetd_infra::child::git_callers()
            .iter()
            .filter(|(site, _)| site.contains("land_passes/receipts.rs"))
            .map(|(_, c)| c.verbs.get("ls-tree").copied().unwrap_or(0))
            .sum()
    }

    /// goal/12 (spawn hunt row 3): N declared paths cost ONE `git ls-tree` spawn, and every path's
    /// digest is the one the pre-cure per-path spawn hashed — the same per-path hash inputs.
    #[test]
    fn hash_repo_inputs_batches_one_ls_tree_and_keeps_per_path_digests() {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let repo = std::env::temp_dir().join(format!("goal12-hashrepo-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&repo);
        for dir in ["alpha/deep", "beta", "gamma"] {
            std::fs::create_dir_all(repo.join(dir)).unwrap();
        }
        for (path, body) in [
            ("alpha/one.txt", "1"),
            ("alpha/deep/two.txt", "2"),
            ("alpha/three.md", "3"),
            ("beta/four.rs", "4"),
            ("gamma/five.md", "5"),
            ("top.txt", "6"),
        ] {
            std::fs::write(repo.join(path), body).unwrap();
        }
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .current_dir(&repo)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).into_owned()
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["add", "-A"]);
        git(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-q",
            "-m",
            "x",
        ]);
        let sha = git(&["rev-parse", "HEAD"]).trim().to_owned();
        assert!(is_sha40(&sha), "fixture HEAD is a full sha: {sha}");
        let repo_str = repo.to_str().expect("temp fixture path is UTF-8");

        // Dir prefix, one file, two globs (one `*` crossing `/`, one `**`), a trailing-slash dir,
        // and a root file: six declared paths.
        let declared: Vec<String> = [
            "alpha",
            "alpha/",
            "beta/four.rs",
            "alpha/*.txt",
            "gamma/**",
            "top.txt",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let before = ls_tree_starts();
        let got = hash_repo_inputs(repo_str, &sha, &declared);
        let spawned = ls_tree_starts() - before;
        let digests = got.expect("every declared path matches the fixture tree");
        assert_eq!(digests.len(), declared.len());
        assert_eq!(spawned, 1, "six declared paths cost one ls-tree spawn, got {spawned}");
        for rel in &declared {
            let legacy = legacy_spec_payload(repo_str, &sha, rel)
                .unwrap_or_else(|| panic!("legacy per-path spawn answers {rel}"));
            assert_eq!(
                digests[rel],
                sha256_hex(legacy.as_bytes()),
                "{rel} hashes the same payload the per-path spawn produced"
            );
        }
        // `alpha` and `alpha/` select the same subtree, so they hash the same payload.
        assert_eq!(digests["alpha"], digests["alpha/"]);

        // A `:`-leading pathspec keeps its own per-path spawn (pathspec magic is not reproducible
        // in-process): one declared magic path costs exactly one ls-tree, not zero, not two.
        let before = ls_tree_starts();
        let magic = hash_repo_inputs(repo_str, &sha, &[":(literal)top.txt".to_string()]);
        assert_eq!(ls_tree_starts() - before, 1);
        assert!(magic.is_some_and(|m| m.contains_key(":(literal)top.txt")));

        let _ = std::fs::remove_dir_all(&repo);
    }
}
