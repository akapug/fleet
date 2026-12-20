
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

pub fn equivalence_digest(
    schema: &str,
    runner: &str,
    command: &Value,
    method_sha256: &str,
    input_digests: &BTreeMap<String, String>,
) -> String {
    let core = json!({
        "schema": schema,
        "runner": runner,
        "command": command,
        "method_sha256": method_sha256,
        "input_digests": input_digests,
    });
    payload_sha256(&core)
}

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
    for rel in clean {
        let has_glob = rel.contains(['*', '?', '[']);
        let mut cmd = std::process::Command::new("git");
        cmd.env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args(fleetd_infra::child::QUIET_GIT)
            .args(["-c", "core.fsmonitor=false", "-c", "core.hooksPath=/dev/null"])
            .args(["-C", repo, "ls-tree", "-r", "--full-tree", candidate_sha]);
        if has_glob {
            let parent = Path::new(&rel)
                .parent()
                .and_then(Path::to_str)
                .unwrap_or("")
                .trim_end_matches('/');
            if !parent.is_empty() {
                cmd.args(["--", parent]);
            }
        } else {
            cmd.args(["--", &rel]);
        }
        let got = fleetd_infra::child::capped(
            &mut cmd,
            None,
            std::time::Duration::from_secs(30),
            16 << 20,
        )
        .ok()?;
        if !got.ok() {
            return None;
        }
        let stdout = got.out_text();
        if stdout.trim().is_empty() {
            return None;
        }
        let payload = if has_glob {
            let matched: Vec<&str> = stdout
                .lines()
                .filter(|line| {
                    line.split_once('\t')
                        .is_some_and(|(_, p)| crate::lane_passes::fnmatch_case(&rel, p))
                })
                .collect();
            if matched.is_empty() {
                return None;
            }
            format!("{}\n", matched.join("\n"))
        } else {
            stdout
        };
        out.insert(rel, sha256_hex(payload.as_bytes()));
    }
    Some(out)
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

#[derive(Clone, Debug)]
pub struct EquivWriteSpec<'a> {
    pub candidate_sha: &'a str,
    pub schema: &'a str,
    pub runner: &'a str,
    pub command: &'a Value,
    pub method_sha256: &'a str,
    pub input_digests: &'a BTreeMap<String, String>,
    pub original_envelope_sha256: Option<&'a str>,
    pub verdict: &'a str,
    pub written_at: Option<&'a str>,
}

pub fn write_equivalence_record(
    receipts_dir: &Path,
    spec: &EquivWriteSpec<'_>,
) -> Result<PathBuf, String> {
    let (candidate_sha, schema, runner, command, method_sha256, input_digests, verdict) = (
        spec.candidate_sha,
        spec.schema,
        spec.runner,
        spec.command,
        spec.method_sha256,
        spec.input_digests,
        spec.verdict,
    );
    if !is_sha40(candidate_sha)
        || !valid_schema(schema)
        || runner.trim().is_empty()
        || !valid_command_val(command)
        || method_sha256.trim().is_empty()
        || !valid_input_digests(input_digests)
        || verdict != "PASS"
    {
        return Err("invalid equivalence record arguments".into());
    }
    let orig_sha = match spec.original_envelope_sha256 {
        Some(s) if is_sha64(s) => s.to_string(),
        Some(_) => return Err("write_equivalence_record requires a 64-hex original_envelope_sha256".into()),
        None => {
            let orig_path = receipts_dir
                .join(candidate_sha)
                .join(format!("{schema}.json"));
            let (_, raw_sha) =
                read_store_envelope_full(&orig_path, candidate_sha, Some(schema), Some(method_sha256))?;
            raw_sha
        }
    };
    let core = json!({
        "schema": schema,
        "candidate_sha": candidate_sha,
        "runner": runner,
        "command": command,
        "method_sha256": method_sha256,
        "input_digests": input_digests,
        "original_envelope_sha256": orig_sha,
        "verdict": verdict,
    });
    let key = equivalence_digest(schema, runner, command, method_sha256, input_digests);
    let rec_sha = payload_sha256(&core);
    let written = spec.written_at.map(str::to_owned).unwrap_or_else(|| {
        UtcTimestamp::now().map_or_else(|| "?".into(), UtcTimestamp::format_utc_seconds)
    });
    let mut rec = core.as_object().cloned().unwrap_or_default();
    rec.insert("equiv_key".into(), json!(key));
    rec.insert("written_at".into(), json!(written));
    rec.insert("record_sha256".into(), json!(rec_sha));
    let edir = receipts_dir.join("equivalence").join(schema);
    std::fs::create_dir_all(&edir).map_err(|e| format!("create equivalence dir: {e}"))?;
    let path = edir.join(format!("{key}.json"));
    let mut bytes = canonical_json_bytes(&Value::Object(rec));
    bytes.push(b'\n');
    replace_atomic(&path, &bytes, ReplaceOptions { mode: 0o644 })
        .map_err(|e| format!("atomic write equivalence: {e}"))?;
    Ok(path)
}

#[derive(Clone, Debug)]
pub struct CarryLookup<'a> {
    pub candidate_sha: &'a str,
    pub schema: &'a str,
    pub expected_method_sha256: &'a str,
    pub expected_runner: &'a str,
    pub expected_command: &'a Value,
    pub required_inputs: &'a [String],
}

struct EquivCandidate {
    written_at: String,
    name: String,
    orig_sha: String,
    orig_env_sha: String,
    digests: BTreeMap<String, String>,
}

pub fn find_carried_receipt<F>(
    receipts_dir: &Path,
    req: &CarryLookup<'_>,
    mut compute_input_digests: F,
) -> (Option<Value>, Option<String>, Option<String>)
where
    F: FnMut(&str, &[String]) -> Option<BTreeMap<String, String>>,
{
    let (candidate_sha, schema, expected_method_sha256, expected_runner, expected_command, required_inputs) = (
        req.candidate_sha,
        req.schema,
        req.expected_method_sha256,
        req.expected_runner,
        req.expected_command,
        req.required_inputs,
    );
    if !is_sha40(candidate_sha)
        || !valid_schema(schema)
        || expected_method_sha256.trim().is_empty()
        || expected_runner.trim().is_empty()
        || !valid_command_val(expected_command)
        || required_inputs.is_empty()
    {
        return (None, None, None);
    }
    let req_set: BTreeSet<String> = required_inputs.iter().cloned().collect();
    if !req_set.iter().all(|p| clean_rel_path(p)) {
        return (None, None, None);
    }
    let req_list: Vec<String> = req_set.iter().cloned().collect();
    let exact_path = receipts_dir
        .join(candidate_sha)
        .join(format!("{schema}.json"));
    if exact_path.symlink_metadata().is_ok() {
        return (None, None, Some("exact receipt exists; carry refused".into()));
    }
    let edir = receipts_dir.join("equivalence").join(schema);
    let Ok(entries) = std::fs::read_dir(&edir) else {
        return (None, None, None);
    };
    let mut candidates: Vec<EquivCandidate> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.ends_with(".json") {
            continue;
        }
        let Ok((raw, _)) = read_no_follow(&entry.path(), MAX_RECEIPT_BYTES, false) else {
            continue;
        };
        // Audit 14: equivalence records decode strictly; a duplicate member skips the candidate.
        let Ok(rec) = decode_strict(&raw) else {
            continue;
        };
        let Some(obj) = rec.as_object() else { continue };
        if obj.get("schema").and_then(Value::as_str) != Some(schema)
            || obj.get("verdict").and_then(Value::as_str) != Some("PASS")
            || obj.get("method_sha256").and_then(Value::as_str) != Some(expected_method_sha256)
            || obj.get("runner").and_then(Value::as_str) != Some(expected_runner)
            || obj.get("command") != Some(expected_command)
        {
            continue;
        }
        let Some(orig_sha) = obj
            .get("candidate_sha")
            .and_then(Value::as_str)
            .filter(|s| is_sha40(s) && *s != candidate_sha)
        else {
            continue;
        };
        let Some(orig_env_sha) = obj
            .get("original_envelope_sha256")
            .and_then(Value::as_str)
            .filter(|s| is_sha64(s))
        else {
            continue;
        };
        let Ok(digests) = obj
            .get("input_digests")
            .cloned()
            .ok_or(())
            .and_then(|v| serde_json::from_value::<BTreeMap<String, String>>(v).map_err(|_| ()))
        else {
            continue;
        };
        if !valid_input_digests(&digests) || !req_set.iter().all(|p| digests.contains_key(p)) {
            continue;
        }
        let core = json!({
            "schema": schema,
            "candidate_sha": orig_sha,
            "runner": expected_runner,
            "command": expected_command,
            "method_sha256": expected_method_sha256,
            "input_digests": digests,
            "original_envelope_sha256": orig_env_sha,
            "verdict": "PASS",
        });
        if obj.get("record_sha256").and_then(Value::as_str) != Some(payload_sha256(&core).as_str()) {
            continue;
        }
        let written_at = obj
            .get("written_at")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        candidates.push(EquivCandidate {
            written_at,
            name,
            orig_sha: orig_sha.to_string(),
            orig_env_sha: orig_env_sha.to_string(),
            digests,
        });
    }
    if candidates.is_empty() {
        return (None, None, None);
    }
    let Some(dest_live) = compute_input_digests(candidate_sha, &req_list) else {
        return (None, None, None);
    };
    if dest_live.len() != req_set.len() || !req_set.iter().all(|p| dest_live.contains_key(p)) {
        return (None, None, None);
    }
    candidates.sort_by(|a, b| {
        b.written_at
            .cmp(&a.written_at)
            .then_with(|| b.name.cmp(&a.name))
    });
    for cand in candidates {
        let (orig_sha, orig_env_sha, rec_digests) = (cand.orig_sha, cand.orig_env_sha, cand.digests);
        let orig_path = receipts_dir
            .join(&orig_sha)
            .join(format!("{schema}.json"));
        let Ok((orig_env, raw_sha)) = read_store_envelope_full(
            &orig_path,
            &orig_sha,
            Some(schema),
            Some(expected_method_sha256),
        ) else {
            continue;
        };
        if raw_sha != orig_env_sha {
            continue;
        }
        if orig_env.get("runner").and_then(Value::as_str) != Some(expected_runner)
            || orig_env.get("command") != Some(expected_command)
        {
            continue;
        }
        let Ok(orig_attested) = orig_env
            .get("input_digests")
            .cloned()
            .ok_or(())
            .and_then(|v| serde_json::from_value::<BTreeMap<String, String>>(v).map_err(|_| ()))
        else {
            continue;
        };
        if !valid_input_digests(&orig_attested)
            || !req_set
                .iter()
                .all(|p| orig_attested.get(p) == rec_digests.get(p))
        {
            continue;
        }
        let Some(orig_live) = compute_input_digests(&orig_sha, &req_list) else {
            continue;
        };
        if orig_live.len() != req_set.len()
            || !req_list
                .iter()
                .all(|p| orig_live.get(p) == orig_attested.get(p) && dest_live.get(p) == orig_live.get(p))
        {
            continue;
        }
        return (orig_env.get("payload").cloned(), Some(orig_sha), None);
    }
    (None, None, None)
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

    #[test]
    fn find_carried_receipt_ignores_symlinked_equivalence_record() {
        let dir = std::env::temp_dir().join(format!("g5-receipts-equiv-sym-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let orig_sha = "1".repeat(40);
        let dest_sha = "2".repeat(40);
        let method = "m".repeat(64);
        let cmd = json!(["cargo", "test"]);
        let mut digests = BTreeMap::new();
        digests.insert("src/lib.rs".to_string(), "3".repeat(64));
        let opts = ReceiptWriteOpts {
            producer: "test",
            written_at: Some("2026-12-10T00:00:00Z"),
            method_sha256: Some(&method),
            runner: Some("fab"),
            command: Some(&cmd),
            input_digests: Some(&digests),
        };
        write_receipt(&dir, &orig_sha, "gate", &json!({"verdict": "PASS"}), &opts).unwrap();
        let spec = EquivWriteSpec {
            candidate_sha: &orig_sha,
            schema: "gate",
            runner: "fab",
            command: &cmd,
            method_sha256: &method,
            input_digests: &digests,
            original_envelope_sha256: None,
            verdict: "PASS",
            written_at: Some("2026-12-10T00:00:00Z"),
        };
        let equiv_path = write_equivalence_record(&dir, &spec).unwrap();
        let moved = dir.join("outside.json");
        std::fs::rename(&equiv_path, &moved).unwrap();
        std::os::unix::fs::symlink(&moved, &equiv_path).unwrap();
        let req_inputs = vec!["src/lib.rs".to_string()];
        let lookup = CarryLookup {
            candidate_sha: &dest_sha,
            schema: "gate",
            expected_method_sha256: &method,
            expected_runner: "fab",
            expected_command: &cmd,
            required_inputs: &req_inputs,
        };
        let (payload, from, _) = find_carried_receipt(&dir, &lookup, |_, _| Some(digests.clone()));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(payload.is_none() && from.is_none(), "symlinked equivalence record must be ignored");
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

    #[test]
    fn audit14_find_carried_receipt_rejects_duplicate_json_keys_in_equivalence_record() {
        let tmp = Scratch::new("equiv-dup");
        let orig_sha = "1".repeat(40);
        let dest_sha = "2".repeat(40);
        let method = "m".repeat(64);
        let cmd = json!(["cargo", "test"]);
        let good_digest = "3".repeat(64);
        let bad_digest = "4".repeat(64);
        let mut digests = BTreeMap::new();
        digests.insert("src/lib.rs".to_string(), good_digest.clone());
        let opts = ReceiptWriteOpts {
            producer: "test",
            written_at: Some("2026-12-10T00:00:00Z"),
            method_sha256: Some(&method),
            runner: Some("fab"),
            command: Some(&cmd),
            input_digests: Some(&digests),
        };
        write_receipt(
            tmp.path(),
            &orig_sha,
            "gate",
            &json!({"verdict": "PASS"}),
            &opts,
        )
        .unwrap();
        let spec = EquivWriteSpec {
            candidate_sha: &orig_sha,
            schema: "gate",
            runner: "fab",
            command: &cmd,
            method_sha256: &method,
            input_digests: &digests,
            original_envelope_sha256: None,
            verdict: "PASS",
            written_at: Some("2026-12-10T00:00:00Z"),
        };
        let equiv_path = write_equivalence_record(tmp.path(), &spec).unwrap();
        let req_inputs = vec!["src/lib.rs".to_string()];
        let lookup = CarryLookup {
            candidate_sha: &dest_sha,
            schema: "gate",
            expected_method_sha256: &method,
            expected_runner: "fab",
            expected_command: &cmd,
            required_inputs: &req_inputs,
        };

        // Positive control: clean equivalence record carries cleanly.
        let (ok_payload, ok_from, ok_refusal) =
            find_carried_receipt(tmp.path(), &lookup, |_, _| Some(digests.clone()));
        assert!(
            ok_payload.is_some() && ok_from.as_deref() == Some(orig_sha.as_str()) && ok_refusal.is_none(),
            "positive control: clean equivalence record must carry"
        );

        let clean_equiv = std::fs::read_to_string(&equiv_path).unwrap();
        assert!(clean_equiv.starts_with('{'));

        // Case A: top-level duplicate `verdict` (`"FAIL"` shadowed by later `"PASS"`).
        let tampered_top = ["{\"verdict\":\"FAIL\",", &clean_equiv[1..]].concat();
        std::fs::write(&equiv_path, tampered_top).unwrap();
        let (p_top, f_top, _) =
            find_carried_receipt(tmp.path(), &lookup, |_, _| Some(digests.clone()));
        assert!(
            p_top.is_none() && f_top.is_none(),
            "find_carried_receipt must reject equivalence record with top-level duplicate verdict, got ({p_top:?}, {f_top:?})"
        );

        // Case B: nested duplicate key inside `input_digests`.
        let good_q = serde_json::to_string(&good_digest).unwrap();
        let bad_q = serde_json::to_string(&bad_digest).unwrap();
        let digest_needle = ["\"input_digests\":{\"src/lib.rs\":", &good_q, "}"].concat();
        assert!(
            clean_equiv.contains(&digest_needle),
            "expected canonical input_digests in {clean_equiv}"
        );
        let digest_dup = [
            "\"input_digests\":{\"src/lib.rs\":",
            &bad_q,
            ",\"src/lib.rs\":",
            &good_q,
            "}",
        ]
        .concat();
        let tampered_nested = clean_equiv.replacen(&digest_needle, &digest_dup, 1);
        std::fs::write(&equiv_path, tampered_nested).unwrap();
        let (p_nested, f_nested, _) =
            find_carried_receipt(tmp.path(), &lookup, |_, _| Some(digests.clone()));
        assert!(
            p_nested.is_none() && f_nested.is_none(),
            "find_carried_receipt must reject equivalence record with duplicate input_digests key, got ({p_nested:?}, {f_nested:?})"
        );
    }
}
