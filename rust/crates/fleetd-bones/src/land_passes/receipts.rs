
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
                        .is_some_and(|(_, p)| fleetd_infra::glob::fnmatch_case(p, &rel))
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
