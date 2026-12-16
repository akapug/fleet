//! Named-ID cures already on main, not a green keeper verdict (gen3 `land/cureproof.py`, task/11913).
//!
//! The native push ledger (`lands.jsonl`) owns execution evidence. Its derived cursor (`keeper-cures.json`)
//! keeps only proof relevant to the current OPEN episodes: unchanged history reads zero bytes, an append reads
//! only its new complete lines, and a new episode or replaced ledger rebuilds once under an exclusive lock.

use fleetd_infra::child::{capped, QUIET_GIT};
use fleetd_infra::fs::{open_no_follow, read_regular, replace_atomic, LockGuard, ReplaceOptions};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, ErrorKind, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

/// Derived stat-keyed cure cache beside `lands.jsonl` (gen3 `cureproof.INDEX`).
pub const INDEX: &str = "keeper-cures.json";
const LANDS_LEDGER: &str = "lands.jsonl";
const LOCK_WAIT: Duration = Duration::from_secs(30);
const GIT_TIMEOUT: Duration = Duration::from_secs(60);
const GIT_OUT_CAP: usize = 4 * 1024 * 1024;

fn is_sha(s: &str) -> bool {
    (s.len() == 40 || s.len() == 64) && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn finite_num(v: Option<&Value>) -> Option<f64> {
    v.and_then(Value::as_f64).filter(|n| n.is_finite())
}

fn str_list(v: Option<&Value>, require_non_empty_items: bool) -> Option<Vec<String>> {
    let arr = v?.as_array()?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let s = item.as_str()?;
        if require_non_empty_items && s.is_empty() {
            return None;
        }
        out.push(s.to_owned());
    }
    Some(out)
}

/// A successful native named-ID `--fix` push in `lands.jsonl`; requested or skipped tests alone prove nothing.
pub fn witness(row: &Value) -> Option<Value> {
    let obj = row.as_object()?;
    if obj.get("kind").and_then(Value::as_str) != Some("push")
        || obj.get("via").and_then(Value::as_str) != Some("fleet land")
    {
        return None;
    }
    let head = obj.get("sha").and_then(Value::as_str).filter(|s| is_sha(s))?;
    let base = obj.get("trunk").and_then(Value::as_str).filter(|s| is_sha(s))?;
    let tested = obj.get("tests").and_then(Value::as_object)?;
    let cost = obj.get("cost").and_then(Value::as_object)?;
    let door = cost.get("fix_door").and_then(Value::as_object)?;
    if tested.get("exit").and_then(Value::as_i64) != Some(0)
        || !matches!(tested.get("said").and_then(Value::as_str), Some("PASS" | "NO NEW RED"))
        || tested.get("head").and_then(Value::as_str) != Some(head)
        || tested.get("base").and_then(Value::as_str) != Some(base)
    {
        return None;
    }
    let asked = str_list(door.get("requested_ids"), true)?;
    let ran = str_list(door.get("ids"), true)?;
    if asked.is_empty()
        || !door.get("still").and_then(Value::as_array).is_some_and(Vec::is_empty)
        || !door.get("gone").and_then(Value::as_array).is_some_and(Vec::is_empty)
    {
        return None;
    }
    let asked_set: BTreeSet<&str> = asked.iter().map(String::as_str).collect();
    let ran_set: BTreeSet<&str> = ran.iter().map(String::as_str).collect();
    if asked_set != ran_set {
        return None;
    }
    let at = finite_num(obj.get("ts"))?;
    let ref_name = obj.get("ref").and_then(Value::as_str)?;
    let tests: Vec<String> = ran_set.into_iter().map(str::to_owned).collect();
    Some(json!({
        "sha": head,
        "base": base,
        "tests": tests,
        "at": at,
        "ref": ref_name,
    }))
}

/// Validate a derived cache proof against an open episode: malformed cache data is never cure permission.
pub fn matches(proof: &Value, episode: &Value) -> bool {
    let Some(pobj) = proof.as_object() else { return false };
    let Some(eobj) = episode.as_object() else { return false };
    if !pobj.get("sha").and_then(Value::as_str).is_some_and(is_sha)
        || !pobj.get("base").and_then(Value::as_str).is_some_and(is_sha)
    {
        return false;
    }
    let Some(ptests) = str_list(pobj.get("tests"), false) else { return false };
    let Some(etests) = str_list(eobj.get("tests"), false) else { return false };
    if etests.is_empty() {
        return false;
    }
    let pset: HashSet<&str> = ptests.iter().map(String::as_str).collect();
    if !etests.iter().all(|t| pset.contains(t.as_str())) {
        return false;
    }
    let (Some(first), Some(at)) = (finite_num(eobj.get("first_red_at")), finite_num(pobj.get("at"))) else {
        return false;
    };
    at >= first
}

fn episode_signature(episodes: &[Value]) -> Value {
    let mut rows: Vec<(String, Vec<String>, Value)> = episodes
        .iter()
        .map(|e| {
            let culprit = e.get("culprit").and_then(Value::as_str).unwrap_or("").to_owned();
            let mut tests = str_list(e.get("tests"), false).unwrap_or_default();
            tests.sort();
            let first = e.get("first_red_at").cloned().unwrap_or(Value::Null);
            (culprit, tests, first)
        })
        .collect();
    rows.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    Value::Array(rows.into_iter().map(|(c, t, f)| json!([c, t, f])).collect())
}

fn with_index_lock<T>(folder: &Path, work: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    std::fs::create_dir_all(folder).map_err(|e| format!("{}: {e}", folder.display()))?;
    let lock_path = folder.join(format!("{INDEX}.lock"));
    let _guard = LockGuard::exclusive_until(&lock_path, Instant::now() + LOCK_WAIT, Duration::from_millis(10))
        .map_err(|e| format!("{}: {e}", lock_path.display()))?;
    work()
}

/// Incremental stat-keyed scan of `lands.jsonl` under the caller's index lock (gen3 `cureproof.refresh`).
pub fn refresh(folder: &Path, episodes: &[Value]) -> Result<(Map<String, Value>, u64), String> {
    let signature = episode_signature(episodes);
    let path = folder.join(LANDS_LEDGER);
    let cache = folder.join(INDEX);
    let previous: Map<String, Value> = match read_regular(&cache) {
        Ok(raw) => match fleetd_infra::json::decode::<Value>(&raw) {
            Ok(Value::Object(m)) => m,
            _ => Map::new(),
        },
        Err(e) if e.kind() == ErrorKind::NotFound => Map::new(),
        Err(e) => return Err(format!("{}: {e}", cache.display())),
    };

    let mut opts = OpenOptions::new();
    opts.read(true);
    let mut file = match open_no_follow(&path, &mut opts, false) {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok((Map::new(), 0)),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let meta = file.metadata().map_err(|e| format!("{}: {e}", path.display()))?;
    let size = meta.len();
    let key = json!([
        meta.dev(),
        meta.ino(),
        size,
        meta.mtime(),
        meta.mtime_nsec(),
        meta.ctime(),
        meta.ctime_nsec(),
    ]);
    let prev_key = previous.get("key").and_then(Value::as_array);
    let mut same = prev_key.is_some_and(|pk| pk.len() >= 3 && pk[0] == key[0] && pk[1] == key[1])
        && previous.get("episodes") == Some(&signature);
    let mut offset = if same {
        previous.get("offset").and_then(Value::as_u64).unwrap_or(u64::MAX)
    } else {
        0
    };
    if offset > size {
        same = false;
        offset = 0;
    }
    if same && prev_key != key.as_array() && prev_key.and_then(|pk| pk.get(2)).and_then(Value::as_u64) == Some(size) {
        same = false;
        offset = 0;
    }
    let mut proofs: Map<String, Value> = if same {
        previous.get("proofs").and_then(Value::as_object).cloned().unwrap_or_default()
    } else {
        Map::new()
    };

    file.seek(SeekFrom::Start(offset)).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut reader = BufReader::new(file);
    let mut buf = Vec::new();
    let mut count: u64 = 0;
    loop {
        buf.clear();
        let n = reader.read_until(b'\n', &mut buf).map_err(|e| format!("{}: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        count += n as u64;
        if !buf.ends_with(b"\n") {
            break;
        }
        offset += n as u64;
        let Ok(row) = fleetd_infra::json::decode::<Value>(&buf) else { continue };
        let Some(proof) = witness(&row) else { continue };
        for ep in episodes {
            if matches(&proof, ep) {
                if let Some(culprit) = ep.get("culprit").and_then(Value::as_str) {
                    proofs.insert(culprit.to_owned(), proof.clone());
                }
            }
        }
    }

    let current = json!({
        "key": key,
        "offset": offset,
        "episodes": signature,
        "proofs": Value::Object(proofs.clone()),
    });
    if Value::Object(previous) != current {
        let bytes = fleetd_infra::pyjson::dumps_value(&current, None, true).into_bytes();
        replace_atomic(&cache, &bytes, ReplaceOptions { mode: 0o600 })
            .map_err(|e| format!("{}: {e}", cache.display()))?;
    }
    Ok((proofs, count))
}

/// Fast pre-fetch check: whether every episode in `episodes` has a native named-ID fix witness in `lands.jsonl`.
pub fn witnessed(folder: &Path, episodes: &[Value]) -> bool {
    if episodes.is_empty() {
        return false;
    }
    let Ok((proofs, _)) = with_index_lock(folder, || refresh(folder, episodes)) else {
        return false;
    };
    episodes.iter().all(|ep| {
        ep.get("culprit")
            .and_then(Value::as_str)
            .and_then(|c| proofs.get(c))
            .is_some_and(|p| matches(p, ep))
    })
}

fn git_cmd(where_: &Path, args: &[&str], stdin_bytes: Option<&[u8]>) -> Result<(i32, String), String> {
    let mut cmd = Command::new("git");
    cmd.args(QUIET_GIT).arg("-C").arg(where_).args(args);
    let out = capped(&mut cmd, stdin_bytes, GIT_TIMEOUT, GIT_OUT_CAP).map_err(|e| format!("git {args:?}: {e}"))?;
    let code = out.code().unwrap_or(-1);
    Ok((code, out.out_text()))
}

/// Prove witnessed named-ID cures against the fetched trunk `base` and candidate `changed` paths (gen3 `cureproof.on_main`).
///
/// Returns `(proved_by_culprit, why, ledger_bytes_read)`.
pub fn on_main(
    where_: &Path,
    folder: &Path,
    episodes: &[Value],
    base: &str,
    changed: &[String],
    ref_name: &str,
) -> (Map<String, Value>, Option<String>, u64) {
    let (raw_proofs, count) = match with_index_lock(folder, || refresh(folder, episodes)) {
        Ok(got) => got,
        Err(exc) => return (Map::new(), Some(format!("landed cure evidence is UNKNOWN: {exc}")), 0),
    };
    let mut proofs: BTreeMap<String, Value> = BTreeMap::new();
    for ep in episodes {
        let Some(culprit) = ep.get("culprit").and_then(Value::as_str) else { continue };
        let Some(proof) = raw_proofs.get(culprit) else { continue };
        if matches(proof, ep) && proof.get("ref").and_then(Value::as_str) == Some(ref_name) {
            proofs.insert(culprit.to_owned(), proof.clone());
        }
    }
    if proofs.is_empty() || !is_sha(base) {
        return (Map::new(), None, count);
    }

    let heads: BTreeSet<&str> = proofs
        .values()
        .filter_map(|p| p.get("sha").and_then(Value::as_str))
        .collect();
    let mut stdin_lines: Vec<String> = heads.into_iter().map(str::to_owned).collect();
    stdin_lines.push(format!("^{base}"));
    let stdin_payload = format!("{}\n", stdin_lines.join("\n"));
    let (rc, absent_text) = match git_cmd(where_, &["rev-list", "--stdin"], Some(stdin_payload.as_bytes())) {
        Ok(got) => got,
        Err(_) => return (Map::new(), Some("cure ancestry is UNKNOWN".into()), count),
    };
    if rc != 0 {
        return (Map::new(), Some("cure ancestry is UNKNOWN".into()), count);
    }
    let absent: HashSet<&str> = absent_text.lines().collect();
    let changed_set: HashSet<&str> = changed.iter().map(String::as_str).collect();

    let mut out = Map::new();
    let mut held: BTreeMap<String, String> = BTreeMap::new();
    for ep in episodes {
        let Some(culprit) = ep.get("culprit").and_then(Value::as_str) else { continue };
        let Some(proof) = proofs.get(culprit) else { continue };
        let (Some(p_sha), Some(p_base)) = (
            proof.get("sha").and_then(Value::as_str),
            proof.get("base").and_then(Value::as_str),
        ) else {
            continue;
        };
        if absent.contains(p_sha) {
            continue;
        }
        let Ok((diff_rc, diff_paths)) = git_cmd(where_, &["diff", "--name-only", "--no-renames", p_base, p_sha], None) else {
            continue;
        };
        if diff_rc != 0 || diff_paths.trim().is_empty() {
            continue;
        }
        let cured: BTreeSet<String> = diff_paths.lines().filter(|l| !l.is_empty()).map(str::to_owned).collect();
        let modules: BTreeSet<String> = ep
            .get("modules")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(|m| format!("{}.py", m.replace('.', "/")))
            .collect();
        let protected: BTreeSet<String> = cured.union(&modules).cloned().collect();
        for path in &protected {
            if changed_set.contains(path.as_str()) {
                let short_sha = super::short(p_sha);
                held.entry(path.clone()).or_insert_with(|| {
                    if modules.contains(path) && !cured.contains(path) {
                        "red test module".to_owned()
                    } else {
                        format!("cure {short_sha}")
                    }
                });
            }
        }
        let mut move_args: Vec<&str> = vec!["diff", "--name-only", "--no-renames", p_sha, base, "--"];
        move_args.extend(protected.iter().map(String::as_str));
        let Ok((move_rc, moved)) = git_cmd(where_, &move_args, None) else { continue };
        if move_rc != 0 || !moved.trim().is_empty() {
            continue;
        }
        let mut entry = proof.as_object().cloned().unwrap_or_default();
        entry.insert("protected".into(), json!(protected.into_iter().collect::<Vec<_>>()));
        out.insert(culprit.to_owned(), Value::Object(entry));
    }

    if !held.is_empty() {
        let list = held
            .iter()
            .map(|(path, why)| format!("{path} ({why})"))
            .collect::<Vec<_>>()
            .join(" ");
        return (out, Some(format!("candidate touches red files: {list}")), count);
    }
    (out, None, count)
}
