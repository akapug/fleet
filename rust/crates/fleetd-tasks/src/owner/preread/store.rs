//! The pre-read's native receipts and artifacts (gen3 `fleetd/prereadstore.py`).
//!
//! The legacy home is a read-only, one-time import source, never a writer or a fallback. The import receipt closes that
//! source even when it was empty. Nothing in this module can write a review verdict or dispatch row. Receipts commit
//! through the identity store's `apply_operation` (`events.append`), exactly as gen3's `store.apply_operation` does;
//! the artifact bytes are content-addressed under `<native>/reports/`.

use super::super::reviewrows::{self, Rows};
use fleetd_infra::crypto::sha256_hex;
use fleetd_infra::fs::{
    fadvise_dontneed, open_no_follow, read_no_follow, replace_atomic, ReplaceOptions,
    COLD_FADVISE_BYTES,
};
use fleetd_infra::json::truthy;
use fleetd_seats::identity::store::shared::Shared;
use fleetd_seats::identity::store::write::apply_operation;
use fleetd_seats::identity::store::{code, Context, Driver, Limits, Sql, StoreError};
use serde_json::{json, Map, Value};
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// `NAMESPACE`: receipts of published pre-reads.
const NAMESPACE: &str = "preread";
/// `IMPORT_NAMESPACE`: the one-time forward-copy receipt that closes the legacy source.
const IMPORT_NAMESPACE: &str = "preread-import";
/// `VERB`: every receipt here is an `events.append` act.
const VERB: &str = "events.append";
/// `reviewrows.LEDGER`: the legacy dispatch event file the import reads.
const LEDGER: &str = "dispatches.jsonl";

fn store_error(err: StoreError) -> String {
    err.detail.unwrap_or_else(|| err.code.to_owned())
}

fn io_error(why: String) -> StoreError {
    StoreError::new(code::STORAGE_IO, why)
}

/// `<native>/reports`, where content-addressed artifacts live.
pub fn directory(native_dir: &Path) -> PathBuf {
    native_dir.join("reports")
}

/// `_source`'s three outcomes: gen3 raises `FileNotFoundError` for an absent path — the ONLY absence a caller may
/// treat as "nothing there" — while every other I/O or UTF-8 failure propagates. Folding the two together would let
/// an unreadable source freeze an empty import or overwrite existing data, so they stay distinct here.
enum Source {
    Text(String),
    Absent,
    Failed(String),
}

/// `_source`: read `path` as UTF-8 text only when it is a regular file reached without following a link
/// (`O_NOFOLLOW | O_NONBLOCK`, `S_ISREG`); a non-regular file or any other failure is `Failed`, never `Absent`.
fn source_text(path: &Path) -> Source {
    match read_no_follow(path, u64::MAX, false) {
        Ok((bytes, _cut)) => match String::from_utf8(bytes) {
            Ok(text) => Source::Text(text),
            Err(_) => Source::Failed(format!("{} is not UTF-8", path.display())),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Source::Absent,
        Err(e) => Source::Failed(format!("cannot read {}: {e}", path.display())),
    }
}

/// `_artifact`: the content-addressed file for `text` under `<native>/reports`, written once at mode 0600.
/// An existing file must still hash to its name; `created` collects paths this call made so a refused commit can
/// remove exactly them.
fn artifact(native_dir: &Path, text: &str, created: &mut Vec<PathBuf>, suffix: &str) -> Result<(PathBuf, String), StoreError> {
    let digest = sha256_hex(text.as_bytes());
    let path = directory(native_dir).join(format!("{digest}{suffix}"));
    match source_text(&path) {
        Source::Text(existing) if sha256_hex(existing.as_bytes()) == digest => {}
        Source::Text(_) => {
            return Err(io_error(format!(
                "native pre-read artifact digest mismatch: {}",
                path.display()
            )))
        }
        Source::Failed(why) => return Err(io_error(why)),
        Source::Absent => {
            std::fs::create_dir_all(directory(native_dir))
                .map_err(|e| io_error(e.to_string()))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(directory(native_dir), std::fs::Permissions::from_mode(0o700));
            }
            replace_atomic(&path, text.as_bytes(), ReplaceOptions { mode: 0o600 })
                .map_err(|e| io_error(format!("cannot publish {}: {e:?}", path.display())))?;
            created.push(path.clone());
        }
    }
    Ok((path, digest))
}

/// `_remove_created`: undo only what this call created; a file that is already gone is not an error.
fn remove_created(created: &[PathBuf]) {
    for path in created.iter().rev() {
        let _ = std::fs::remove_file(path);
    }
}

/// `store.results(namespace=..., verb=...)`: `(commit_seq, result)` of each accepted operation, in commit order.
/// The receipt blob is the store's own canonical encoding; only its `result` member is read back, as gen3's
/// `_decode_receipt(...) ["result"]` does.
fn results(store: &Shared, namespace: &str, verb: &str) -> Result<Vec<(i64, Value)>, String> {
    store
        .read(|s| {
            s.driver.query_all(
                "SELECT o.commit_seq,r.encoded_receipt FROM operations o JOIN receipts r USING(project_id,op_id) \
                 WHERE o.key_namespace=? AND o.verb=? ORDER BY o.commit_seq",
                &[Sql::Text(namespace.to_owned()), Sql::Text(verb.to_owned())],
            )
        })
        .map_err(store_error)?
        .into_iter()
        .map(|row| {
            let seq = row.first().and_then(Sql::as_int).unwrap_or(0);
            let encoded = row.get(1).and_then(Sql::as_blob).unwrap_or_default();
            let value: Value = serde_json::from_slice(encoded)
                .map_err(|_| "a stored pre-read receipt did not decode".to_owned())?;
            Ok((seq, value.get("result").cloned().unwrap_or(Value::Null)))
        })
        .collect()
}

/// Read only the one-time `"preread-import"` receipt from SQLite and verify its receipt shape,
/// without reading or parsing the manifest file on disk.
pub(crate) fn import_receipt(store: &Shared) -> Result<Option<Value>, String> {
    let Some((_seq, result)) = results(store, IMPORT_NAMESPACE, VERB)?.into_iter().next() else {
        return Ok(None);
    };
    if !result.is_object() || !result.as_object().is_some_and(|o| o.contains_key("manifest")) {
        return Err("native pre-read import receipt is malformed".to_owned());
    }
    Ok(Some(result))
}

/// Whether the one-time import receipt exists yet (gen3 `_imported(store) is not None`).
pub(super) fn is_imported(store: &Shared) -> Result<bool, String> {
    Ok(import_receipt(store)?.is_some())
}

/// Verify the manifest digest on disk for `receipt` and move `dispatch_rows` out into a transient `Rows`
/// map without cloning any row or retaining a hidden static cache.
pub(crate) fn load_verified_rows(receipt: &Value) -> Result<Rows, String> {
    if !receipt.is_object() || !receipt.as_object().is_some_and(|o| o.contains_key("manifest")) {
        return Err("native pre-read import receipt is malformed".to_owned());
    }
    if receipt["manifest"].is_null() {
        // gen3 `record["manifest"] is None`: an import that found nothing still closes the legacy source.
        return Ok(Rows::new());
    }
    let manifest = receipt["manifest"]
        .as_str()
        .ok_or("native pre-read import receipt names no manifest")?;
    let sha = receipt["sha256"]
        .as_str()
        .ok_or("native pre-read import receipt carries no manifest digest")?;
    let text = match source_text(Path::new(manifest)) {
        Source::Text(text) => text,
        // gen3 `_source` propagates FileNotFoundError here too: a receipt naming a manifest that is not
        // there is UNKNOWN, never an empty backlog.
        Source::Absent | Source::Failed(_) => {
            return Err("native pre-read import manifest unreadable".to_owned())
        }
    };
    if sha256_hex(text.as_bytes()) != sha {
        return Err("native pre-read import manifest digest mismatch".to_owned());
    }
    let mut doc: Value = serde_json::from_str(&text)
        .map_err(|_| "native pre-read import manifest did not decode".to_owned())?;
    let Some(Value::Object(map)) = doc.as_object_mut().and_then(|o| o.remove("dispatch_rows")) else {
        return Err("native pre-read import manifest carries no dispatch_rows object".to_owned());
    };
    Ok(map.into_iter().collect())
}

/// `ended_kind` (gen3 reviewrows.py:402): how this row's work ENDED without being owed — "superseded" or
/// "retired" — or None for a row that is owed, answered, or not work at all. Only `kind` review/build rows name.
fn ended_kind(row: &Value) -> Option<&'static str> {
    if !matches!(row["kind"].as_str(), Some("review" | "build")) {
        return None;
    }
    if truthy(&row["superseded_by"]) || row["close_reason"].as_str() == Some("superseded") {
        return Some("superseded");
    }
    if row["close_reason"].as_str() == Some("retire") || truthy(&row["retire_reason"]) {
        return Some("retired");
    }
    None
}

/// `retain_for_owed` (gen3 reviewrows.py:744): whether the import keeps `row` — an unanswered FIX, a row that can
/// still become one, a successor edge, an undeclared verdict, or work that ended (unknown, not an all-clear).
fn retain_for_owed(row: &Value) -> bool {
    if truthy(&row["supersedes"]) || truthy(&row["superseded_by"]) {
        return true;
    }
    if matches!(row["status"].as_str(), Some("open" | "held")) {
        return true;
    }
    if ended_kind(row).is_some() {
        return true;
    }
    if row["status"].as_str() != Some("verdict") {
        return false;
    }
    match row["polarity"].as_str() {
        Some("fix" | "concur" | "approve") => {
            row["polarity"].as_str() == Some("fix")
                && !(truthy(&row["close_reason"]) || truthy(&row["retracted"]) || truthy(&row["cancelled_after_read"]))
        }
        _ => true,
    }
}

/// `review_rows` (gen3 prereadstore.py:73): the imported row references, consulting the old source only
/// pre-import. Reuses the pure event transitions, not the live ledger fold. Every referenced field is copied into
/// the native manifest at import time.
pub fn rows(store: &Shared, _root: &Path, legacy_dir: &Path) -> Result<Arc<Rows>, String> {
    if let Some(receipt) = import_receipt(store)? {
        return Ok(Arc::new(load_verified_rows(&receipt)?));
    }
    let mut rows = Rows::new();
    let malformed = "dispatch reference import is malformed; source left unchanged".to_owned();
    let path = legacy_dir.join(LEDGER);
    let file = match open_no_follow(&path, OpenOptions::new().read(true), true) {
        Ok(file) => file,
        // gen3 `except FileNotFoundError: pass` — an absent ledger is an empty import.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Arc::new(rows)),
        // Every other failure propagates (gen3's OSError), never folds into absence.
        Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
    };
    let meta = file
        .metadata()
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("cannot read {}: not a regular file", path.display()));
    }
    let mut reader = BufReader::new(file);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        let n = reader
            .read_until(b'\n', &mut buf)
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        let line = std::str::from_utf8(&buf)
            .map_err(|_| format!("{} is not UTF-8", path.display()))?
            .trim_end_matches(['\r', '\n']);
        if line.trim().is_empty() {
            continue;
        }
        let event: Value = serde_json::from_str(line).map_err(|_| malformed.clone())?;
        let id = event["id"].as_str().unwrap_or_default();
        if !event.is_object() || id.trim().is_empty() {
            return Err(malformed);
        }
        reviewrows::apply_event(&mut rows, &event);
        // Drop a row the moment it cannot be owed and cannot answer one, so a ledger of closed
        // dispatches never resides. A later event on a kept id still applies; a dropped id had ended.
        if rows.get(id).is_some_and(|row| !retain_for_owed(row)) {
            rows.remove(id);
        }
    }
    if meta.len() >= COLD_FADVISE_BYTES {
        fadvise_dontneed(reader.get_ref());
    }
    Ok(Arc::new(rows))
}

/// `import_once` (gen3 prereadstore.py:114): forward-copy legacy configuration/history once, under native authority.
/// Called only after repository admission. A missing old source is an empty import, not permission to consult it
/// later; the receipt closes the source even when it was empty.
pub fn import_once(
    store: &Shared,
    root: &Path,
    context: &Context,
    native_dir: &Path,
    legacy_dir: &Path,
    dispatch_rows: Option<Arc<Rows>>,
) -> Result<(), String> {
    if is_imported(store)? {
        return Ok(());
    }
    let dispatch_rows = match dispatch_rows {
        Some(rows) => rows,
        None => rows(store, root, legacy_dir)?,
    };
    let config_path = native_dir.join(super::CONFIG_NAME);
    let mut config = None;
    if !config_path.exists() {
        match source_text(&legacy_dir.join(super::CONFIG_NAME)) {
            Source::Text(text) => config = Some(text),
            Source::Absent => {}
            Source::Failed(why) => return Err(why),
        }
    }
    let mut records = Vec::new();
    let old_reports = legacy_dir.join("prereads");
    let ledger_text = match source_text(&old_reports.join("ledger.jsonl")) {
        Source::Text(text) => Some(text),
        Source::Absent => None,
        Source::Failed(why) => return Err(why),
    };
    if let Some(text) = ledger_text {
        for line in text.lines() {
            if line.trim().is_empty() {
                continue;
            }
            let row: Value = serde_json::from_str(line)
                .map_err(|_| "pre-read history import is malformed; source left unchanged".to_owned())?;
            if !row.is_object() || row["row"].as_str().is_none() {
                return Err("pre-read history import is malformed; source left unchanged".into());
            }
            records.push(row);
        }
    }
    let mut created: Vec<PathBuf> = Vec::new();
    let limits = Limits::default();
    let payload = json!({"version": 1});
    let payload_map = payload.as_object().cloned().unwrap_or_default();
    let rows_json = serde_json::to_value(&*dispatch_rows).unwrap_or(Value::Null);
    let records_json = Value::Array(records.clone());
    let config_text = config.clone();
    let native = native_dir.to_path_buf();
    let legacy = legacy_dir.to_path_buf();
    let rows_len = dispatch_rows.len();
    let outcome = store.write(|s| {
        apply_operation(
            s,
            context,
            IMPORT_NAMESPACE,
            "forward-v1",
            VERB,
            &payload_map,
            &limits,
            None,
            &mut |tx| {
                let _ = tx;
                let mut reports = Map::new();
                let mut subjects: Vec<String> = Vec::new();
                for row in &records {
                    if let Some(subject) = row["row"].as_str() {
                        if !subjects.iter().any(|s| s == subject) {
                            subjects.push(subject.to_owned());
                        }
                    }
                }
                for subject in subjects {
                    let safe: String = subject
                        .chars()
                        .map(|c| {
                            if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-') {
                                c
                            } else {
                                '_'
                            }
                        })
                        .collect();
                    let safe = if safe.is_empty() { "unnamed".to_owned() } else { safe };
                    match source_text(&legacy.join("prereads").join(format!("{safe}.md"))) {
                        Source::Text(text) => {
                            let (path, digest) = artifact(&native, &text, &mut created, ".md")?;
                            reports.insert(
                                subject,
                                json!({"path": path.to_string_lossy(), "sha256": digest}),
                            );
                        }
                        // gen3 catches FileNotFoundError alone: a missing report is {"missing": true};
                        // every other failure refuses the commit.
                        Source::Absent => {
                            reports.insert(subject, json!({"missing": true}));
                        }
                        Source::Failed(why) => return Err(io_error(why)),
                    }
                }
                let (manifest, digest) = if !records.is_empty() || rows_len > 0 {
                    let manifest = json!({
                        "version": 1,
                        "records": records_json,
                        "reports": Value::Object(reports),
                        "dispatch_rows": rows_json,
                    });
                    let text = fleetd_infra::json::encode_compact_sorted(&manifest)
                        .map_err(|e| StoreError::new(code::INVALID_INPUT, e.to_string()))?;
                    artifact(&native, &text, &mut created, ".json")?
                } else {
                    (PathBuf::new(), String::new())
                };
                if let Some(text) = &config_text {
                    if let Some(parent) = native.parent() {
                        std::fs::create_dir_all(parent).map_err(|e| io_error(e.to_string()))?;
                    }
                    replace_atomic(&config_path, text.as_bytes(), ReplaceOptions { mode: 0o600 })
                        .map_err(|e| io_error(format!("{e:?}")))?;
                    created.push(config_path.clone());
                }
                Ok(json!({
                    "version": 1,
                    "manifest": if manifest.as_os_str().is_empty() { Value::Null } else { json!(manifest.to_string_lossy()) },
                    "sha256": if digest.is_empty() { Value::Null } else { json!(digest) },
                    "imported": records.len(),
                    "dispatch_rows": rows_len,
                }))
            },
        )
    });
    match outcome {
        Ok(_) => Ok(()),
        Err(err) => {
            // An uncertain COMMIT may have persisted the receipt. Keep its native artifacts so a later read can
            // determine the outcome without loss; any other refusal removes only what this call created.
            if err.code != code::COMMIT_UNKNOWN {
                remove_created(&created);
            }
            Err(store_error(err))
        }
    }
}

/// `publish` (gen3 prereadstore.py:183): commit a native receipt before exposing its immutable report.
/// The report is content-addressed and the receipt records its digest. A failed commit removes only newly
/// created native artifacts; no previous reading or legacy file is replaced or restored. `render` is the
/// pre-read file's own renderer (the ops layer's, kept out of the store's concern).
pub fn publish(
    store: &Shared,
    context: &Context,
    native_dir: &Path,
    result: &Value,
    render: &dyn Fn(&Value) -> String,
) -> Result<(String, Value), String> {
    let len = |key: &str| result[key].as_array().map_or(0, Vec::len);
    let cost = result["cost"].as_f64();
    let mut line = Map::new();
    line.insert("ts".into(), result["ts"].clone());
    line.insert("row".into(), result["subject"].clone());
    line.insert("ref".into(), result["ref"].clone());
    line.insert("readers".into(), result["readers"].clone());
    line.insert("judge".into(), result["judge"].clone());
    line.insert("drafts".into(), json!(result["drafts"].as_i64().unwrap_or(0)));
    line.insert("kept".into(), json!(len("kept")));
    line.insert("dropped".into(), json!(len("dropped")));
    line.insert(
        "cost_microunits".into(),
        cost.map_or(Value::Null, |c| json!((c * 1_000_000.0).round() as i64)),
    );
    line.insert(
        "wall_ms".into(),
        result["wall_s"]
            .as_f64()
            .map_or(Value::Null, |w| json!((w * 1000.0).round() as i64)),
    );
    let mut created: Vec<PathBuf> = Vec::new();
    let limits = Limits::default();
    let key = fleetd_infra::crypto::hex_encode(
        &fleetd_infra::crypto::random_bytes::<16>().unwrap_or([0; 16]),
    );
    let payload = json!({"subject": result["subject"], "ref": result["ref"]});
    let payload_map = payload.as_object().cloned().unwrap_or_default();
    let native = native_dir.to_path_buf();
    let report_text = render(result);
    let outcome = store.write(|s| {
        apply_operation(
            s,
            context,
            NAMESPACE,
            &key,
            VERB,
            &payload_map,
            &limits,
            None,
            &mut |tx| {
                let _ = tx;
                let (path, digest) = artifact(&native, &report_text, &mut created, ".md")?;
                let mut receipt = line.clone();
                receipt.insert("version".into(), json!(1));
                receipt.insert("report".into(), json!(path.to_string_lossy()));
                receipt.insert("sha256".into(), json!(digest));
                Ok(Value::Object(receipt))
            },
        )
    });
    match outcome {
        Ok(receipt) => {
            let report = receipt.result["report"].as_str().unwrap_or_default().to_owned();
            Ok((report, receipt.result))
        }
        Err(err) => {
            if err.code != code::COMMIT_UNKNOWN {
                remove_created(&created);
            }
            Err(store_error(err))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fleetd_seats::identity::store::shared;
    use serde_json::json;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    /// A private scratch root, distinct per test so the `_IMPORTS`-equivalent cache never crosses cases.
    fn scratch(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "g5-preread-store-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        root.canonicalize().unwrap()
    }

    fn context() -> Context {
        Context {
            principal_id: "p-1".to_owned(),
            project_id: "proj".to_owned(),
            repo_id: None,
            session_id: "s-1".to_owned(),
            capabilities: vec!["events.append".to_owned()],
            seat_id: Some("seat-1".to_owned()),
            incarnation_id: None,
            team_id: None,
            name: Some("seat-1".to_owned()),
            public_key_hex: None,
        }
    }

    /// The caller's team, project, principal, ACTIVE session and `events.append` grant, committed directly —
    /// the same rows `identity.add`/`session.open` would leave (fleetd-seats identity/store/engine.rs seed_caller).
    fn seed(store: &Shared) {
        store
            .write(|s| {
                s.driver.execute_in_tx(&mut |tx| {
                    tx.execute("INSERT INTO teams VALUES (?)", &[Sql::Text("team".to_owned())])?;
                    tx.execute(
                        "INSERT INTO projects VALUES (?,?)",
                        &[Sql::Text("proj".to_owned()), Sql::Text("team".to_owned())],
                    )?;
                    tx.execute("INSERT INTO principals VALUES (?)", &[Sql::Text("p-1".to_owned())])?;
                    tx.execute(
                        "INSERT INTO sessions VALUES (?,?,?,?,'ACTIVE')",
                        &[
                            Sql::Text("proj".to_owned()),
                            Sql::Text("s-1".to_owned()),
                            Sql::Text("p-1".to_owned()),
                            Sql::Null,
                        ],
                    )?;
                    tx.execute(
                        "INSERT INTO grants VALUES (?,?,?,?,?,0)",
                        &[
                            Sql::Text("g-1".to_owned()),
                            Sql::Text("p-1".to_owned()),
                            Sql::Text("proj".to_owned()),
                            Sql::Null,
                            Sql::Text("events.append".to_owned()),
                        ],
                    )?;
                    Ok(())
                })
            })
            .expect("the fixture authority seeds");
    }

    fn dispatch_event(id: &str, tip: &str) -> String {
        format!(
            "{}\n",
            json!({"event":"dispatch","v":3,"id":id,"recipient":"seat-x","sender":"seat-y",
                   "lane":"lane-1","kind":"review","tip":tip,"repo_root":"/tmp/repo",
                   "repo_id":"repo-1","ts":"2026-01-01T00:00:00Z"})
        )
    }

    #[test]
    fn an_empty_source_imports_once_and_stays_closed() {
        let root = scratch("empty");
        let store = shared::at(&root).expect("the identity store opens");
        seed(&store);
        let native = root.join("reviews").join("preread");
        let legacy = root.join("legacy");
        fs::create_dir_all(&legacy).unwrap();

        import_once(&store, &root, &context(), &native, &legacy, None).expect("the empty import commits");
        assert!(is_imported(&store).unwrap());
        assert!(rows(&store, &root, &legacy).unwrap().is_empty());

        // The receipt closed the source: a ledger that appears afterwards is never consulted.
        fs::write(legacy.join(LEDGER), dispatch_event("d-late", &"b".repeat(40))).unwrap();
        assert!(rows(&store, &root, &legacy).unwrap().is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn the_legacy_ledger_imports_verified_rows_and_a_manifest() {
        let root = scratch("ledger");
        let store = shared::at(&root).expect("the identity store opens");
        seed(&store);
        let native = root.join("reviews").join("preread");
        let legacy = root.join("legacy");
        fs::create_dir_all(&legacy).unwrap();
        let tip = "a".repeat(40);
        fs::write(legacy.join(LEDGER), dispatch_event("d-one", &tip)).unwrap();

        import_once(&store, &root, &context(), &native, &legacy, None).expect("the import commits");

        // The receipt names a manifest whose sha256 verifies; the manifest carries the rows.
        let receipts = results(&store, IMPORT_NAMESPACE, VERB).expect("receipts read");
        assert_eq!(receipts.len(), 1);
        let result = &receipts[0].1;
        let manifest = PathBuf::from(result["manifest"].as_str().expect("a manifest path"));
        assert!(manifest.is_file());
        let text = fs::read_to_string(&manifest).unwrap();
        assert_eq!(sha256_hex(text.as_bytes()), result["sha256"].as_str().unwrap());
        let doc: Value = serde_json::from_str(&text).unwrap();
        assert!(doc["dispatch_rows"]["d-one"].is_object());

        // A tampered manifest is UNKNOWN, never an empty backlog — and only before the resident's
        // snapshot is cached, exactly as gen3's `_IMPORTS` fills `rows` once and keeps them.
        fs::write(&manifest, "{\"dispatch_rows\":{}}").unwrap();
        assert!(rows(&store, &root, &legacy).is_err());
        // The failed read cached nothing: the verified bytes read clean on the next call.
        fs::write(&manifest, &text).unwrap();
        let snapshot = rows(&store, &root, &legacy).expect("the verified snapshot reads");
        assert_eq!(snapshot.len(), 1);
        assert_eq!(snapshot["d-one"]["tip"], json!(tip));
        assert_eq!(snapshot["d-one"]["repo_root"], json!("/tmp/repo"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn an_unreadable_source_is_never_absence() {
        let root = scratch("unreadable");
        let store = shared::at(&root).expect("the identity store opens");
        seed(&store);
        let native = root.join("reviews").join("preread");
        let legacy = root.join("legacy");
        fs::create_dir_all(&legacy).unwrap();
        // A directory where the ledger belongs: open fails, and that is not FileNotFoundError.
        fs::create_dir(legacy.join(LEDGER)).unwrap();
        assert!(rows(&store, &root, &legacy).is_err());
        assert!(import_once(&store, &root, &context(), &native, &legacy, None).is_err());
        assert!(!is_imported(&store).unwrap());

        // Repair the source and the same call imports for real.
        fs::remove_dir(legacy.join(LEDGER)).unwrap();
        fs::write(legacy.join(LEDGER), dispatch_event("d-fix", &"c".repeat(40))).unwrap();
        import_once(&store, &root, &context(), &native, &legacy, None).expect("the repaired import commits");
        assert_eq!(rows(&store, &root, &legacy).unwrap().len(), 1);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn publish_commits_the_receipt_before_the_report_is_named() {
        let root = scratch("publish");
        let store = shared::at(&root).expect("the identity store opens");
        seed(&store);
        let native = root.join("reviews").join("preread");
        let result = json!({
            "ts": "2026-01-01T00:00:00Z", "subject": "d-one", "ref": "a".repeat(40), "repo": "/tmp/repo",
            "trunk": "main", "readers": ["reader-a"], "seeds": ["seed-1"], "judge": "judge-b",
            "drafts": 3, "kept": ["k1"], "dropped": ["d1", "d2"], "cost": 0.0015, "wall_s": 1.25,
            "files": ["f.rs"], "not_read": [], "not_judged": [], "judged_files": 1,
            "merge_empty": false, "per_file_text": "pf", "judge_text": "jt",
        });
        let (report, receipt) = publish(&store, &context(), &native, &result, &|_| "the report text".to_owned())
            .expect("the publish commits");
        let report_path = PathBuf::from(&report);
        assert_eq!(fs::read_to_string(&report_path).unwrap(), "the report text");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&report_path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        assert_eq!(receipt["version"], json!(1));
        assert_eq!(receipt["sha256"], json!(sha256_hex(b"the report text")));
        assert_eq!(receipt["kept"], json!(1));
        assert_eq!(receipt["dropped"], json!(2));
        assert_eq!(receipt["cost_microunits"], json!(1500));
        assert_eq!(receipt["wall_ms"], json!(1250));
        // The receipt is an events.append operation in the preread namespace, in commit order.
        let receipts = results(&store, NAMESPACE, VERB).expect("receipts read");
        assert_eq!(receipts.len(), 1);
        assert_eq!(receipts[0].1["report"], json!(report));
        let _ = fs::remove_dir_all(&root);
    }
}
